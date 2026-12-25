use crate::models::{
    ColumnInfo, ColumnMetadata, ConnectionConfig, DatabaseMetadata, DriverType, QueryResult,
    RoutineMetadata, SchemaMetadata, SqlValidationResult, TableMetadata,
};
use crate::ssh::Tunnel;
use futures_util::TryStreamExt;
use futures_util::future::BoxFuture;
use serde_json::Value;
use sqlparser::dialect::{MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlDatabaseError, MySqlRow};
use sqlx::postgres::{
    PgConnectOptions, PgConnection, PgDatabaseError, PgRow, PgSeverity, PgSslMode,
};
use sqlx::sqlite::{SqliteConnectOptions, SqliteConnection, SqliteRow};
use sqlx::{
    Column, ConnectOptions, Connection, Either, Executor, Row, Statement, TypeInfo, ValueRef,
};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Notify, RwLock};

pub enum ManagedPool {
    Postgres(sqlx::PgPool),
    MySql(sqlx::MySqlPool),
    Sqlite(sqlx::SqlitePool),
}

/// Cómo abrir una conexión nueva: lo usan tanto el pool de introspección como
/// la sesión propia de cada pestaña.
#[derive(Clone)]
enum ConnectTarget {
    Postgres(PgConnectOptions),
    MySql(MySqlConnectOptions),
    Sqlite(SqliteConnectOptions),
}

pub(crate) enum Session {
    Postgres(PgConnection),
    MySql(MySqlConnection),
    Sqlite(SqliteConnection),
}

/// Sesión de una pestaña. Mantener siempre la misma conexión es lo que permite
/// transacciones, `USE`, variables `@x` y tablas temporales.
struct SessionSlot {
    conn: Option<Session>,
    /// Identificador de la conexión en el servidor, para poder cancelar.
    server_id: i64,
    /// Cambia al abrir la sesión y con cada orden que altera su estado. Un
    /// resultado solo se puede editar si sigue siendo la misma época: tras un
    /// `USE` o una reconexión, el mismo nombre podría ser otra tabla.
    epoch: u64,
    /// Se ejecutó algo que depende de la sesión (BEGIN, SET, USE...). Si la
    /// conexión se cae no se puede reabrir en silencio: se perdería ese estado.
    stateful: bool,
    last_used: Instant,
}

struct TabSession {
    slot: Mutex<SessionSlot>,
    /// Lo que se está ejecutando. Terminar espera a que acabe una cancelación
    /// en curso, para que esta no alcance a la consulta siguiente.
    running: Mutex<Option<Running>>,
    /// Se pidió cancelar lo que está en curso.
    cancelled: Arc<AtomicBool>,
}

struct Running {
    /// `None` mientras se abre la conexión.
    server_id: Option<i64>,
    /// Abandona la espera cuando el servidor no puede cancelar.
    abort: Arc<Notify>,
}

fn next_epoch() -> u64 {
    static EPOCH: AtomicU64 = AtomicU64::new(1);
    EPOCH.fetch_add(1, Ordering::Relaxed)
}

struct ManagedConnection {
    config: ConnectionConfig,
    pool: ManagedPool,
    target: ConnectTarget,
    tunnel: Option<Tunnel>,
    sessions: Mutex<HashMap<String, Arc<TabSession>>>,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Tras este tiempo sin uso se comprueba que la conexión siga viva.
const PING_AFTER: Duration = Duration::from_secs(30);

pub struct DatabaseManager {
    connections: RwLock<HashMap<String, Arc<ManagedConnection>>>,
}

impl Default for DatabaseManager {
    fn default() -> Self {
        Self::new()
    }
}

/// Rutinas por esquema, de una consulta `esquema, nombre, tipo, argumentos,
/// resultado, id`. Si falla, el explorador muestra solo las tablas.
macro_rules! routines_by_schema {
    ($pool:expr, $sql:expr) => {{
        let mut map: HashMap<String, Vec<RoutineMetadata>> = HashMap::new();
        for row in sqlx::query($sql).fetch_all($pool).await.unwrap_or_default() {
            map.entry(row.try_get(0).unwrap_or_default()).or_default().push(RoutineMetadata {
                name: row.try_get(1).unwrap_or_default(),
                kind: row.try_get(2).unwrap_or_default(),
                arguments: row.try_get(3).unwrap_or_default(),
                returns: row.try_get::<Option<String>, _>(4).ok().flatten().filter(|r| !r.is_empty()),
                id: row.try_get::<Option<String>, _>(5).ok().flatten(),
            });
        }
        map
    }};
}

impl DatabaseManager {
    pub fn new() -> Self {
        Self {
            connections: RwLock::new(HashMap::new()),
        }
    }

    /// Devuelve la conexión sin retener el candado global, para que una
    /// consulta lenta no bloquee al resto de la aplicación.
    async fn get(&self, id: &str) -> Result<Arc<ManagedConnection>, String> {
        self.connections
            .read()
            .await
            .get(id)
            .cloned()
            .ok_or_else(|| "La conexión no está abierta".to_string())
    }

    pub async fn connect(&self, config: ConnectionConfig) -> Result<String, String> {
        self.connect_with(config, None).await
    }

    /// `ssh_host_key`: identidad ya aceptada del servidor SSH, si hay túnel.
    pub async fn connect_with(
        &self,
        config: ConnectionConfig,
        ssh_host_key: Option<String>,
    ) -> Result<String, String> {
        let mut reached = config.clone();
        let tunnel = match &config.ssh {
            Some(ssh) if !matches!(config.driver, DriverType::Sqlite) => {
                let default_port = if matches!(config.driver, DriverType::MySql) { 3306 } else { 5432 };
                let tunnel = Tunnel::open(
                    ssh,
                    ssh_host_key.as_deref(),
                    config.host.as_deref().unwrap_or("localhost"),
                    config.port.unwrap_or(default_port),
                )
                .await?;
                reached.host = Some("127.0.0.1".to_string());
                reached.port = Some(tunnel.port);
                Some(tunnel)
            }
            _ => None,
        };
        let target = connect_target(&reached)?;
        let pool = through(tunnel.as_ref(), open_pool(&target, &config)).await?;

        let id = config.id.clone();
        self.connections.write().await.insert(
            id.clone(),
            Arc::new(ManagedConnection {
                config,
                pool,
                target,
                tunnel,
                sessions: Mutex::new(HashMap::new()),
            }),
        );
        Ok(id)
    }

    /// Puerto local del túnel SSH de una conexión.
    pub async fn tunnel_port(&self, id: &str) -> Option<u16> {
        self.get(id).await.ok()?.tunnel.as_ref().map(|t| t.port)
    }

    pub async fn disconnect(&self, id: &str) -> Result<(), String> {
        if self.connections.write().await.remove(id).is_some() {
            Ok(())
        } else {
            Err("La conexión no está abierta".to_string())
        }
    }

    /// Cierra las sesiones de una pestaña. El servidor revierte lo que no se
    /// haya confirmado.
    pub async fn close_session(&self, session_id: &str) {
        let connections: Vec<_> = self.connections.read().await.values().cloned().collect();
        for connection in connections {
            let tab = connection.sessions.lock().await.remove(session_id);
            if let Some(tab) = tab {
                connection.cancel(&tab).await;
            }
        }
    }

    /// Cancela lo que ejecuta la pestaña. `false` si no había nada en curso.
    pub async fn cancel_query(&self, id: &str, session_id: &str) -> Result<bool, String> {
        let connection = self.get(id).await?;
        let tab = connection.sessions.lock().await.get(session_id).cloned();
        Ok(match tab {
            Some(tab) => connection.cancel(&tab).await,
            None => false,
        })
    }

    pub async fn is_connected(&self, id: &str) -> bool {
        self.connections.read().await.contains_key(id)
    }

    pub async fn get_schema_metadata(&self, id: &str) -> Result<DatabaseMetadata, String> {
        let connection = self.get(id).await?;
        let config = &connection.config;

        match &connection.pool {
            ManagedPool::Sqlite(pool) => {
                let rows = sqlx::query(
                    "SELECT name, type FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' ORDER BY name"
                )
                .fetch_all(pool)
                .await
                .map_err(|e| e.to_string())?;

                let mut tables = Vec::new();
                for row in rows {
                    let table_name: String = row.try_get(0).unwrap_or_default();
                    let table_type: String = row.try_get(1).unwrap_or_else(|_| "table".to_string()).to_uppercase();

                    // Get column metadata using PRAGMA
                    let col_rows = sqlx::query(&format!("PRAGMA table_info('{}')", table_name))
                        .fetch_all(pool)
                        .await
                        .unwrap_or_default();

                    let columns = col_rows
                        .into_iter()
                        .map(|col| {
                            let name: String = col.try_get("name").unwrap_or_default();
                            let data_type: String = col.try_get("type").unwrap_or_default();
                            let not_null: i64 = col.try_get("notnull").unwrap_or(0);
                            let pk: i64 = col.try_get("pk").unwrap_or(0);
                            ColumnMetadata {
                                name,
                                data_type,
                                is_nullable: not_null == 0,
                                is_primary_key: pk > 0,
                            }
                        })
                        .collect();

                    let count_val: Option<i64> = if table_type == "TABLE" {
                        sqlx::query_scalar(&format!("SELECT COUNT(*) FROM \"{}\"", table_name.replace('"', "\"\"")))
                            .fetch_one(pool)
                            .await
                            .ok()
                    } else {
                        None
                    };

                    tables.push(TableMetadata {
                        name: table_name,
                        schema: Some("main".to_string()),
                        table_type,
                        columns,
                        row_count_estimate: count_val,
                    });
                }

                Ok(DatabaseMetadata {
                    database_name: config.name.clone(),
                    schemas: vec![SchemaMetadata {
                        name: "main".to_string(),
                        tables,
                        routines: Vec::new(),
                    }],
                })
            }
            ManagedPool::Postgres(pool) => {
                let db_name = config.database.clone().unwrap_or_else(|| "postgres".to_string());

                // 1. Fetch tables and views
                let table_rows = sqlx::query(
                    r#"
                    SELECT table_schema, table_name, table_type
                    FROM information_schema.tables
                    WHERE table_schema NOT IN ('pg_catalog', 'information_schema')
                    ORDER BY table_schema, table_name
                    "#
                )
                .fetch_all(pool)
                .await
                .map_err(|e| format!("Error en introspección de tablas PostgreSQL: {}", e))?;

                // 2. Fetch row count estimates from pg_class reltuples
                let row_count_query = r#"
                    SELECT 
                        n.nspname AS table_schema,
                        c.relname AS table_name,
                        GREATEST(c.reltuples::bigint, 0) AS row_estimate
                    FROM pg_class c
                    JOIN pg_namespace n ON n.oid = c.relnamespace
                    WHERE c.relkind IN ('r', 'p', 'm', 'v')
                      AND n.nspname NOT IN ('pg_catalog', 'information_schema')
                "#;
                let mut row_count_map: HashMap<(String, String), i64> = HashMap::new();
                if let Ok(count_rows) = sqlx::query(row_count_query).fetch_all(pool).await {
                    for crow in count_rows {
                        let schema: String = crow.try_get(0).unwrap_or_default();
                        let name: String = crow.try_get(1).unwrap_or_default();
                        let count: i64 = crow.try_get(2).unwrap_or(0);
                        row_count_map.insert((schema, name), count);
                    }
                }

                // 3. Batch query all columns with primary key detection
                let col_query = r#"
                    SELECT 
                        c.table_schema,
                        c.table_name,
                        c.column_name,
                        c.data_type,
                        c.is_nullable,
                        CASE WHEN pk.column_name IS NOT NULL THEN true ELSE false END AS is_primary_key
                    FROM information_schema.columns c
                    LEFT JOIN (
                        SELECT 
                            kcu.table_schema,
                            kcu.table_name,
                            kcu.column_name
                        FROM information_schema.table_constraints tc
                        JOIN information_schema.key_column_usage kcu
                            ON tc.constraint_name = kcu.constraint_name
                            AND tc.table_schema = kcu.table_schema
                        WHERE tc.constraint_type = 'PRIMARY KEY'
                    ) pk 
                    ON c.table_schema = pk.table_schema 
                    AND c.table_name = pk.table_name 
                    AND c.column_name = pk.column_name
                    WHERE c.table_schema NOT IN ('pg_catalog', 'information_schema')
                    ORDER BY c.table_schema, c.table_name, c.ordinal_position
                "#;

                let col_rows = sqlx::query(col_query)
                    .fetch_all(pool)
                    .await
                    .unwrap_or_default();

                let mut col_map: HashMap<(String, String), Vec<ColumnMetadata>> = HashMap::new();
                for crow in col_rows {
                    let schema: String = crow.try_get(0).unwrap_or_default();
                    let tname: String = crow.try_get(1).unwrap_or_default();
                    let cname: String = crow.try_get(2).unwrap_or_default();
                    let dtype: String = crow.try_get(3).unwrap_or_default();
                    let is_null_str: String = crow.try_get(4).unwrap_or_default();
                    let is_pk: bool = crow.try_get(5).unwrap_or(false);

                    col_map.entry((schema, tname)).or_default().push(ColumnMetadata {
                        name: cname,
                        data_type: dtype,
                        is_nullable: is_null_str.eq_ignore_ascii_case("YES"),
                        is_primary_key: is_pk,
                    });
                }

                let mut schema_map: HashMap<String, Vec<TableMetadata>> = HashMap::new();
                for trow in table_rows {
                    let schema: String = trow.try_get(0).unwrap_or_default();
                    let name: String = trow.try_get(1).unwrap_or_default();
                    let ttype: String = trow.try_get(2).unwrap_or_else(|_| "BASE TABLE".to_string());
                    let count_val = row_count_map.get(&(schema.clone(), name.clone())).copied();

                    let cols = col_map.remove(&(schema.clone(), name.clone())).unwrap_or_default();

                    schema_map
                        .entry(schema.clone())
                        .or_default()
                        .push(TableMetadata {
                            name,
                            schema: Some(schema),
                            table_type: ttype,
                            columns: cols,
                            row_count_estimate: count_val,
                        });
                }

                // Discover schemas that have 0 tables
                let schemata_query = "SELECT schema_name FROM information_schema.schemata WHERE schema_name NOT IN ('pg_catalog', 'information_schema', 'pg_toast') ORDER BY schema_name";
                if let Ok(s_rows) = sqlx::query(schemata_query).fetch_all(pool).await {
                    for srow in s_rows {
                        let sname: String = srow.try_get(0).unwrap_or_default();
                        if !sname.is_empty() {
                            schema_map.entry(sname).or_default();
                        }
                    }
                }

                let mut routines = routines_by_schema!(pool, crate::routines::POSTGRES_LIST);
                let mut schemas: Vec<SchemaMetadata> = schema_map
                    .into_iter()
                    .map(|(name, tables)| SchemaMetadata { routines: routines.remove(&name).unwrap_or_default(), name, tables })
                    .collect();

                schemas.sort_by(|a, b| a.name.cmp(&b.name));

                Ok(DatabaseMetadata {
                    database_name: db_name,
                    schemas,
                })
            }
            ManagedPool::MySql(pool) => {
                let db_name = match &config.database {
                    Some(d) if !d.trim().is_empty() => d.trim().to_string(),
                    _ => config.name.clone(),
                };

                // Filter by database if specified by the user!
                // If user connected to marketplace_db, ONLY fetch marketplace_db!
                // If user left database empty, fetch ALL user databases (excluding internal MySQL schemas).
                let (schema_filter, schemata_filter) = match &config.database {
                    Some(d) if !d.trim().is_empty() => {
                        let escaped = d.trim().replace('\'', "''");
                        (
                            format!("AND TABLE_SCHEMA = '{}'", escaped),
                            format!("AND SCHEMA_NAME = '{}'", escaped),
                        )
                    }
                    _ => (
                        "".to_string(),
                        "".to_string(),
                    ),
                };

                // 1. Fetch tables
                let table_query = format!(
                    r#"
                    SELECT 
                        TABLE_SCHEMA, 
                        TABLE_NAME, 
                        TABLE_TYPE, 
                        CAST(TABLE_ROWS AS SIGNED)
                    FROM information_schema.tables
                    WHERE TABLE_SCHEMA NOT IN ('information_schema', 'performance_schema', 'mysql', 'sys') {}
                    ORDER BY TABLE_SCHEMA, TABLE_NAME
                    "#,
                    schema_filter
                );

                let table_rows = sqlx::query(&table_query)
                    .fetch_all(pool)
                    .await
                    .map_err(|e| format!("Error en introspección de tablas MySQL: {}", e))?;

                // 2. Fetch columns in batch
                let col_query = format!(
                    r#"
                    SELECT 
                        TABLE_SCHEMA, 
                        TABLE_NAME, 
                        COLUMN_NAME, 
                        DATA_TYPE, 
                        IS_NULLABLE, 
                        COLUMN_KEY
                    FROM information_schema.columns
                    WHERE TABLE_SCHEMA NOT IN ('information_schema', 'performance_schema', 'mysql', 'sys') {}
                    ORDER BY TABLE_SCHEMA, TABLE_NAME, ORDINAL_POSITION
                    "#,
                    schema_filter
                );

                let col_rows = sqlx::query(&col_query)
                    .fetch_all(pool)
                    .await
                    .unwrap_or_default();

                let mut col_map: HashMap<(String, String), Vec<ColumnMetadata>> = HashMap::new();
                for crow in col_rows {
                    // Extract by index: 100% immune to case-sensitivity differences!
                    let schema: String = crow.try_get(0).unwrap_or_default();
                    let tname: String = crow.try_get(1).unwrap_or_default();
                    let cname: String = crow.try_get(2).unwrap_or_default();
                    let dtype: String = crow.try_get(3).unwrap_or_default();
                    let is_null_str: String = crow.try_get(4).unwrap_or_default();
                    let ckey: String = crow.try_get(5).unwrap_or_default();

                    col_map.entry((schema, tname)).or_default().push(ColumnMetadata {
                        name: cname,
                        data_type: dtype,
                        is_nullable: is_null_str.eq_ignore_ascii_case("YES"),
                        is_primary_key: ckey.eq_ignore_ascii_case("PRI"),
                    });
                }

                let mut schema_map: HashMap<String, Vec<TableMetadata>> = HashMap::new();
                for trow in table_rows {
                    // Extract by index!
                    let schema: String = trow.try_get(0).unwrap_or_default();
                    let name: String = trow.try_get(1).unwrap_or_default();
                    let ttype: String = trow.try_get(2).unwrap_or_else(|_| "BASE TABLE".to_string());
                    // NULL en las vistas: no se muestra un 0 que sería falso.
                    let row_count: Option<i64> = trow.try_get(3).unwrap_or(None);

                    let cols = col_map.remove(&(schema.clone(), name.clone())).unwrap_or_default();

                    schema_map.entry(schema.clone()).or_default().push(TableMetadata {
                        name,
                        schema: Some(schema),
                        table_type: ttype,
                        columns: cols,
                        row_count_estimate: row_count,
                    });
                }

                // If user specified database, make sure that database exists in schema_map even if it has 0 tables!
                if let Some(ref d) = config.database {
                    if !d.trim().is_empty() {
                        schema_map.entry(d.trim().to_string()).or_default();
                    }
                }

                // Also discover schemas that currently have 0 tables
                let schemata_query = format!(
                    "SELECT SCHEMA_NAME FROM information_schema.schemata WHERE SCHEMA_NAME NOT IN ('information_schema', 'performance_schema', 'mysql', 'sys') {} ORDER BY SCHEMA_NAME",
                    schemata_filter
                );
                if let Ok(s_rows) = sqlx::query(&schemata_query).fetch_all(pool).await {
                    for srow in s_rows {
                        let sname: String = srow.try_get(0).unwrap_or_default();
                        if !sname.is_empty() {
                            schema_map.entry(sname).or_default();
                        }
                    }
                }

                let mut routines = routines_by_schema!(pool, crate::routines::MYSQL_LIST);
                let mut schemas: Vec<SchemaMetadata> = schema_map
                    .into_iter()
                    .map(|(name, tables)| SchemaMetadata { routines: routines.remove(&name).unwrap_or_default(), name, tables })
                    .collect();

                schemas.sort_by(|a, b| a.name.cmp(&b.name));

                Ok(DatabaseMetadata {
                    database_name: db_name,
                    schemas,
                })
            }
        }
    }

    /// Ejecuta una sentencia en la sesión propia de la pestaña `session_id`.
    pub async fn execute_query(
        &self,
        id: &str,
        session_id: &str,
        sql: &str,
    ) -> Result<QueryResult, String> {
        let connection = self.get(id).await?;
        let statement = sql.to_string();
        let (mut set, execution_time_ms, epoch) = connection
            .with_session(session_id, None, changes_session(sql), |session, _| {
                Box::pin(async move { session.run(&statement).await.map(Ok) })
            })
            .await?;
        if let ManagedPool::Postgres(pool) = &connection.pool {
            resolve_pg_type_names(pool, &mut set).await;
        }
        let rows_affected = if set.count > 0 {
            set.rows.len() as u64
        } else {
            set.affected
        };
        Ok(QueryResult {
            columns: set.columns,
            rows: set.rows,
            execution_time_ms,
            rows_affected,
            notice: (set.count > 1).then(|| {
                format!(
                    "Se devolvieron {} conjuntos de resultados; se muestra el primero.",
                    set.count
                )
            }),
            epoch,
        })
    }

    /// Trabaja sobre un resultado ya mostrado, en la misma sesión que lo dio.
    pub(crate) async fn with_result_session<T: Send>(
        &self,
        id: &str,
        session_id: &str,
        epoch: u64,
        work: impl for<'a> FnOnce(&'a mut Session, &'a AtomicBool) -> Work<'a, T> + Send,
    ) -> Result<T, String> {
        let connection = self.get(id).await?;
        let (value, _, _) = connection
            .with_session(session_id, Some(epoch), false, work)
            .await?;
        Ok(value)
    }

    /// Trabajo largo en una sesión aparte, que se cierra al terminar. Se
    /// cancela como cualquier consulta, con el mismo `session_id`.
    pub(crate) async fn with_own_session<T: Send>(
        &self,
        id: &str,
        session_id: &str,
        work: impl for<'a> FnOnce(&'a mut Session, &'a AtomicBool) -> Work<'a, T> + Send,
    ) -> Result<T, String> {
        let connection = self.get(id).await?;
        let result = connection.with_session(session_id, None, false, work).await;
        connection.sessions.lock().await.remove(session_id);
        result.map(|(value, _, _)| value)
    }

    pub(crate) async fn driver(&self, id: &str) -> Result<DriverType, String> {
        Ok(self.get(id).await?.config.driver.clone())
    }

    pub fn validate_sql(&self, sql: &str, driver: &DriverType) -> SqlValidationResult {
        let dialect: Box<dyn sqlparser::dialect::Dialect> = match driver {
            DriverType::Postgres => Box::new(PostgreSqlDialect {}),
            DriverType::MySql => Box::new(MySqlDialect {}),
            DriverType::Sqlite => Box::new(SQLiteDialect {}),
        };

        match Parser::parse_sql(dialect.as_ref(), sql) {
            Ok(ast) => {
                let mut tables = Vec::new();
                for stmt in &ast {
                    if let sqlparser::ast::Statement::Query(query) = stmt {
                        if let sqlparser::ast::SetExpr::Select(select) = &*query.body {
                            for table in &select.from {
                                tables.push(table.relation.to_string());
                            }
                        }
                    }
                }
                SqlValidationResult {
                    is_valid: true,
                    statements_count: ast.len(),
                    tables_referenced: tables,
                    error: None,
                }
            }
            Err(e) => SqlValidationResult {
                is_valid: false,
                statements_count: 0,
                tables_referenced: Vec::new(),
                error: Some(e.to_string()),
            },
        }
    }
}

/// Trabajo dentro de una sesión: el error interno es un rechazo nuestro (la
/// sesión queda sana); el externo viene del motor.
pub(crate) type Work<'a, T> = BoxFuture<'a, Result<Result<T, String>, sqlx::Error>>;

enum Step<T> {
    /// No se llegó a ejecutar nada.
    NotStarted(String),
    Finished(Session, Result<Result<T, String>, sqlx::Error>, u64),
}

impl ManagedConnection {
    async fn with_session<T: Send>(
        &self,
        session_id: &str,
        expected_epoch: Option<u64>,
        changes_state: bool,
        work: impl for<'a> FnOnce(&'a mut Session, &'a AtomicBool) -> Work<'a, T> + Send,
    ) -> Result<(T, u64, u64), String> {
        let tab = self
            .sessions
            .lock()
            .await
            .entry(session_id.to_string())
            .or_insert_with(|| {
                Arc::new(TabSession {
                    slot: Mutex::new(SessionSlot {
                        conn: None,
                        server_id: 0,
                        epoch: 0,
                        stateful: false,
                        last_used: Instant::now(),
                    }),
                    running: Mutex::new(None),
                    cancelled: Arc::new(AtomicBool::new(false)),
                })
            })
            .clone();
        let mut slot = tab
            .slot
            .try_lock()
            .map_err(|_| "Ya hay una consulta en ejecución en esta pestaña.".to_string())?;
        if expected_epoch.is_some_and(|epoch| slot.conn.is_none() || slot.epoch != epoch) {
            return Err(STALE_RESULT.to_string());
        }

        let abort = Arc::new(Notify::new());
        tab.cancelled.store(false, Ordering::SeqCst);
        *tab.running.lock().await = Some(Running {
            server_id: None,
            abort: abort.clone(),
        });

        // Se saca de la ranura mientras se usa: si algo se interrumpe a medias,
        // una conexión en estado dudoso no vuelve a usarse.
        let step = {
            let slot = &mut *slot;
            let tab = &*tab;
            let attempt = async move {
                let mut session = slot.conn.take();
                if let Some(s) = session.as_mut()
                    && slot.last_used.elapsed() > PING_AFTER
                    && s.ping().await.is_err()
                {
                    session = None;
                    if std::mem::take(&mut slot.stateful) {
                        return Step::NotStarted(LOST_SESSION.to_string());
                    }
                    if expected_epoch.is_some() {
                        return Step::NotStarted(STALE_RESULT.to_string());
                    }
                }
                let mut session = match session {
                    Some(s) => s,
                    None => match through(self.tunnel.as_ref(), Session::open(&self.target, &tab.cancelled)).await {
                        Ok((s, server_id)) => {
                            slot.server_id = server_id;
                            slot.epoch = next_epoch();
                            s
                        }
                        Err(e) => return Step::NotStarted(e),
                    },
                };
                if let Some(running) = tab.running.lock().await.as_mut() {
                    running.server_id = Some(slot.server_id);
                }
                let start = Instant::now();
                let outcome = work(&mut session, &tab.cancelled).await;
                Step::Finished(session, outcome, start.elapsed().as_millis() as u64)
            };
            tokio::select! {
                step = attempt => Some(step),
                _ = abort.notified() => None,
            }
        };
        *tab.running.lock().await = None;
        slot.last_used = Instant::now();
        let cancelled = tab.cancelled.load(Ordering::SeqCst);

        let (session, outcome, elapsed) = match step {
            None => {
                slot.stateful = false;
                return Err(ABORTED.to_string());
            }
            Some(Step::NotStarted(e)) => return Err(e),
            Some(Step::Finished(session, outcome, elapsed)) => (session, outcome, elapsed),
        };
        if let Err(e) = &outcome
            && is_connection_error(e)
        {
            return Err(if std::mem::take(&mut slot.stateful) {
                format!("{} ({})", LOST_SESSION, e)
            } else {
                format!(
                    "Se perdió la conexión con el servidor: {}. Comprueba si la consulta llegó a aplicarse antes de repetirla.",
                    e
                )
            });
        }

        slot.conn = Some(session);
        if changes_state {
            slot.stateful = true;
            slot.epoch = next_epoch();
        }
        match outcome {
            Ok(Ok(value)) => Ok((value, elapsed, slot.epoch)),
            Ok(Err(e)) => Err(e),
            Err(_) if cancelled => Err(if slot.stateful {
                format!("Consulta cancelada. {}", self.cancelled_in_transaction())
            } else {
                "Consulta cancelada.".to_string()
            }),
            Err(e) => Err(e.to_string()),
        }
    }

    fn cancelled_in_transaction(&self) -> &'static str {
        match self.target {
            ConnectTarget::Postgres(_) => {
                "Si tenías una transacción abierta, quedó anulada: ejecuta ROLLBACK."
            }
            ConnectTarget::MySql(_) => {
                "Si tenías una transacción abierta, sigue abierta: confirma con COMMIT o revierte con ROLLBACK."
            }
            ConnectTarget::Sqlite(_) => {
                "Si tenías una transacción abierta, SQLite pudo revertirla entera: compruébalo antes de seguir."
            }
        }
    }

    async fn cancel(&self, tab: &TabSession) -> bool {
        let running = tab.running.lock().await;
        let Some(running) = running.as_ref() else {
            return false;
        };
        tab.cancelled.store(true, Ordering::SeqCst);
        let Some(server_id) = running.server_id else {
            running.abort.notify_one();
            return true;
        };
        if !self.ask_server_to_cancel(server_id).await {
            running.abort.notify_one();
        }
        true
    }

    /// La orden va por el pool: la conexión de la pestaña está ocupada.
    fn ask_server_to_cancel(&self, server_id: i64) -> BoxFuture<'_, bool> {
        Box::pin(async move {
            let request = async {
                match &self.pool {
                    // SQLite se interrumpe solo al ver la marca `cancelled`.
                    ManagedPool::Sqlite(_) => true,
                    ManagedPool::Postgres(pool) => {
                        sqlx::raw_sql(&format!("SELECT pg_cancel_backend({server_id})"))
                            .execute(pool)
                            .await
                            .is_ok()
                    }
                    ManagedPool::MySql(pool) => {
                        sqlx::raw_sql(&format!("KILL QUERY {server_id}"))
                            .execute(pool)
                            .await
                            .is_ok()
                    }
                }
            };
            tokio::time::timeout(Duration::from_secs(10), request)
                .await
                .unwrap_or(false)
        })
    }
}

const STALE_RESULT: &str = "La sesión cambió desde que se mostró este resultado. Vuelve a ejecutar la consulta para editarlo.";
const ABORTED: &str = "Se dejó de esperar al servidor y se cerró la sesión de esta pestaña. Si la consulta modificaba datos, comprueba si llegó a aplicarse.";
const LOST_SESSION: &str = "Se perdió la conexión con el servidor. La transacción sin confirmar, las variables y el USE de esta pestaña se descartaron; la próxima ejecución abrirá una sesión nueva.";

/// Si falla el túnel, cuenta su motivo en vez de «se cortó la conexión».
fn through<'a, T: Send + 'a>(
    tunnel: Option<&'a Tunnel>,
    opening: BoxFuture<'a, Result<T, String>>,
) -> BoxFuture<'a, Result<T, String>> {
    let Some(tunnel) = tunnel else {
        return opening;
    };
    let failed = tunnel.failed();
    Box::pin(async move {
        tokio::select! {
            biased;
            reason = failed => Err(reason),
            result = opening => result,
        }
    })
}

/// Conexiones para el explorador y las órdenes auxiliares. En caja con `Send`
/// explícito (ver `Session::run`).
fn open_pool<'a>(
    target: &'a ConnectTarget,
    config: &'a ConnectionConfig,
) -> BoxFuture<'a, Result<ManagedPool, String>> {
    Box::pin(async move {
        Ok(match target {
            ConnectTarget::Sqlite(opts) => {
                let mut pool_opts = sqlx::sqlite::SqlitePoolOptions::new().max_connections(5);
                if is_memory(config) {
                    // La base en memoria desaparece al cerrarse su última conexión.
                    pool_opts = pool_opts
                        .min_connections(1)
                        .idle_timeout(None)
                        .max_lifetime(None);
                }
                ManagedPool::Sqlite(
                    pool_opts
                        .connect_with(opts.clone())
                        .await
                        .map_err(|e| format!("Error al abrir SQLite: {}", e))?,
                )
            }
            ConnectTarget::Postgres(opts) => ManagedPool::Postgres(
                sqlx::postgres::PgPoolOptions::new()
                    .max_connections(5)
                    .connect_with(opts.clone())
                    .await
                    .map_err(|e| format!("Error al conectar con PostgreSQL: {}", e))?,
            ),
            ConnectTarget::MySql(opts) => ManagedPool::MySql(
                sqlx::mysql::MySqlPoolOptions::new()
                    .max_connections(5)
                    .connect_with(opts.clone())
                    .await
                    .map_err(|e| format!("Error al conectar con MySQL: {}", e))?,
            ),
        })
    })
}

fn is_memory(config: &ConnectionConfig) -> bool {
    matches!(config.file_path.as_deref(), None | Some(":memory:"))
}

fn connect_target(config: &ConnectionConfig) -> Result<ConnectTarget, String> {
    // Opciones tipadas en lugar de una URL: así cualquier carácter vale en la
    // contraseña, el usuario o la ruta.
    let host = config.host.as_deref().unwrap_or("localhost");
    let password = config.password.as_deref().unwrap_or("");
    let database = config.database.as_deref().unwrap_or("").trim();

    Ok(match config.driver {
        DriverType::Sqlite => ConnectTarget::Sqlite(if is_memory(config) {
            SqliteConnectOptions::from_str("sqlite::memory:").map_err(|e| e.to_string())?
        } else {
            let path = config.file_path.as_deref().unwrap_or_default();
            let create = config.create_if_missing.unwrap_or(false);
            if !create && !std::path::Path::new(path).is_file() {
                return Err(format!("No existe el archivo SQLite: {}", path));
            }
            SqliteConnectOptions::new()
                .filename(path)
                .create_if_missing(create)
        }),
        DriverType::Postgres => {
            let ssl = config.ssl_mode.as_deref().unwrap_or("prefer");
            ConnectTarget::Postgres(
                PgConnectOptions::new_without_pgpass()
                    .host(host)
                    .port(config.port.unwrap_or(5432))
                    .username(config.username.as_deref().unwrap_or("postgres"))
                    .password(password)
                    .database(if database.is_empty() {
                        "postgres"
                    } else {
                        database
                    })
                    .ssl_mode(PgSslMode::from_str(ssl).map_err(|e| e.to_string())?),
            )
        }
        DriverType::MySql => {
            // Sin estos ajustes sqlx fija la sesión en UTC y altera sql_mode;
            // aquí se respeta la configuración del servidor, como Workbench.
            let mut opts = MySqlConnectOptions::new()
                .host(host)
                .port(config.port.unwrap_or(3306))
                .username(config.username.as_deref().unwrap_or("root"))
                .password(password)
                .timezone(None::<String>)
                .pipes_as_concat(false)
                .no_engine_substitution(false);
            if !database.is_empty() {
                opts = opts.database(database);
            }
            ConnectTarget::MySql(opts)
        }
    })
}

/// Resultado de una ejecución: se conserva el primer conjunto de filas.
#[derive(Default)]
pub(crate) struct ResultSet {
    pub(crate) columns: Vec<ColumnInfo>,
    pub(crate) rows: Vec<Vec<Value>>,
    pub(crate) affected: u64,
    count: usize,
    unnamed_types: Vec<(usize, u32)>,
}

fn column_info<C: Column>(columns: &[C]) -> Vec<ColumnInfo> {
    columns
        .iter()
        .map(|c| ColumnInfo {
            name: c.name().to_string(),
            data_type: c.type_info().name().to_string(),
        })
        .collect()
}

/// Usa el protocolo de texto (`raw_sql`): admite las órdenes que MySQL no deja
/// preparar y entrega cada valor tal como lo escribe el servidor.
macro_rules! run_on {
    ($conn:expr, $sql:expr, $extract:path, $on_columns:expr) => {{
        let mut set = ResultSet::default();
        {
            let mut stream = sqlx::raw_sql($sql).fetch_many(&mut *$conn);
            let mut open = false;
            while let Some(item) = stream.try_next().await? {
                match item {
                    Either::Left(done) => {
                        set.affected += done.rows_affected();
                        open = false;
                    }
                    Either::Right(row) => {
                        if !open {
                            open = true;
                            set.count += 1;
                            if set.count == 1 {
                                set.columns = column_info(row.columns());
                                $on_columns(&row, &mut set);
                            }
                        }
                        if set.count == 1 {
                            set.rows
                                .push((0..row.len()).map(|i| $extract(&row, i)).collect());
                        }
                    }
                }
            }
        }
        // Sin filas no llegan las columnas: se piden preparando la consulta.
        if set.count == 0 && returns_rows($sql) {
            if let Ok(statement) = (&mut *$conn).prepare($sql).await {
                set.columns = column_info(statement.columns());
            }
        }
        set
    }};
}

impl Session {
    /// Devuelve también el identificador de la conexión en el servidor.
    fn open<'a>(
        target: &'a ConnectTarget,
        cancelled: &'a Arc<AtomicBool>,
    ) -> BoxFuture<'a, Result<(Self, i64), String>> {
        Box::pin(async move {
            let opening = async {
                Ok::<_, sqlx::Error>(match target {
                    ConnectTarget::Postgres(opts) => {
                        let mut conn = opts.connect().await?;
                        // sqlx fija la sesión en UTC; se usa la zona horaria del equipo.
                        set_local_time_zone(&mut conn).await;
                        let id: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                            .fetch_one(&mut conn)
                            .await?;
                        (Session::Postgres(conn), i64::from(id))
                    }
                    ConnectTarget::MySql(opts) => {
                        let mut conn = opts.connect().await?;
                        restore_server_sql_mode(&mut conn).await;
                        let id: u64 =
                            sqlx::query_scalar("SELECT CAST(CONNECTION_ID() AS UNSIGNED)")
                                .fetch_one(&mut conn)
                                .await?;
                        (Session::MySql(conn), id as i64)
                    }
                    ConnectTarget::Sqlite(opts) => {
                        let mut conn = opts.connect().await?;
                        let cancelled = cancelled.clone();
                        conn.lock_handle()
                            .await?
                            .set_progress_handler(1000, move || !cancelled.load(Ordering::Relaxed));
                        (Session::Sqlite(conn), 0)
                    }
                })
            };
            tokio::time::timeout(CONNECT_TIMEOUT, opening)
                .await
                .map_err(|_| "El servidor no respondió a tiempo.".to_string())?
                .map_err(|e| format!("No se pudo abrir la sesión: {}", e))
        })
    }

    fn ping(&mut self) -> BoxFuture<'_, Result<(), sqlx::Error>> {
        Box::pin(async move {
            let ping = async {
                match self {
                    Session::Postgres(c) => c.ping().await,
                    Session::MySql(c) => c.ping().await,
                    Session::Sqlite(c) => c.ping().await,
                }
            };
            tokio::time::timeout(Duration::from_secs(10), ping)
                .await
                .map_err(|_| sqlx::Error::PoolTimedOut)?
        })
    }

    /// Futuro en caja con `Send` explícito: evita el error de "Send is not
    /// general enough" de los ejecutores de sqlx dentro de comandos de Tauri.
    pub(crate) fn run<'a>(&'a mut self, sql: &'a str) -> BoxFuture<'a, Result<ResultSet, sqlx::Error>> {
        Box::pin(async move {
            Ok(match self {
                Session::Postgres(conn) => {
                    run_on!(
                        conn,
                        sql,
                        extract_pg_value,
                        |row: &PgRow, set: &mut ResultSet| {
                            set.unnamed_types = row
                                .columns()
                                .iter()
                                .enumerate()
                                .filter(|(_, c)| c.type_info().name() == "?")
                                .filter_map(|(i, c)| c.type_info().oid().map(|oid| (i, oid.0)))
                                .collect();
                        }
                    )
                }
                Session::MySql(conn) => {
                    run_on!(
                        conn,
                        sql,
                        extract_mysql_value,
                        |_: &MySqlRow, _: &mut ResultSet| {}
                    )
                }
                Session::Sqlite(conn) => {
                    let mut set = run_on!(
                        conn,
                        sql,
                        extract_sqlite_value,
                        |row: &SqliteRow, set: &mut ResultSet| {
                            // Las expresiones no tienen tipo declarado: se usa el del valor.
                            for (i, column) in set.columns.iter_mut().enumerate() {
                                if column.data_type == "NULL"
                                    && let Ok(raw) = row.try_get_raw(i)
                                {
                                    column.data_type = raw.type_info().name().to_string();
                                }
                            }
                        }
                    );
                    // SQLite conserva el contador del último cambio en las demás órdenes.
                    if !matches!(
                        first_word(sql).as_str(),
                        "INSERT" | "UPDATE" | "DELETE" | "REPLACE" | "WITH"
                    ) {
                        set.affected = 0;
                    }
                    set
                }
            })
        })
    }
}

/// sqlx activa IGNORE_SPACE en el saludo y no se puede quitar desde las
/// opciones; se vuelve al `sql_mode` configurado en el servidor.
fn restore_server_sql_mode(conn: &mut MySqlConnection) -> BoxFuture<'_, ()> {
    Box::pin(async move {
        let _ = conn
            .execute(sqlx::raw_sql("SET SESSION sql_mode = @@GLOBAL.sql_mode"))
            .await;
    })
}

fn set_local_time_zone(conn: &mut PgConnection) -> BoxFuture<'_, ()> {
    Box::pin(async move {
        if let Ok(zone) = iana_time_zone::get_timezone() {
            let sql = format!("SET TIME ZONE '{}'", zone.replace('\'', "''"));
            let _ = conn.execute(sqlx::raw_sql(&sql)).await;
        }
    })
}

/// Pone nombre a los tipos propios (enums, extensiones) consultando por el pool,
/// para no interferir con la transacción de la pestaña.
fn resolve_pg_type_names<'a>(pool: &'a sqlx::PgPool, set: &'a mut ResultSet) -> BoxFuture<'a, ()> {
    Box::pin(async move {
        for (index, oid) in std::mem::take(&mut set.unnamed_types) {
            let name: Result<String, _> =
                sqlx::query_scalar("SELECT format_type($1::bigint::oid, NULL)")
                    .bind(i64::from(oid))
                    .fetch_one(pool)
                    .await;
            if let Ok(name) = name {
                set.columns[index].data_type = name;
            }
        }
    })
}

fn is_connection_error(e: &sqlx::Error) -> bool {
    // El servidor puede despedirse con un error propio antes de cortar: FATAL en
    // PostgreSQL; clase 08 o 4031 (inactividad) en MySQL.
    if let sqlx::Error::Database(db) = e {
        if let Some(pg) = db.try_downcast_ref::<PgDatabaseError>() {
            return matches!(pg.severity(), PgSeverity::Fatal | PgSeverity::Panic);
        }
        if let Some(my) = db.try_downcast_ref::<MySqlDatabaseError>() {
            return my.number() == 4031 || my.code().is_some_and(|c| c.starts_with("08"));
        }
        return false;
    }
    matches!(
        e,
        sqlx::Error::Io(_)
            | sqlx::Error::Tls(_)
            | sqlx::Error::Protocol(_)
            | sqlx::Error::WorkerCrashed
    )
}

/// Primera palabra de la sentencia en mayúsculas, sin comentarios iniciales.
fn first_word(sql: &str) -> String {
    let mut rest = sql.trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    loop {
        let after = if rest.starts_with("--") || rest.starts_with('#') {
            rest.split_once('\n').map(|(_, tail)| tail)
        } else if rest.starts_with("/*") && !rest.starts_with("/*!") {
            rest.split_once("*/").map(|(_, tail)| tail)
        } else {
            break;
        };
        rest = after
            .unwrap_or("")
            .trim_start_matches(|c: char| c.is_whitespace() || c == '(');
    }
    rest.chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_uppercase()
}

fn returns_rows(sql: &str) -> bool {
    matches!(
        first_word(sql).as_str(),
        "SELECT" | "WITH" | "SHOW" | "TABLE" | "VALUES" | "PRAGMA" | "DESCRIBE" | "DESC"
    )
}

/// Indica si la sentencia puede dejar estado en la sesión. Ante la duda, sí.
fn changes_session(sql: &str) -> bool {
    !matches!(
        first_word(sql).as_str(),
        "SELECT"
            | "WITH"
            | "SHOW"
            | "TABLE"
            | "VALUES"
            | "DESCRIBE"
            | "DESC"
            | "EXPLAIN"
            | "INSERT"
            | "UPDATE"
            | "DELETE"
            | "REPLACE"
            | "TRUNCATE"
            | "ALTER"
            | "DROP"
    ) || sql.contains('@')
}

/// Entero como número solo si JavaScript puede representarlo sin perder
/// dígitos; si no, como texto exacto (también conserva los ceros de ZEROFILL).
fn integer_value(text: &str) -> Value {
    const MAX_SAFE: i64 = 9_007_199_254_740_991;
    match text.parse::<i64>() {
        Ok(n) if n.abs_diff(0) <= MAX_SAFE as u64 && n.to_string() == text => n.into(),
        _ => Value::String(text.to_string()),
    }
}

fn float_value(text: &str) -> Value {
    text.parse::<f64>()
        .ok()
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number)
        .unwrap_or_else(|| Value::String(text.to_string()))
}

fn hex(prefix: &str, bytes: &[u8], suffix: &str) -> Value {
    let digits: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
    Value::String(format!("{}{}{}", prefix, digits, suffix))
}

/// Binario: texto si es legible; si no, hexadecimal.
fn binary_value(bytes: &[u8], prefix: &str, suffix: &str) -> Value {
    match std::str::from_utf8(bytes) {
        Ok(s)
            if !s
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')) =>
        {
            Value::String(s.to_string())
        }
        _ => hex(prefix, bytes, suffix),
    }
}

/// Nunca se disfraza de NULL un valor que no se pudo leer.
fn unreadable(e: impl std::fmt::Display) -> Value {
    Value::String(format!("<valor no legible: {}>", e))
}

fn extract_sqlite_value(row: &SqliteRow, index: usize) -> Value {
    let raw = match row.try_get_raw(index) {
        Ok(raw) => raw,
        Err(e) => return unreadable(e),
    };
    if raw.is_null() {
        return Value::Null;
    }
    // SQLite guarda el tipo en cada valor, no en la columna.
    let kind = raw.type_info().name().to_string();
    let value = match kind.as_str() {
        "INTEGER" => row
            .try_get_unchecked::<i64, _>(index)
            .map(|v| integer_value(&v.to_string())),
        "REAL" => row
            .try_get_unchecked::<f64, _>(index)
            .map(|v| float_value(&v.to_string())),
        "BLOB" => row
            .try_get_unchecked::<&[u8], _>(index)
            .map(|v| binary_value(v, "X'", "'")),
        _ => row.try_get_unchecked::<String, _>(index).map(Value::String),
    };
    value.unwrap_or_else(unreadable)
}

fn extract_pg_value(row: &PgRow, index: usize) -> Value {
    let raw = match row.try_get_raw(index) {
        Ok(raw) => raw,
        Err(e) => return unreadable(e),
    };
    if raw.is_null() {
        return Value::Null;
    }
    let text = match raw.as_str() {
        Ok(text) => text,
        Err(e) => return unreadable(e),
    };
    match raw.type_info().name() {
        "INT2" | "INT4" | "INT8" | "OID" => integer_value(text),
        "FLOAT4" | "FLOAT8" => float_value(text),
        "BOOL" => Value::Bool(text == "t"),
        _ => Value::String(text.to_string()),
    }
}

fn extract_mysql_value(row: &MySqlRow, index: usize) -> Value {
    let bytes = match row.try_get_unchecked::<Option<&[u8]>, _>(index) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Value::Null,
        Err(e) => return unreadable(e),
    };
    let kind = row.column(index).type_info().name();
    match kind {
        "BIT" => {
            let number = bytes.iter().fold(0u64, |n, b| (n << 8) | u64::from(*b));
            return integer_value(&number.to_string());
        }
        "GEOMETRY" => return hex("0x", bytes, ""),
        _ => {}
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return hex("0x", bytes, "");
    };
    match kind {
        "FLOAT" | "DOUBLE" => float_value(text),
        "BOOLEAN" | "YEAR" => integer_value(text),
        _ if kind.contains("INT") => integer_value(text),
        _ if kind.contains("BINARY") || kind.contains("BLOB") => binary_value(bytes, "0x", ""),
        _ => Value::String(text.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config(id: &str, driver: DriverType, file_path: Option<&str>) -> ConnectionConfig {
        ConnectionConfig {
            id: id.into(),
            name: id.into(),
            driver,
            host: Some("127.0.0.1".into()),
            port: None,
            username: None,
            password: None,
            database: None,
            file_path: file_path.map(Into::into),
            ssl_mode: None,
            ssh: None,
            create_if_missing: None,
        }
    }

    async fn run(m: &DatabaseManager, tab: &str, sql: &str) -> QueryResult {
        m.execute_query("c", tab, sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    async fn sqlite() -> DatabaseManager {
        let m = DatabaseManager::new();
        m.connect(config("c", DriverType::Sqlite, Some(":memory:")))
            .await
            .unwrap();
        m
    }

    #[test]
    fn los_enteros_grandes_conservan_sus_digitos() {
        assert_eq!(integer_value("42"), json!(42));
        assert_eq!(
            integer_value("9007199254740991"),
            json!(9007199254740991i64)
        );
        assert_eq!(integer_value("9007199254740993"), json!("9007199254740993"));
        assert_eq!(
            integer_value("18446744073709551615"),
            json!("18446744073709551615")
        );
        assert_eq!(
            integer_value("-9223372036854775808"),
            json!("-9223372036854775808")
        );
        assert_eq!(integer_value("007"), json!("007"));
    }

    #[test]
    fn clasifica_sentencias() {
        assert_eq!(first_word("-- hola\n/* x */ (select 1)"), "SELECT");
        assert!(changes_session("BEGIN"));
        assert!(changes_session("SELECT 1 INTO @x"));
        assert!(!changes_session("SELECT 1"));
    }

    #[tokio::test]
    async fn sqlite_no_altera_los_valores() {
        let m = sqlite().await;
        run(&m, "t", "CREATE TABLE a(v TEXT, n INTEGER, b BLOB)").await;
        run(&m, "t", "INSERT INTO a VALUES('1.50', 9007199254740993, x'00ff'), ('null', 1, NULL), ('2024-01-01 10:00:00', 2, 'hola')").await;
        let r = run(&m, "t", "SELECT v, n, b FROM a").await;
        assert_eq!(
            r.rows,
            vec![
                vec![json!("1.50"), json!("9007199254740993"), json!("X'00ff'")],
                vec![json!("null"), json!(1), Value::Null],
                vec![json!("2024-01-01 10:00:00"), json!(2), json!("hola")],
            ]
        );
    }

    #[tokio::test]
    async fn sin_filas_se_ven_las_columnas() {
        let m = sqlite().await;
        run(&m, "t", "CREATE TABLE a(x INTEGER, y TEXT)").await;
        let r = run(&m, "t", "SELECT * FROM a").await;
        let names: Vec<_> = r.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["x", "y"]);
        assert!(r.rows.is_empty());
    }

    #[tokio::test]
    async fn cada_pestana_tiene_su_sesion() {
        let m = sqlite().await;
        run(&m, "t1", "CREATE TEMP TABLE mia(x)").await;
        run(&m, "t1", "SELECT * FROM mia").await;
        assert!(
            m.execute_query("c", "t2", "SELECT * FROM mia")
                .await
                .is_err()
        );
        m.close_session("t1").await;
        assert!(
            m.execute_query("c", "t1", "SELECT * FROM mia")
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn rollback_revierte_y_cerrar_la_pestana_tambien() {
        let m = sqlite().await;
        run(&m, "t", "CREATE TABLE a(x)").await;
        run(&m, "t", "BEGIN").await;
        assert_eq!(
            run(&m, "t", "INSERT INTO a VALUES(1)").await.rows_affected,
            1
        );
        run(&m, "t", "ROLLBACK").await;
        run(&m, "t", "BEGIN").await;
        run(&m, "t", "INSERT INTO a VALUES(2)").await;
        m.close_session("t").await;
        assert_eq!(
            run(&m, "t", "SELECT COUNT(*) FROM a").await.rows[0][0],
            json!(0)
        );
    }

    #[tokio::test]
    async fn sqlite_crea_el_archivo_solo_si_se_pide() {
        let path = std::env::temp_dir().join(format!("datasybil %20 #{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let m = DatabaseManager::new();
        let mut cfg = config("c", DriverType::Sqlite, path.to_str());
        assert!(m.connect(cfg.clone()).await.is_err());
        assert!(!path.exists());
        cfg.create_if_missing = Some(true);
        m.connect(cfg).await.unwrap();
        run(&m, "t", "CREATE TABLE a(x)").await;
        assert!(path.exists());
    }

    /// Requiere un MySQL de pruebas: DATASYBIL_TEST_MYSQL="puerto,usuario,clave"
    /// (la base `datasybil_test` se borra y se crea de nuevo).
    #[tokio::test]
    #[ignore]
    async fn mysql_real() {
        let settings = std::env::var("DATASYBIL_TEST_MYSQL").expect("DATASYBIL_TEST_MYSQL");
        let parts: Vec<&str> = settings.split(',').collect();
        let mut cfg = config("c", DriverType::MySql, None);
        cfg.port = Some(parts[0].parse().unwrap());
        cfg.username = Some(parts[1].into());
        cfg.password = Some(parts[2].into());
        let m = DatabaseManager::new();
        m.connect(cfg).await.unwrap();

        for sql in [
            "DROP DATABASE IF EXISTS datasybil_test",
            "CREATE DATABASE datasybil_test",
            "USE datasybil_test",
            "CREATE TABLE v(tel VARCHAR(30), cod VARCHAR(30), n VARCHAR(10), j JSON, big BIGINT, dec_g DECIMAL(40,2), t TIME, b BIT(8), y YEAR, e ENUM('a','b'), dt DATETIME, g POINT, tb TINYINT(1), f FLOAT, bin BINARY(2), u BIGINT UNSIGNED)",
            "INSERT INTO v VALUES('12345678901234567890123','1.50','null','{\"a\": 1}',9007199254740993,12345678901234567890123456789012345678.12,'30:00:00',b'101',2026,'a','2026-12-17 10:00:00',ST_GeomFromText('POINT(1 2)'),1,1.1,x'00ff',18446744073709551615)",
        ] {
            run(&m, "t", sql).await;
        }
        let mut row = run(&m, "t", "SELECT * FROM v").await.rows.remove(0);
        let point = row.remove(11);
        assert!(point.as_str().unwrap().starts_with("0x"));
        assert_eq!(
            row,
            vec![
                json!("12345678901234567890123"),
                json!("1.50"),
                json!("null"),
                json!("{\"a\": 1}"),
                json!("9007199254740993"),
                json!("12345678901234567890123456789012345678.12"),
                json!("30:00:00"),
                json!(5),
                json!(2026),
                json!("a"),
                json!("2026-12-17 10:00:00"),
                json!(1),
                json!(1.1),
                json!("0x00ff"),
                json!("18446744073709551615"),
            ]
        );
        assert_eq!(
            run(&m, "t", "SELECT * FROM v WHERE 1=0")
                .await
                .columns
                .len(),
            16
        );

        // La sesión se conserva entre ejecuciones y no se mezcla con otra pestaña.
        run(&m, "t", "SET @x = 5").await;
        assert_eq!(run(&m, "t", "SELECT @x").await.rows[0][0], json!(5));
        assert_eq!(run(&m, "otra", "SELECT @x").await.rows[0][0], Value::Null);
        run(&m, "t", "START TRANSACTION").await;
        assert_eq!(run(&m, "t", "DELETE FROM v").await.rows_affected, 1);
        assert_eq!(
            run(&m, "otra", "SELECT COUNT(*) FROM datasybil_test.v")
                .await
                .rows[0][0],
            json!(1)
        );
        run(&m, "t", "ROLLBACK").await;
        assert_eq!(
            run(&m, "t", "SELECT COUNT(*) FROM v").await.rows[0][0],
            json!(1)
        );

        // Órdenes que MySQL no permite preparar.
        for sql in [
            "LOCK TABLES v READ",
            "UNLOCK TABLES",
            "CREATE PROCEDURE p() BEGIN SELECT 1 AS uno; SELECT 2 AS dos; END",
            "CREATE TRIGGER tr BEFORE INSERT ON v FOR EACH ROW SET NEW.y = 2020",
        ] {
            run(&m, "t", sql).await;
        }
        let call = run(&m, "t", "CALL p()").await;
        assert_eq!(call.rows, vec![vec![json!(1)]]);
        assert!(call.notice.is_some());

        // Misma zona horaria y sql_mode que el servidor.
        let r = run(&m, "t", "SELECT @@session.time_zone = @@global.time_zone, @@session.sql_mode = @@global.sql_mode").await;
        assert_eq!(r.rows[0], vec![json!(1), json!(1)]);

        // Una consulta lenta no bloquea otra conexión aunque se abra una nueva.
        let m = Arc::new(m);
        let slow = {
            let m = m.clone();
            tokio::spawn(async move { m.execute_query("c", "lenta", "SELECT SLEEP(3)").await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        let begin = Instant::now();
        assert!(
            m.execute_query("c", "lenta", "SELECT 1")
                .await
                .unwrap_err()
                .contains("ejecución")
        );
        m.connect(config("otra", DriverType::Sqlite, Some(":memory:")))
            .await
            .unwrap();
        run(&m, "t", "SELECT 1").await;
        assert!(begin.elapsed() < Duration::from_secs(1));
        slow.await.unwrap().unwrap();

        // Si el servidor corta la sesión con una transacción abierta, se avisa.
        run(&m, "t", "BEGIN").await;
        let id = run(&m, "t", "SELECT CONNECTION_ID()").await.rows[0][0].to_string();
        run(&m, "otra", &format!("KILL {id}")).await;
        let error = m.execute_query("c", "t", "SELECT 1").await.unwrap_err();
        assert!(error.contains("se descartaron"), "{error}");
        run(&m, "t", "SELECT 1").await;

        run(&m, "t", "DROP DATABASE datasybil_test").await;
    }

    /// Requiere un PostgreSQL de pruebas: DATASYBIL_TEST_PG="puerto,usuario,clave".
    /// (el esquema `datasybil_test` se borra y se crea de nuevo).
    #[tokio::test]
    #[ignore]
    async fn postgres_real() {
        let settings = std::env::var("DATASYBIL_TEST_PG").expect("DATASYBIL_TEST_PG");
        let parts: Vec<&str> = settings.split(',').collect();
        let mut cfg = config("c", DriverType::Postgres, None);
        cfg.port = Some(parts[0].parse().unwrap());
        cfg.username = Some(parts[1].into());
        cfg.password = Some(parts[2].into());
        let m = DatabaseManager::new();
        m.connect(cfg).await.unwrap();

        run(&m, "t", "CREATE TYPE pg_temp.color AS ENUM ('rojo')").await;
        let r = run(&m, "t", "SELECT 'rojo'::pg_temp.color, 123456789012345678901234567890123.45::numeric, 9007199254740993::int8, true, ARRAY[1,2], '10.0.0.1'::inet, '1 day'::interval, '{\"a\": 1}'::jsonb, NULL::text, '\\x00ff'::bytea, 1.5::float8").await;
        assert_eq!(
            r.rows[0],
            vec![
                json!("rojo"),
                json!("123456789012345678901234567890123.45"),
                json!("9007199254740993"),
                json!(true),
                json!("{1,2}"),
                json!("10.0.0.1"),
                json!("1 day"),
                json!("{\"a\": 1}"),
                Value::Null,
                json!("\\x00ff"),
                json!(1.5),
            ]
        );
        assert_ne!(r.columns[0].data_type, "?");

        run(&m, "t", "CREATE TEMP TABLE a(x int)").await;
        assert_eq!(run(&m, "t", "SELECT * FROM a").await.columns.len(), 1);
        run(&m, "t", "BEGIN").await;
        assert_eq!(
            run(&m, "t", "INSERT INTO a VALUES (1),(2)")
                .await
                .rows_affected,
            2
        );
        run(&m, "t", "ROLLBACK").await;
        assert_eq!(
            run(&m, "t", "SELECT count(*) FROM a").await.rows[0][0],
            json!(0)
        );
        assert_ne!(run(&m, "t", "SHOW TimeZone").await.rows[0][0], json!("UTC"));

        // Valores especiales, tal como los escribe el servidor.
        let r = run(&m, "t", "SELECT 'NaN'::float8, '00000000-0000-0000-0000-000000000001'::uuid, '2026-12-17 10:00:00'::timestamp, '0044-03-15 BC'::date, 'null'::text, '1.50'::varchar, 'NaN'::numeric").await;
        assert_eq!(
            r.rows[0],
            vec![
                json!("NaN"), json!("00000000-0000-0000-0000-000000000001"), json!("2026-12-17 10:00:00"),
                json!("0044-03-15 BC"), json!("null"), json!("1.50"), json!("NaN"),
            ]
        );

        // Introspección, funciones y procedimientos.
        run(&m, "t", "DROP SCHEMA IF EXISTS datasybil_test CASCADE").await;
        run(&m, "t", "CREATE SCHEMA datasybil_test").await;
        run(&m, "t", "CREATE TABLE datasybil_test.cliente(id serial PRIMARY KEY, nombre text NOT NULL)").await;
        run(&m, "t", "CREATE FUNCTION datasybil_test.f() RETURNS int AS $$ BEGIN RETURN 7; END; $$ LANGUAGE plpgsql").await;
        assert_eq!(run(&m, "t", "SELECT datasybil_test.f()").await.rows[0][0], json!(7));
        let r = run(&m, "t", "INSERT INTO datasybil_test.cliente(nombre) VALUES ('Ana') RETURNING id").await;
        assert_eq!(r.rows[0][0], json!(1));
        let meta = m.get_schema_metadata("c").await.unwrap();
        let schema = meta.schemas.iter().find(|s| s.name == "datasybil_test").unwrap();
        let columns = &schema.tables.iter().find(|t| t.name == "cliente").unwrap().columns;
        assert!(columns[0].is_primary_key && !columns[1].is_primary_key);

        // Un error aborta la transacción, pero la sesión sigue y admite ROLLBACK.
        run(&m, "t", "BEGIN").await;
        assert!(m.execute_query("c", "t", "SELECT 1/0").await.is_err());
        let error = m.execute_query("c", "t", "SELECT 1").await.unwrap_err();
        assert!(error.contains("aborted"), "{error}");
        run(&m, "t", "ROLLBACK").await;
        run(&m, "t", "SELECT 1").await;

        // COPY desde el cliente no está soportado: debe dar error, no colgarse.
        let copy = tokio::time::timeout(
            Duration::from_secs(5),
            m.execute_query("c", "copia", "COPY datasybil_test.cliente FROM STDIN"),
        )
        .await;
        assert!(copy.expect("COPY se quedó colgado").is_err());

        // Si el servidor corta la sesión con una transacción abierta, se avisa.
        run(&m, "t", "BEGIN").await;
        let pid = run(&m, "t", "SELECT pg_backend_pid()").await.rows[0][0].to_string();
        run(&m, "otra", &format!("SELECT pg_terminate_backend({pid})")).await;
        let error = m.execute_query("c", "t", "SELECT 1").await.unwrap_err();
        assert!(error.contains("se descartaron"), "{error}");
        run(&m, "t", "DROP SCHEMA datasybil_test CASCADE").await;
    }
}
