//! Edición de filas de un resultado. Solo se admite cuando cada fila del
//! resultado corresponde a una fila de una única tabla con clave primaria.
//!
//! El SQL se genera aquí, se enseña tal cual y al aplicarlo se vuelve a generar
//! y se exige que sea idéntico. Antes de cada cambio se relee la fila: si otro
//! la modificó, no se aplica nada.

use crate::db::{DatabaseManager, Session, Work};
use crate::models::DriverType;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlparser::ast::{
    Expr, GroupByExpr, Ident, ObjectName, SelectItem, SetExpr, Statement, TableFactor,
};
use sqlparser::dialect::{Dialect, MySqlDialect, PostgreSqlDialect, SQLiteDialect};
use sqlparser::parser::Parser;
use std::sync::atomic::{AtomicBool, Ordering};

/// Resultado que se quiere editar.
#[derive(Debug, Clone, Deserialize)]
pub struct EditSource {
    pub id: String,
    pub session_id: String,
    pub epoch: u64,
    pub sql: String,
    /// Nombres de las columnas mostradas, en orden.
    pub columns: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Change {
    /// `row` es la fila tal como se mostró; `set`, columna → texto nuevo o NULL.
    Update {
        row: Vec<Value>,
        set: Vec<(usize, Option<String>)>,
    },
    Delete {
        row: Vec<Value>,
    },
    Insert {
        set: Vec<(usize, Option<String>)>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct EditColumn {
    pub editable: bool,
    pub nullable: bool,
    pub primary_key: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ApplyResult {
    pub applied: usize,
    /// Había una transacción abierta: falta que el usuario haga COMMIT.
    pub pending_commit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Integer,
    Decimal,
    Float,
    Binary,
    /// Sin tipo declarado (SQLite): manda el tipo del valor.
    Untyped,
    Unsupported,
    Other,
}

#[derive(Debug, Clone)]
struct TableColumn {
    name: String,
    kind: Kind,
    nullable: bool,
    primary_key: bool,
    generated: bool,
}

struct Target {
    driver: DriverType,
    /// Nombre entrecomillado, con el mismo alcance que escribió el usuario.
    table: String,
    /// Columna de la tabla para cada columna del resultado.
    columns: Vec<Option<TableColumn>>,
    /// MySQL sin NO_BACKSLASH_ESCAPES.
    backslash_escapes: bool,
}

struct Planned {
    /// Consulta que relee la fila y los valores que debe devolver.
    check: Option<(String, Vec<Value>)>,
    sql: String,
}

const NOT_A_SINGLE_TABLE: &str = "Solo se pueden editar resultados de un SELECT sobre una única tabla, sin JOIN, GROUP BY, DISTINCT ni UNION.";

enum Projection {
    All,
    Column(Ident),
    Expression,
}

/// Tabla y columnas de un SELECT cuyas filas son filas de esa tabla.
fn parse_source(sql: &str, driver: &DriverType) -> Result<(Vec<Ident>, Vec<Projection>), String> {
    let dialect: Box<dyn Dialect> = match driver {
        DriverType::Postgres => Box::new(PostgreSqlDialect {}),
        DriverType::MySql => Box::new(MySqlDialect {}),
        DriverType::Sqlite => Box::new(SQLiteDialect {}),
    };
    let refuse = || NOT_A_SINGLE_TABLE.to_string();
    let mut statements = Parser::parse_sql(dialect.as_ref(), sql).map_err(|_| refuse())?;
    let (1, Some(Statement::Query(query))) = (statements.len(), statements.pop()) else {
        return Err(refuse());
    };
    let SetExpr::Select(select) = *query.body else {
        return Err(refuse());
    };
    let plain_group = matches!(&select.group_by, GroupByExpr::Expressions(e, m) if e.is_empty() && m.is_empty());
    if query.with.is_some()
        || !query.locks.is_empty()
        || select.distinct.is_some()
        || select.into.is_some()
        || select.having.is_some()
        || !plain_group
        || select.from.len() != 1
        || !select.from[0].joins.is_empty()
    {
        return Err(refuse());
    }
    let TableFactor::Table {
        name: ObjectName(table),
        args: None,
        ..
    } = select.from[0].relation.clone()
    else {
        return Err(refuse());
    };
    let column = |expr: Expr| match expr {
        Expr::Identifier(name) => Projection::Column(name),
        Expr::CompoundIdentifier(mut parts) => {
            parts.pop().map_or(Projection::Expression, Projection::Column)
        }
        _ => Projection::Expression,
    };
    let projection = select
        .projection
        .into_iter()
        .map(|item| match item {
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => Projection::All,
            SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => column(expr),
        })
        .collect();
    Ok((table, projection))
}

fn quote_name(name: &str, driver: &DriverType) -> String {
    match driver {
        DriverType::MySql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

/// PostgreSQL pasa a minúsculas los nombres sin comillas.
fn resolved_name(ident: &Ident, driver: &DriverType) -> String {
    if matches!(driver, DriverType::Postgres) && ident.quote_style.is_none() {
        ident.value.to_lowercase()
    } else {
        ident.value.clone()
    }
}

fn same_name(a: &str, b: &str, driver: &DriverType) -> bool {
    match driver {
        DriverType::Postgres => a == b,
        _ => a.to_lowercase() == b.to_lowercase(),
    }
}

/// Relaciona cada columna mostrada con la de la tabla.
fn map_columns(
    projection: &[Projection],
    table: &[TableColumn],
    shown: &[String],
    driver: &DriverType,
) -> Result<Vec<Option<TableColumn>>, String> {
    let mut columns: Vec<Option<TableColumn>> = Vec::new();
    for item in projection {
        match item {
            Projection::All => {
                for column in table {
                    // `*` debe dar exactamente las columnas de la tabla.
                    match shown.get(columns.len()) {
                        Some(name) if same_name(name, &column.name, driver) => {}
                        _ => return Err("La estructura de la tabla cambió. Vuelve a ejecutar la consulta.".into()),
                    }
                    columns.push(Some(column.clone()));
                }
            }
            Projection::Column(ident) => {
                let name = resolved_name(ident, driver);
                columns.push(table.iter().find(|c| same_name(&c.name, &name, driver)).cloned());
            }
            Projection::Expression => columns.push(None),
        }
    }
    if columns.len() != shown.len() {
        return Err("La estructura de la tabla cambió. Vuelve a ejecutar la consulta.".into());
    }
    // La misma columna dos veces: solo la primera es editable.
    for i in 1..columns.len() {
        let (before, rest) = columns.split_at_mut(i);
        if let Some(current) = &rest[0]
            && before.iter().flatten().any(|c| c.name == current.name)
        {
            rest[0] = None;
        }
    }
    let keys: Vec<_> = table.iter().filter(|c| c.primary_key).collect();
    if keys.is_empty() {
        return Err("La tabla no tiene clave primaria (o es una vista): no se puede identificar cada fila.".into());
    }
    if let Some(missing) = keys
        .iter()
        .find(|k| !columns.iter().flatten().any(|c| c.name == k.name))
    {
        return Err(format!(
            "Incluye la columna «{}» en el SELECT: es parte de la clave primaria.",
            missing.name
        ));
    }
    Ok(columns)
}

fn text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

fn mysql_kind(data_type: &str) -> Kind {
    let word: String = data_type
        .chars()
        .take_while(|c| c.is_ascii_alphabetic())
        .collect::<String>()
        .to_lowercase();
    match word.as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" | "bit" | "year" => {
            Kind::Integer
        }
        "decimal" | "numeric" => Kind::Decimal,
        "float" | "double" | "real" => Kind::Float,
        "binary" | "varbinary" | "tinyblob" | "blob" | "mediumblob" | "longblob" => Kind::Binary,
        "geometry" | "point" | "linestring" | "polygon" | "multipoint" | "multilinestring"
        | "multipolygon" | "geomcollection" | "geometrycollection" | "vector" => Kind::Unsupported,
        _ => Kind::Other,
    }
}

/// Afinidad de tipos de SQLite (https://www.sqlite.org/datatype3.html, 3.1).
fn sqlite_kind(data_type: &str) -> Kind {
    let t = data_type.to_uppercase();
    let has = |words: &[&str]| words.iter().any(|w| t.contains(w));
    if has(&["INT"]) {
        Kind::Integer
    } else if has(&["CHAR", "CLOB", "TEXT"]) {
        Kind::Other
    } else if t.is_empty() || has(&["BLOB"]) {
        Kind::Untyped
    } else if has(&["REAL", "FLOA", "DOUB"]) {
        Kind::Float
    } else {
        Kind::Other
    }
}

async fn read_table(
    session: &mut Session,
    driver: &DriverType,
    parts: &[Ident],
) -> Result<Result<(String, Vec<TableColumn>, bool), String>, sqlx::Error> {
    let names: Vec<String> = parts.iter().map(|p| resolved_name(p, driver)).collect();
    let table = names
        .iter()
        .map(|n| quote_name(n, driver))
        .collect::<Vec<_>>()
        .join(".");
    let mut backslash_escapes = false;
    let columns: Vec<TableColumn> = match driver {
        DriverType::Sqlite => {
            let (schema, name) = match names.as_slice() {
                [name] => (String::new(), name),
                [schema, name] => (format!("{}.", quote_name(schema, driver)), name),
                _ => return Ok(Err(NOT_A_SINGLE_TABLE.into())),
            };
            // cid, name, type, notnull, dflt_value, pk, hidden
            let sql = format!("PRAGMA {schema}table_xinfo({})", quote_name(name, driver));
            let rows = session.run(&sql).await?.rows;
            rows.iter()
                .filter(|r| r[6] != 1)
                .map(|r| TableColumn {
                    name: text(&r[1]),
                    kind: sqlite_kind(&text(&r[2])),
                    nullable: r[3] == 0 && r[5] == 0,
                    primary_key: r[5] != 0,
                    generated: r[6] != 0,
                })
                .collect()
        }
        DriverType::MySql => {
            let mode = session.run("SELECT @@SESSION.sql_mode").await?.rows;
            backslash_escapes = !text(&mode[0][0]).contains("NO_BACKSLASH_ESCAPES");
            let name = names.last().map(String::as_str).unwrap_or_default();
            let schema = match names.as_slice() {
                [schema, _] => string_literal(schema, driver, backslash_escapes),
                _ => "DATABASE()".to_string(),
            };
            // Sin transacciones, un fallo a medias dejaría cambios aplicados.
            let sql = format!(
                "SELECT t.ENGINE FROM information_schema.TABLES t JOIN information_schema.ENGINES e ON e.ENGINE = t.ENGINE WHERE t.TABLE_SCHEMA = {schema} AND t.TABLE_NAME = {} AND e.TRANSACTIONS <> 'YES'",
                string_literal(name, driver, backslash_escapes)
            );
            if let Some(row) = session.run(&sql).await?.rows.first() {
                return Ok(Err(format!(
                    "La tabla usa el motor {}, que no admite transacciones: edítala con sentencias UPDATE.",
                    text(&row[0])
                )));
            }
            // Field, Type, Null, Key, Default, Extra
            let rows = session.run(&format!("SHOW COLUMNS FROM {table}")).await?.rows;
            rows.iter()
                .filter(|r| !text(&r[5]).to_uppercase().contains("INVISIBLE"))
                .map(|r| TableColumn {
                    name: text(&r[0]),
                    kind: mysql_kind(&text(&r[1])),
                    nullable: text(&r[2]) == "YES",
                    primary_key: text(&r[3]) == "PRI",
                    generated: {
                        let extra = text(&r[5]).to_uppercase();
                        extra.contains("VIRTUAL GENERATED") || extra.contains("STORED GENERATED")
                    },
                })
                .collect()
        }
        DriverType::Postgres => {
            // attgenerated no existe antes de PostgreSQL 12: por eso va por JSON.
            let sql = format!(
                "SELECT a.attname::text, a.attnotnull, COALESCE(to_jsonb(a)->>'attgenerated', '') <> '', \
                 EXISTS (SELECT 1 FROM pg_catalog.pg_index i WHERE i.indrelid = a.attrelid AND i.indisprimary AND a.attnum = ANY (i.indkey)) \
                 FROM pg_catalog.pg_attribute a \
                 WHERE a.attrelid = to_regclass({}) AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
                string_literal(&table, driver, false)
            );
            let rows = session.run(&sql).await?.rows;
            let yes = Value::Bool(true);
            rows.iter()
                .map(|r| TableColumn {
                    name: text(&r[0]),
                    kind: Kind::Other,
                    nullable: r[1] != yes,
                    primary_key: r[3] == yes,
                    generated: r[2] == yes,
                })
                .collect()
        }
    };
    if columns.is_empty() {
        return Ok(Err(format!("No se encontró la tabla {table}.")));
    }
    Ok(Ok((table, columns, backslash_escapes)))
}

async fn resolve(
    session: &mut Session,
    driver: &DriverType,
    source: &EditSource,
) -> Result<Result<Target, String>, sqlx::Error> {
    let (parts, projection) = match parse_source(&source.sql, driver) {
        Ok(parsed) => parsed,
        Err(e) => return Ok(Err(e)),
    };
    let (table, columns, backslash_escapes) = match read_table(session, driver, &parts).await? {
        Ok(found) => found,
        Err(e) => return Ok(Err(e)),
    };
    Ok(
        map_columns(&projection, &columns, &source.columns, driver).map(|columns| Target {
            driver: driver.clone(),
            table,
            columns,
            backslash_escapes,
        }),
    )
}

fn string_literal(value: &str, driver: &DriverType, backslash_escapes: bool) -> String {
    let quoted = value.replace('\'', "''");
    match driver {
        // E'...' vale con cualquier standard_conforming_strings.
        DriverType::Postgres if value.contains('\\') => {
            format!("E'{}'", quoted.replace('\\', "\\\\"))
        }
        DriverType::MySql if backslash_escapes => format!("'{}'", quoted.replace('\\', "\\\\")),
        _ => format!("'{quoted}'"),
    }
}

/// `-12.5`, `3`, `1e10`: nada que no sea un número literal en los tres motores.
fn is_number(value: &str) -> bool {
    let unsigned = value.strip_prefix('-').unwrap_or(value);
    unsigned.starts_with(|c: char| c.is_ascii_digit())
        && value.parse::<f64>().is_ok_and(f64::is_finite)
}

fn is_hex(digits: &str) -> bool {
    !digits.is_empty()
        && digits.len().is_multiple_of(2)
        && digits.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Target {
    fn string(&self, value: &str) -> String {
        string_literal(value, &self.driver, self.backslash_escapes)
    }

    fn name(&self, column: &TableColumn) -> String {
        quote_name(&column.name, &self.driver)
    }

    /// Literal binario tal como se muestra en la cuadrícula: `0x00ff`, `X'00ff'`.
    fn binary(&self, column: &TableColumn, value: &str) -> Option<String> {
        let digits = match (&self.driver, column.kind) {
            (DriverType::MySql, Kind::Binary) => value.strip_prefix("0x"),
            (DriverType::Sqlite, Kind::Untyped) => value
                .strip_prefix("X'")
                .and_then(|rest| rest.strip_suffix('\'')),
            _ => None,
        }?;
        is_hex(digits).then(|| value.to_string())
    }

    /// Valor que vino del servidor.
    fn original(&self, column: &TableColumn, value: &Value) -> String {
        match value {
            Value::Null => "NULL".into(),
            Value::Bool(b) => (if *b { "TRUE" } else { "FALSE" }).into(),
            Value::Number(n) => n.to_string(),
            other => {
                let text = text(other);
                let numeric = matches!(column.kind, Kind::Integer | Kind::Decimal);
                if numeric && is_number(&text) {
                    text
                } else {
                    self.binary(column, &text).unwrap_or_else(|| self.string(&text))
                }
            }
        }
    }

    /// Texto que escribió el usuario. `previous` es el valor que tenía la celda.
    fn typed(
        &self,
        column: &TableColumn,
        value: Option<&str>,
        previous: Option<&Value>,
    ) -> Result<String, String> {
        let Some(value) = value else {
            return Ok("NULL".into());
        };
        let trimmed = value.trim();
        match column.kind {
            Kind::Integer | Kind::Decimal | Kind::Float => {
                // MySQL no estricto guardaría 0 y SQLite, el texto: se avisa antes.
                if !is_number(trimmed) {
                    return Err(format!("«{value}» no es un número válido para la columna «{}».", column.name));
                }
                Ok(trimmed.to_string())
            }
            Kind::Untyped if matches!(previous, Some(Value::Number(_))) && is_number(trimmed) => {
                Ok(trimmed.to_string())
            }
            _ => Ok(self.binary(column, value).unwrap_or_else(|| self.string(value))),
        }
    }

    fn assignments<'a>(
        &'a self,
        set: &'a [(usize, Option<String>)],
        row: Option<&'a [Value]>,
    ) -> Result<Vec<(usize, &'a TableColumn, String)>, String> {
        set.iter()
            .map(|(index, value)| {
                let column = self
                    .columns
                    .get(*index)
                    .and_then(Option::as_ref)
                    .filter(|c| !c.generated && c.kind != Kind::Unsupported)
                    .ok_or("Hay un cambio en una columna que no se puede editar.")?;
                let previous = row.and_then(|r| r.get(*index));
                Ok((*index, column, self.typed(column, value.as_deref(), previous)?))
            })
            .collect()
    }

    fn row_filter(&self, row: &[Value]) -> Result<String, String> {
        if row.len() != self.columns.len() {
            return Err("La fila no corresponde a este resultado.".into());
        }
        let mut parts = Vec::new();
        for (column, value) in self.columns.iter().zip(row) {
            if let Some(column) = column.as_ref().filter(|c| c.primary_key) {
                if value.is_null() {
                    return Err("La fila tiene la clave primaria en NULL: no se puede identificar.".into());
                }
                parts.push(format!("{} = {}", self.name(column), self.original(column, value)));
            }
        }
        Ok(parts.join(" AND "))
    }

    /// Relectura de la clave y de `indexes`, con los valores que se mostraron.
    fn check(&self, row: &[Value], filter: &str, indexes: &[usize]) -> (String, Vec<Value>) {
        let shown: Vec<_> = self
            .columns
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.as_ref().map(|c| (i, c)))
            .filter(|(i, c)| c.primary_key || indexes.contains(i))
            .collect();
        let names: Vec<_> = shown.iter().map(|(_, c)| self.name(c)).collect();
        // Bloquea la fila hasta aplicar el cambio (SQLite ya bloquea la base).
        let lock = match self.driver {
            DriverType::Sqlite => "",
            _ => " FOR UPDATE",
        };
        (
            format!("SELECT {} FROM {} WHERE {filter}{lock}", names.join(", "), self.table),
            shown.iter().map(|(i, _)| row[*i].clone()).collect(),
        )
    }

    fn plan(&self, change: &Change) -> Result<Planned, String> {
        Ok(match change {
            Change::Update { row, set } => {
                let filter = self.row_filter(row)?;
                let assignments = self.assignments(set, Some(row))?;
                if assignments.is_empty() {
                    return Err("Hay una fila sin cambios.".into());
                }
                let indexes: Vec<_> = assignments.iter().map(|(i, _, _)| *i).collect();
                let list: Vec<_> = assignments
                    .iter()
                    .map(|(_, c, v)| format!("{} = {v}", self.name(c)))
                    .collect();
                Planned {
                    check: Some(self.check(row, &filter, &indexes)),
                    sql: format!("UPDATE {} SET {} WHERE {filter};", self.table, list.join(", ")),
                }
            }
            Change::Delete { row } => {
                let filter = self.row_filter(row)?;
                let all: Vec<_> = (0..row.len()).collect();
                Planned {
                    check: Some(self.check(row, &filter, &all)),
                    sql: format!("DELETE FROM {} WHERE {filter};", self.table),
                }
            }
            Change::Insert { set } => {
                let assignments = self.assignments(set, None)?;
                if assignments.is_empty() {
                    return Err("Hay una fila nueva sin ningún valor.".into());
                }
                let names: Vec<_> = assignments.iter().map(|(_, c, _)| self.name(c)).collect();
                let values: Vec<_> = assignments.iter().map(|(_, _, v)| v.as_str()).collect();
                Planned {
                    check: None,
                    sql: format!(
                        "INSERT INTO {} ({}) VALUES ({});",
                        self.table,
                        names.join(", "),
                        values.join(", ")
                    ),
                }
            }
        })
    }

    fn plan_all(&self, changes: &[Change]) -> Result<Vec<Planned>, String> {
        changes.iter().map(|c| self.plan(c)).collect()
    }
}

/// Los decimales pasan por JavaScript: 1.0 vuelve como 1.
fn same_value(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => {
            x == y
                || match (x.as_i64(), y.as_i64()) {
                    (Some(_), Some(_)) => false,
                    _ => {
                        let (x, y) = (x.as_f64().unwrap_or(0.0), y.as_f64().unwrap_or(0.0));
                        (x - y).abs() <= f64::EPSILON * x.abs().max(y.abs())
                    }
                }
        }
        _ => a == b,
    }
}

const SAVEPOINT: &str = "datasybil_edit";

/// Abre una transacción propia o, si el usuario ya tenía una, un punto de
/// guardado dentro de ella. Devuelve `true` en este segundo caso.
async fn begin(session: &mut Session, driver: &DriverType) -> Result<bool, sqlx::Error> {
    let savepoint = format!("SAVEPOINT {SAVEPOINT}");
    let inside = match driver {
        // Fuera de una transacción PostgreSQL rechaza SAVEPOINT (25P01).
        DriverType::Postgres => match session.run(&savepoint).await {
            Ok(_) => true,
            Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("25P01") => false,
            Err(e) => return Err(e),
        },
        // MySQL lo acepta, pero sin transacción no llega a existir (1305).
        DriverType::MySql => {
            session.run(&savepoint).await?;
            match session.run(&format!("RELEASE SAVEPOINT {SAVEPOINT}")).await {
                Ok(_) => {
                    session.run(&savepoint).await?;
                    true
                }
                Err(sqlx::Error::Database(e)) if e.message().contains(SAVEPOINT) => false,
                Err(e) => return Err(e),
            }
        }
        DriverType::Sqlite => match session.run("BEGIN IMMEDIATE").await {
            Ok(_) => return Ok(false),
            Err(sqlx::Error::Database(e)) if e.message().contains("within a transaction") => {
                session.run(&savepoint).await?;
                true
            }
            Err(e) => return Err(e),
        },
    };
    if !inside {
        session.run("BEGIN").await?;
    }
    Ok(inside)
}

async fn run_planned(
    session: &mut Session,
    planned: &[Planned],
    cancelled: &AtomicBool,
) -> Result<Result<(), String>, sqlx::Error> {
    for (i, step) in planned.iter().enumerate() {
        let failed = |reason: &str| Ok(Err(format!("Cambio {} ({}): {reason}", i + 1, step.sql)));
        if cancelled.load(Ordering::SeqCst) {
            return failed("cancelado.");
        }
        if let Some((sql, expected)) = &step.check {
            let rows = session.run(sql).await?.rows;
            match rows.as_slice() {
                [] => return failed("la fila ya no existe."),
                [row] if row.iter().zip(expected).all(|(a, b)| same_value(a, b)) => {}
                [_] => return failed("otra persona o proceso modificó la fila. Vuelve a ejecutar la consulta."),
                _ => return failed("la clave corresponde a más de una fila."),
            }
        }
        match session.run(&step.sql).await?.affected {
            1 => {}
            n => return failed(&format!("afectaría a {n} filas en lugar de 1.")),
        }
    }
    if cancelled.load(Ordering::SeqCst) {
        return Ok(Err("Cancelado.".into()));
    }
    Ok(Ok(()))
}

async fn apply(
    session: &mut Session,
    driver: &DriverType,
    planned: &[Planned],
    cancelled: &AtomicBool,
) -> Result<Result<ApplyResult, String>, sqlx::Error> {
    let inside = begin(session, driver).await?;
    let mut outcome = run_planned(session, planned, cancelled).await;
    if matches!(outcome, Ok(Ok(()))) {
        // COMMIT también puede fallar (restricciones aplazadas).
        let finish = if inside {
            format!("RELEASE SAVEPOINT {SAVEPOINT}")
        } else {
            "COMMIT".to_string()
        };
        match session.run(&finish).await {
            Ok(_) => {
                return Ok(Ok(ApplyResult {
                    applied: planned.len(),
                    pending_commit: inside,
                }));
            }
            Err(e) => outcome = Err(e),
        }
    }
    // SQLite se interrumpiría también al deshacer.
    let was_cancelled = cancelled.swap(false, Ordering::SeqCst);
    let undo = if inside {
        format!("ROLLBACK TO SAVEPOINT {SAVEPOINT}")
    } else {
        "ROLLBACK".to_string()
    };
    let undone = session.run(&undo).await;
    if inside && undone.is_ok() {
        session.run(&format!("RELEASE SAVEPOINT {SAVEPOINT}")).await?;
    }
    let reason = match outcome {
        Ok(Ok(())) => return Ok(Err("No se aplicó ningún cambio.".into())),
        Ok(Err(reason)) => reason,
        Err(_) if was_cancelled => "Cancelado.".to_string(),
        Err(e @ sqlx::Error::Database(_)) => e.to_string(),
        // Conexión perdida: que lo trate la sesión.
        Err(e) => return Err(e),
    };
    Ok(Err(match undone {
        Ok(_) => format!("No se aplicó ningún cambio. {reason}"),
        // El servidor ya había deshecho la transacción (p. ej. un interbloqueo).
        Err(_) if inside => format!(
            "{reason}\nEl motor deshizo también la transacción que tenías abierta: compruébala antes de seguir."
        ),
        Err(_) => format!("No se aplicó ningún cambio. {reason}"),
    }))
}

impl DatabaseManager {
    /// Comprueba si el resultado se puede editar y qué columnas.
    pub async fn prepare_edit(&self, source: EditSource) -> Result<Vec<EditColumn>, String> {
        let driver = self.driver(&source.id).await?;
        let (id, tab, epoch) = (source.id.clone(), source.session_id.clone(), source.epoch);
        self.with_result_session(&id, &tab, epoch, move |session, _| -> Work<'_, _> {
            Box::pin(async move {
                Ok(resolve(session, &driver, &source).await?.map(|target| {
                    target
                        .columns
                        .iter()
                        .map(|c| match c {
                            Some(c) => EditColumn {
                                editable: !c.generated && c.kind != Kind::Unsupported,
                                nullable: c.nullable,
                                primary_key: c.primary_key,
                            },
                            None => EditColumn {
                                editable: false,
                                nullable: true,
                                primary_key: false,
                            },
                        })
                        .collect()
                }))
            })
        })
        .await
    }

    /// SQL exacto que ejecutaría `apply_edits`.
    pub async fn preview_edits(
        &self,
        source: EditSource,
        changes: Vec<Change>,
    ) -> Result<Vec<String>, String> {
        let driver = self.driver(&source.id).await?;
        let (id, tab, epoch) = (source.id.clone(), source.session_id.clone(), source.epoch);
        self.with_result_session(&id, &tab, epoch, move |session, _| -> Work<'_, _> {
            Box::pin(async move {
                Ok(resolve(session, &driver, &source)
                    .await?
                    .and_then(|target| target.plan_all(&changes))
                    .map(|planned| planned.into_iter().map(|p| p.sql).collect()))
            })
        })
        .await
    }

    /// Aplica todos los cambios o ninguno. `reviewed` es lo que vio el usuario.
    pub async fn apply_edits(
        &self,
        source: EditSource,
        changes: Vec<Change>,
        reviewed: Vec<String>,
    ) -> Result<ApplyResult, String> {
        let driver = self.driver(&source.id).await?;
        let (id, tab, epoch) = (source.id.clone(), source.session_id.clone(), source.epoch);
        self.with_result_session(&id, &tab, epoch, move |session, cancelled| -> Work<'_, _> {
            Box::pin(async move {
                let planned = match resolve(session, &driver, &source)
                    .await?
                    .and_then(|target| target.plan_all(&changes))
                {
                    Ok(planned) => planned,
                    Err(e) => return Ok(Err(e)),
                };
                if planned.is_empty() || !planned.iter().map(|p| &p.sql).eq(reviewed.iter()) {
                    return Ok(Err("Los cambios ya no coinciden con los revisados. Revísalos de nuevo.".into()));
                }
                apply(session, &driver, &planned, cancelled).await
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn columns(sql: &str, driver: DriverType) -> Result<usize, String> {
        parse_source(sql, &driver).map(|(_, p)| p.len())
    }

    #[test]
    fn solo_admite_filas_de_una_tabla() {
        for sql in [
            "SELECT * FROM a",
            "-- nota\nSELECT id, nombre AS n, UPPER(nombre) FROM a x WHERE id > 1 ORDER BY 2 DESC LIMIT 10 OFFSET 5;",
        ] {
            assert!(columns(sql, DriverType::Sqlite).is_ok(), "{sql}");
        }
        for sql in [
            "SELECT * FROM a, b",
            "SELECT * FROM a JOIN b ON a.id = b.id",
            "SELECT DISTINCT id FROM a",
            "SELECT id FROM a GROUP BY id",
            "SELECT id FROM a UNION SELECT id FROM b",
            "WITH a AS (SELECT 1 AS id) SELECT * FROM a",
            "SELECT * FROM (SELECT * FROM a) x",
            "SELECT 1",
            "DELETE FROM a",
            "SELECT * FROM a; SELECT * FROM b",
        ] {
            assert!(columns(sql, DriverType::Sqlite).is_err(), "{sql}");
        }
        assert!(columns("SELECT * FROM f(1)", DriverType::Postgres).is_err());
        assert!(columns("SELECT * FROM `b`.`a` LIMIT 100;", DriverType::MySql).is_ok());
    }

    #[test]
    fn literales() {
        assert_eq!(string_literal("a'\\b", &DriverType::MySql, true), "'a''\\\\b'");
        assert_eq!(string_literal("a'\\b", &DriverType::MySql, false), "'a''\\b'");
        assert_eq!(string_literal("a\\b", &DriverType::Postgres, false), "E'a\\\\b'");
        assert_eq!(string_literal("a'\\b", &DriverType::Sqlite, false), "'a''\\b'");
        for ok in ["1", "-2.50", "1e3", "12345678901234567890"] {
            assert!(is_number(ok), "{ok}");
        }
        for bad in ["", "abc", "1;DROP", "NaN", "inf", "0x1", "+1", "--1", "1 1"] {
            assert!(!is_number(bad), "{bad}");
        }
        assert_eq!(mysql_kind("point"), Kind::Unsupported);
        assert_eq!(mysql_kind("int unsigned"), Kind::Integer);
    }

    async fn run(m: &DatabaseManager, tab: &str, sql: &str) -> crate::models::QueryResult {
        m.execute_query("c", tab, sql)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    async fn open(m: &DatabaseManager, sql: &str) -> (EditSource, Vec<Vec<Value>>) {
        let r = run(m, "t", sql).await;
        let source = EditSource {
            id: "c".into(),
            session_id: "t".into(),
            epoch: r.epoch,
            sql: sql.into(),
            columns: r.columns.iter().map(|c| c.name.clone()).collect(),
        };
        (source, r.rows)
    }

    async fn save(
        m: &DatabaseManager,
        source: &EditSource,
        changes: Vec<Change>,
    ) -> Result<ApplyResult, String> {
        let sql = m.preview_edits(source.clone(), changes.clone()).await?;
        m.apply_edits(source.clone(), changes, sql).await
    }

    fn update(row: &[Value], set: &[(usize, Option<&str>)]) -> Change {
        Change::Update {
            row: row.to_vec(),
            set: set.iter().map(|(i, v)| (*i, v.map(Into::into))).collect(),
        }
    }

    async fn sqlite() -> DatabaseManager {
        let m = DatabaseManager::new();
        let config = serde_json::from_value(json!({
            "id": "c", "name": "c", "driver": "sqlite", "file_path": ":memory:"
        }))
        .unwrap();
        m.connect(config).await.unwrap();
        m
    }

    /// Lo mismo en los tres motores: `t(id, txt, num, extra)` con dos filas.
    async fn common_flow(m: &DatabaseManager, table: &str) {
        let all = format!("SELECT * FROM {table} ORDER BY id");
        let (s, rows) = open(m, &all).await;
        let nasty = "O'Brien \\ \"ñ\"; DROP TABLE x; --\nfin";
        let insert = Change::Insert { set: vec![(0, Some("9".into())), (1, Some(nasty.into()))] };
        let done = save(m, &s, vec![update(&rows[0], &[(1, Some(nasty)), (2, None)]), insert, Change::Delete { row: rows[1].clone() }]).await.unwrap();
        assert_eq!((done.applied, done.pending_commit), (3, false));
        // Otra sesión lo ve: quedó confirmado.
        let r = run(m, "otra", &all).await.rows;
        assert_eq!(r.len(), 2);
        assert_eq!((&r[0][1], &r[0][2], &r[1][1]), (&json!(nasty), &Value::Null, &json!(nasty)));

        // Fila cambiada por otro: no se aplica nada, ni el cambio anterior válido.
        let (s, rows) = open(m, &all).await;
        run(m, "otra", &format!("UPDATE {table} SET txt = 'otro' WHERE id = 9")).await;
        let e = save(m, &s, vec![update(&rows[0], &[(1, Some("x"))]), update(&rows[1], &[(1, Some("x"))])]).await.unwrap_err();
        assert!(e.contains("No se aplicó") && e.contains("modificó"), "{e}");
        assert_eq!(run(m, "otra", &all).await.rows[0][1], json!(nasty));

        // Clave duplicada: el error del motor también deshace todo.
        let (s, rows) = open(m, &all).await;
        let e = save(m, &s, vec![update(&rows[0], &[(1, Some("x"))]), update(&rows[1], &[(0, Some("1"))])]).await.unwrap_err();
        assert!(e.contains("No se aplicó"), "{e}");
        assert_eq!(run(m, "otra", &all).await.rows[0][1], json!(nasty));

        // Dentro de la transacción del usuario no se confirma nada.
        run(m, "t", "BEGIN").await;
        let (s, rows) = open(m, &all).await;
        assert!(save(m, &s, vec![update(&rows[0], &[(1, Some("pendiente"))])]).await.unwrap().pending_commit);
        let (s2, rows2) = open(m, &all).await;
        assert_eq!(rows2[0][1], json!("pendiente"));
        assert!(save(m, &s2, vec![update(&rows2[0], &[(1, Some("y"))]), update(&rows2[1], &[(0, Some("1"))])]).await.is_err());
        assert_eq!(run(m, "t", &all).await.rows[0][1], json!("pendiente"));
        run(m, "t", "ROLLBACK").await;
        assert_eq!(run(m, "t", &all).await.rows[0][1], json!(nasty));
        // La época cambió con el ROLLBACK.
        assert!(m.prepare_edit(s).await.unwrap_err().contains("sesión cambió"));

        // Alias, expresión de solo lectura y clave ausente.
        let (s, rows) = open(m, &format!("SELECT id, txt AS alias, UPPER(txt) FROM {table} ORDER BY id")).await;
        let info = m.prepare_edit(s.clone()).await.unwrap();
        assert_eq!(info.iter().map(|c| c.editable).collect::<Vec<_>>(), [true, true, false]);
        assert!(info[0].primary_key && !info[0].nullable && info[1].nullable);
        assert!(save(m, &s, vec![update(&rows[0], &[(2, Some("z"))])]).await.is_err());
        save(m, &s, vec![update(&rows[0], &[(1, Some("ok"))])]).await.unwrap();
        let (s, _) = open(m, &format!("SELECT txt FROM {table}")).await;
        assert!(m.prepare_edit(s).await.unwrap_err().contains("«id»"));

        // Lo aplicado debe ser lo revisado.
        let (s, rows) = open(m, &all).await;
        let e = m.apply_edits(s, vec![update(&rows[0], &[(1, Some("x"))])], vec!["otra cosa".into()]).await.unwrap_err();
        assert!(e.contains("revisados"));
    }

    #[tokio::test]
    async fn edita_en_sqlite() {
        let m = sqlite().await;
        run(&m, "t", "CREATE TABLE t(id INTEGER PRIMARY KEY, txt TEXT, num REAL, extra BLOB, doble REAL GENERATED ALWAYS AS (num * 2))").await;
        run(&m, "t", "INSERT INTO t(id, txt, num, extra) VALUES (1, 'uno', 1.0, x'00ff'), (2, 'dos', 0.1, 5)").await;
        let (s, rows) = open(&m, "SELECT * FROM t").await;
        let info = m.prepare_edit(s.clone()).await.unwrap();
        assert!(!info[4].editable && info[3].editable);
        let e = save(&m, &s, vec![update(&rows[0], &[(2, Some("abc"))])]).await.unwrap_err();
        assert!(e.contains("no es un número"), "{e}");
        save(&m, &s, vec![update(&rows[0], &[(3, Some("X'01'"))]), update(&rows[1], &[(3, Some("7"))])]).await.unwrap();
        let r = run(&m, "t", "SELECT typeof(extra), hex(extra) FROM t ORDER BY id").await.rows;
        assert_eq!(r, [[json!("blob"), json!("01")], [json!("integer"), json!("37")]]);
        common_flow(&m, "t").await;

        run(&m, "t", "CREATE TABLE sin(a)").await;
        run(&m, "t", "CREATE VIEW v AS SELECT * FROM t").await;
        for table in ["sin", "v"] {
            let (s, _) = open(&m, &format!("SELECT * FROM {table}")).await;
            assert!(m.prepare_edit(s).await.unwrap_err().contains("clave primaria"));
        }
    }

    #[tokio::test]
    async fn cancela_en_sqlite() {
        let m = std::sync::Arc::new(sqlite().await);
        assert!(!m.cancel_query("c", "t").await.unwrap());
        let task = {
            let m = m.clone();
            tokio::spawn(async move {
                m.execute_query("c", "t", "WITH RECURSIVE n(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM n) SELECT COUNT(*) FROM n").await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert!(m.cancel_query("c", "t").await.unwrap());
        let e = tokio::time::timeout(std::time::Duration::from_secs(5), task).await.unwrap().unwrap().unwrap_err();
        assert!(e.contains("cancelada"), "{e}");
        assert_eq!(run(&m, "t", "SELECT 1").await.rows[0][0], json!(1));
    }

    async fn server(variable: &str, driver: &str) -> std::sync::Arc<DatabaseManager> {
        let settings = std::env::var(variable).expect(variable);
        let parts: Vec<&str> = settings.split(',').collect();
        let config = serde_json::from_value(json!({
            "id": "c", "name": "c", "driver": driver, "host": "127.0.0.1",
            "port": parts[0].parse::<u16>().unwrap(), "username": parts[1], "password": parts[2]
        }))
        .unwrap();
        let m = DatabaseManager::new();
        m.connect(config).await.unwrap();
        std::sync::Arc::new(m)
    }

    /// Cancela `slow` y comprueba que la sesión y su estado siguen sirviendo.
    async fn cancel_flow(m: &std::sync::Arc<DatabaseManager>, slow: &'static str) {
        for _ in 0..3 {
            let task = {
                let m = m.clone();
                tokio::spawn(async move { m.execute_query("c", "lenta", slow).await })
            };
            tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            assert!(m.cancel_query("c", "lenta").await.unwrap());
            let e = tokio::time::timeout(std::time::Duration::from_secs(5), task).await.unwrap().unwrap().unwrap_err();
            assert!(e.contains("cancelada"), "{e}");
            assert_eq!(run(m, "lenta", "SELECT 1").await.rows[0][0], json!(1));
        }
        // Aplicar cambios bloqueado por otra transacción también se cancela.
        run(m, "otra", "BEGIN").await;
        run(m, "otra", "UPDATE datasybil_edit.t SET txt = 'bloqueo' WHERE id = 1").await;
        let (s, rows) = open(m, "SELECT * FROM datasybil_edit.t WHERE id = 1").await;
        let task = {
            let (m, s) = (m.clone(), s.clone());
            let change = update(&rows[0], &[(1, Some("x"))]);
            tokio::spawn(async move { save(&m, &s, vec![change]).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(m.cancel_query("c", "t").await.unwrap());
        let e = tokio::time::timeout(std::time::Duration::from_secs(5), task).await.unwrap().unwrap().unwrap_err();
        assert!(e.contains("No se aplicó") && e.contains("Cancelado"), "{e}");
        run(m, "otra", "ROLLBACK").await;
        save(m, &s, vec![update(&rows[0], &[(1, Some("x"))])]).await.unwrap();
    }

    /// Usa la base `datasybil_edit`, que se borra y se crea de nuevo.
    #[tokio::test]
    #[ignore]
    async fn mysql_real_edicion() {
        let m = server("DATASYBIL_TEST_MYSQL", "mysql").await;
        for sql in [
            "DROP DATABASE IF EXISTS datasybil_edit",
            "CREATE DATABASE datasybil_edit",
            "USE datasybil_edit",
            "CREATE TABLE t(id INT PRIMARY KEY, txt VARCHAR(100), num DECIMAL(30,2), extra FLOAT)",
            "INSERT INTO t VALUES (1, 'uno', 1.50, 1.1), (2, 'dos', 2, 2.2)",
            "CREATE TABLE raro(id BINARY(2), k DECIMAL(40,2), f FLOAT, j JSON, b BIT(8), d DATETIME, g POINT, bin VARBINARY(9), doble DECIMAL(41,2) AS (k * 2), e ENUM('a','b'), tb BOOLEAN, PRIMARY KEY (id, k))",
            "INSERT INTO raro(id, k, f, j, b, d, g, bin, e, tb) VALUES (x'00ff', 12345678901234567890123456789012345678.12, 0.1, '{\"a\": 1}', b'101', '2026-12-24 10:00:00', ST_GeomFromText('POINT(1 2)'), x'00', 'a', 1), (x'00ff', 12345678901234567890123456789012345678.13, 0.1, NULL, b'0', NULL, NULL, NULL, 'b', 0)",
            "CREATE TABLE viejo(id INT PRIMARY KEY) ENGINE=MyISAM",
        ] {
            run(&m, "t", sql).await;
        }
        // El explorador muestra las filas estimadas; una vista no tiene.
        run(&m, "t", "CREATE VIEW vista AS SELECT * FROM t").await;
        run(&m, "t", "ANALYZE TABLE t").await;
        let meta = m.get_schema_metadata("c").await.unwrap();
        let schema = meta.schemas.iter().find(|s| s.name == "datasybil_edit").unwrap();
        let estimate = |name: &str| schema.tables.iter().find(|t| t.name == name).unwrap().row_count_estimate;
        assert_eq!((estimate("t"), estimate("vista")), (Some(2), None));

        let (s, rows) = open(&m, "SELECT * FROM raro ORDER BY k").await;
        let info = m.prepare_edit(s.clone()).await.unwrap();
        assert_eq!(info.iter().map(|c| c.editable).collect::<Vec<_>>(), [true, true, true, true, true, true, false, true, false, true, true]);
        save(&m, &s, vec![update(&rows[0], &[(2, Some("2.5")), (3, Some("{\"a\": \"\\\\\"}")), (4, Some("7")), (5, Some("2027-01-01 00:00:00")), (7, Some("0x00aa")), (9, Some("b")), (10, Some("0"))])]).await.unwrap();
        let r = run(&m, "t", "SELECT * FROM raro ORDER BY k").await.rows;
        assert_eq!(r[1], rows[1]);
        assert_eq!((&r[0][2], &r[0][3], &r[0][4], &r[0][7], &r[0][10]), (&json!(2.5), &json!("{\"a\": \"\\\\\"}"), &json!(7), &json!("0x00aa"), &json!(0)));
        // Borrar compara la fila entera, FLOAT y geometría incluidos.
        let (s, rows) = open(&m, "SELECT * FROM raro ORDER BY k").await;
        save(&m, &s, vec![Change::Delete { row: rows[0].clone() }]).await.unwrap();
        assert_eq!(run(&m, "t", "SELECT * FROM raro").await.rows.len(), 1);

        let (s, _) = open(&m, "SELECT * FROM viejo").await;
        assert!(m.prepare_edit(s).await.unwrap_err().contains("transacciones"));

        common_flow(&m, "datasybil_edit.t").await;
        run(&m, "t", "SET SESSION sql_mode = 'NO_BACKSLASH_ESCAPES'").await;
        common_flow_again(&m).await;
        // Con autocommit desactivado siempre hay transacción del usuario.
        run(&m, "t", "SET autocommit = 0").await;
        let (s, rows) = open(&m, "SELECT * FROM t WHERE id = 1").await;
        assert!(save(&m, &s, vec![update(&rows[0], &[(1, Some("sin confirmar"))])]).await.unwrap().pending_commit);
        run(&m, "t", "ROLLBACK").await;
        run(&m, "t", "SET autocommit = 1").await;

        cancel_flow(&m, "SELECT COUNT(*) FROM information_schema.COLLATIONS a, information_schema.COLLATIONS b, information_schema.COLLATIONS c, information_schema.COLLATIONS d").await;
        run(&m, "t", "DROP DATABASE datasybil_edit").await;
    }

    async fn common_flow_again(m: &DatabaseManager) {
        run(m, "t", "DELETE FROM t").await;
        run(m, "t", "INSERT INTO t VALUES (1, 'uno', 1.50, 1.1), (2, 'dos', 2, 2.2)").await;
        common_flow(m, "datasybil_edit.t").await;
    }

    /// Usa el esquema `datasybil_edit`, que se borra y se crea de nuevo.
    #[tokio::test]
    #[ignore]
    async fn postgres_real_edicion() {
        let m = server("DATASYBIL_TEST_PG", "postgres").await;
        for sql in [
            "DROP SCHEMA IF EXISTS datasybil_edit CASCADE",
            "CREATE SCHEMA datasybil_edit",
            "SET search_path = datasybil_edit",
            "CREATE TABLE t(id int PRIMARY KEY, txt text, num numeric, extra float8)",
            "INSERT INTO t VALUES (1, 'uno', 1.50, 1.1), (2, 'dos', 2, 2.2)",
            "CREATE TYPE color AS ENUM ('rojo', 'azul')",
            "CREATE TABLE \"Raro\"(\"Id\" uuid, k timestamptz, c color, a int[], j jsonb, b bytea, ok boolean, doble int GENERATED ALWAYS AS (1) STORED, f float4, PRIMARY KEY (\"Id\", k))",
            "INSERT INTO \"Raro\" VALUES ('00000000-0000-0000-0000-000000000001', '2026-12-24 10:00:00.123456+00', 'rojo', '{1,2}', '{\"a\": 1}', '\\x00ff', true, DEFAULT, 0.1)",
        ] {
            run(&m, "t", sql).await;
        }
        let (s, rows) = open(&m, "SELECT * FROM \"Raro\"").await;
        let info = m.prepare_edit(s.clone()).await.unwrap();
        assert!(!info[7].editable && info[1].primary_key);
        save(&m, &s, vec![update(&rows[0], &[(2, Some("azul")), (3, Some("{3}")), (4, Some("{\"b\": \"\\\\\"}")), (5, Some("\\x01")), (6, Some("false")), (8, Some("2.5"))])]).await.unwrap();
        let (s, rows) = open(&m, "SELECT * FROM \"Raro\"").await;
        assert_eq!(rows[0][2..7], [json!("azul"), json!("{3}"), json!("{\"b\": \"\\\\\"}"), json!("\\x01"), json!(false)]);
        assert!(save(&m, &s, vec![update(&rows[0], &[(2, Some("verde"))])]).await.is_err());
        save(&m, &s, vec![Change::Delete { row: rows[0].clone() }]).await.unwrap();

        common_flow(&m, "datasybil_edit.t").await;
        cancel_flow(&m, "SELECT pg_sleep(30)").await;
        run(&m, "t", "DROP SCHEMA datasybil_edit CASCADE").await;
    }
}
