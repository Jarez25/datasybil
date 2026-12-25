//! Respaldos: exportar una base a `.sql` e importar un `.sql`.

mod postgres;

use crate::db::{DatabaseManager, Session, Work};
use crate::models::DriverType;
use crate::sql_split::{Splitter, Step};
use futures_util::TryStreamExt;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use sqlx::mysql::{MySqlConnection, MySqlRow};
use sqlx::sqlite::{SqliteConnection, SqliteRow};
use sqlx::{Executor, Row, TypeInfo, ValueRef};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter};

#[derive(Debug, Clone, Deserialize)]
pub struct ExportOptions {
    pub data: bool,
    /// Escribe `DROP ... IF EXISTS` antes de crear cada objeto.
    pub replace: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Progress {
    pub done: u64,
    pub total: u64,
    pub detail: String,
}

#[derive(Debug, Default, Serialize)]
pub struct ExportSummary {
    pub tables: u64,
    pub rows: u64,
    pub views: u64,
    pub routines: u64,
    pub triggers: u64,
    /// Lo que no se incluyó o conviene saber.
    pub notes: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct SqlFileInfo {
    pub path: String,
    pub size: u64,
    pub statements: u64,
    /// Bases que el propio archivo elige, crea o borra.
    pub databases: Vec<String>,
    pub drops: u64,
}

#[derive(Debug, Serialize)]
pub struct ImportSummary {
    pub statements: u64,
    pub notes: Vec<String>,
}

pub type OnProgress = Arc<dyn Fn(Progress) + Send + Sync>;

/// Error nuestro (`Ours`) o del motor; así `?` sirve para todo.
enum Failure {
    Ours(String),
    Engine(sqlx::Error),
}

impl From<sqlx::Error> for Failure {
    fn from(e: sqlx::Error) -> Self {
        Failure::Engine(e)
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Ours(format!("Error con el archivo: {e}"))
    }
}

impl From<String> for Failure {
    fn from(e: String) -> Self {
        Failure::Ours(e)
    }
}

fn to_work<T>(result: Result<T, Failure>) -> Result<Result<T, String>, sqlx::Error> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(Failure::Ours(e)) => Ok(Err(e)),
        Err(Failure::Engine(e)) => Err(e),
    }
}

const CANCELLED: &str = "Cancelado.";
/// Tamaño a partir del cual se cierra un INSERT y se empieza otro.
const INSERT_SIZE: usize = 512 * 1024;
const READ_SIZE: usize = 256 * 1024;

struct Output {
    file: BufWriter<File>,
    on_progress: OnProgress,
    last: Instant,
    progress: Progress,
    summary: ExportSummary,
}

impl Output {
    async fn write(&mut self, text: &str) -> Result<(), Failure> {
        Ok(self.file.write_all(text.as_bytes()).await?)
    }

    fn report(&mut self, now: bool) {
        if now || self.last.elapsed() > Duration::from_millis(200) {
            self.last = Instant::now();
            (self.on_progress)(self.progress.clone());
        }
    }

    fn start_table(&mut self, name: &str) {
        self.progress.detail = name.to_string();
        self.report(true);
    }

    fn end_table(&mut self) {
        self.progress.done += 1;
        self.summary.tables += 1;
        self.report(true);
    }

    /// Añade una fila `(...)` y vuelca el INSERT cuando ya es grande.
    async fn row(&mut self, insert: &str, pending: &mut String, row: &str) -> Result<(), Failure> {
        pending.push_str(if pending.is_empty() { insert } else { ",\n" });
        pending.push_str(row);
        self.summary.rows += 1;
        if pending.len() > INSERT_SIZE {
            self.flush_rows(pending).await?;
        }
        self.report(false);
        Ok(())
    }

    async fn flush_rows(&mut self, pending: &mut String) -> Result<(), Failure> {
        if !pending.is_empty() {
            pending.push_str(";\n");
            self.write(pending).await?;
            pending.clear();
        }
        Ok(())
    }
}

fn check(cancelled: &AtomicBool) -> Result<(), Failure> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(CANCELLED.to_string().into());
    }
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(out, "{b:02X}");
    }
    out
}

fn backtick(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn double_quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn mysql_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\0' => out.push_str("\\0"),
            '\u{1a}' => out.push_str("\\Z"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn with_semicolon(sql: &str) -> String {
    let sql = sql.trim_end();
    // Si acaba en comentario, el `;` quedaría dentro de él.
    let comment = sql.lines().last().is_some_and(|l| l.contains("--"));
    format!("{sql}{};\n", if comment { "\n" } else { "" })
}

// ---------------------------------------------------------------- MySQL

fn mysql_bytes(row: &MySqlRow, index: usize) -> Result<Option<&[u8]>, sqlx::Error> {
    row.try_get_unchecked::<Option<&[u8]>, _>(index)
}

type TextRow = Vec<Option<String>>;

fn mysql_rows<'a>(
    conn: &'a mut MySqlConnection,
    sql: &'a str,
) -> BoxFuture<'a, Result<Vec<TextRow>, sqlx::Error>> {
    Box::pin(async move {
        let rows = conn.fetch_all(sqlx::raw_sql(sql)).await?;
        rows.iter()
            .map(|row| {
                (0..row.len())
                    .map(|i| {
                        Ok(mysql_bytes(row, i)?.map(|b| String::from_utf8_lossy(b).into_owned()))
                    })
                    .collect()
            })
            .collect()
    })
}

fn cell(row: &TextRow, index: usize) -> String {
    row.get(index).cloned().flatten().unwrap_or_default()
}

/// Quita `DEFINER=...`: ese usuario puede no existir donde se restaure, y
/// asignarlo exige permisos de administrador. Queda como dueño quien importa.
pub(crate) fn without_definer(sql: &str) -> String {
    let Some(at) = sql.find("DEFINER=").filter(|at| *at < 80) else {
        return sql.to_string();
    };
    let rest = &sql.as_bytes()[at + 8..];
    let part = |from: usize| -> usize {
        match rest.get(from) {
            Some(&q @ (b'`' | b'\'' | b'"')) => {
                let mut i = from + 1;
                while i < rest.len() {
                    if rest[i] == q {
                        if rest.get(i + 1) != Some(&q) {
                            return i + 1;
                        }
                        i += 1;
                    }
                    i += 1;
                }
                rest.len()
            }
            _ => {
                from + rest[from..]
                    .iter()
                    .take_while(|b| !b.is_ascii_whitespace() && **b != b'@')
                    .count()
            }
        }
    };
    let mut end = part(0);
    if rest.get(end) == Some(&b'@') {
        end = part(end + 1);
    }
    format!("{}{}", &sql[..at], sql[at + 8 + end..].trim_start())
}

/// Rutinas y triggers llevan `;` dentro: se elige un delimitador que no usen.
pub(crate) fn delimited(sql: &str) -> String {
    let mark = [";;", "$$", "//", "~~", "||", "@@@@"]
        .into_iter()
        .find(|m| !sql.contains(m))
        .unwrap_or("#fin_datasybil#");
    format!("DELIMITER {mark}\n{}\n{mark}\nDELIMITER ;\n", sql.trim_end())
}

#[derive(Clone, Copy, PartialEq)]
enum MySqlKind {
    Number,
    Float,
    Binary,
    Text,
}

fn mysql_kind(data_type: &str) -> MySqlKind {
    let t = data_type.to_ascii_lowercase();
    match t.as_str() {
        "tinyint" | "smallint" | "mediumint" | "int" | "bigint" | "decimal" | "double" | "year" => {
            MySqlKind::Number
        }
        "float" => MySqlKind::Float,
        "bit" | "binary" | "varbinary" | "vector" | "geometry" | "point" | "linestring"
        | "polygon" | "multipoint" | "multilinestring" | "multipolygon" | "geometrycollection"
        | "geomcollection" => MySqlKind::Binary,
        _ if t.ends_with("blob") => MySqlKind::Binary,
        _ => MySqlKind::Text,
    }
}

fn mysql_literal(bytes: Option<&[u8]>, kind: MySqlKind) -> String {
    let Some(bytes) = bytes else {
        return "NULL".into();
    };
    match (kind, std::str::from_utf8(bytes)) {
        (MySqlKind::Number | MySqlKind::Float, Ok(text)) => text.to_string(),
        (MySqlKind::Text, Ok(text)) => mysql_string(text),
        _ if bytes.is_empty() => "''".into(),
        _ => format!("0x{}", hex(bytes)),
    }
}

async fn mysql_data(
    conn: &mut MySqlConnection,
    out: &mut Output,
    cancelled: &AtomicBool,
    schema: &str,
    table: &str,
) -> Result<(), Failure> {
    let columns = mysql_rows(
        conn,
        &format!(
            "SELECT COLUMN_NAME, DATA_TYPE FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {} AND TABLE_NAME = {} AND EXTRA NOT LIKE '%VIRTUAL GENERATED%' AND EXTRA NOT LIKE '%STORED GENERATED%' AND EXTRA NOT LIKE '%PERSISTENT%' ORDER BY ORDINAL_POSITION",
            mysql_string(schema),
            mysql_string(table)
        ),
    )
    .await?;
    let kinds: Vec<MySqlKind> = columns.iter().map(|c| mysql_kind(&cell(c, 1))).collect();
    let names: Vec<String> = columns.iter().map(|c| backtick(&cell(c, 0))).collect();
    let picks: Vec<String> = names
        .iter()
        .zip(&kinds)
        // FLOAT se imprime con 6 cifras; sumado a un DOUBLE salen todas.
        .map(|(n, k)| if *k == MySqlKind::Float { format!("({n} + 0e0)") } else { n.clone() })
        .collect();
    let select = format!(
        "SELECT {} FROM {}.{}",
        if picks.is_empty() { "1".into() } else { picks.join(", ") },
        backtick(schema),
        backtick(table)
    );
    let insert = format!("INSERT INTO {} ({}) VALUES\n", backtick(table), names.join(", "));
    let mut pending = String::new();
    let mut stream = sqlx::raw_sql(&select).fetch(&mut *conn);
    while let Some(row) = stream.try_next().await? {
        check(cancelled)?;
        let mut values = Vec::with_capacity(kinds.len());
        for (i, kind) in kinds.iter().enumerate() {
            values.push(mysql_literal(mysql_bytes(&row, i)?, *kind));
        }
        out.row(&insert, &mut pending, &format!("({})", values.join(","))).await?;
    }
    out.flush_rows(&mut pending).await
}

async fn mysql_export(
    conn: &mut MySqlConnection,
    out: &mut Output,
    cancelled: &AtomicBool,
    schema: &str,
    options: &ExportOptions,
) -> Result<(), Failure> {
    let db = backtick(schema);
    let quoted = mysql_string(schema);
    // Una sola foto de los datos aunque otros sigan escribiendo.
    for sql in [
        "SET SESSION sql_mode = ''",
        "SET SESSION time_zone = '+00:00'",
        "SET SESSION net_write_timeout = 600",
        "SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ",
        "START TRANSACTION WITH CONSISTENT SNAPSHOT",
        // Con la base elegida, las vistas no llevan su nombre delante.
        &format!("USE {db}"),
    ] {
        mysql_rows(conn, sql).await?;
    }
    let version = cell(&mysql_rows(conn, "SELECT VERSION()").await?[0], 0);
    let objects = mysql_rows(
        conn,
        &format!("SELECT TABLE_NAME, TABLE_TYPE, ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA = {quoted} ORDER BY TABLE_NAME"),
    )
    .await?;
    let routines = mysql_rows(
        conn,
        &format!("SELECT ROUTINE_TYPE, ROUTINE_NAME FROM information_schema.ROUTINES WHERE ROUTINE_SCHEMA = {quoted} AND ROUTINE_TYPE IN ('PROCEDURE', 'FUNCTION') ORDER BY ROUTINE_TYPE, ROUTINE_NAME"),
    )
    .await?;
    let triggers = mysql_rows(
        conn,
        &format!("SELECT TRIGGER_NAME FROM information_schema.TRIGGERS WHERE TRIGGER_SCHEMA = {quoted} ORDER BY EVENT_OBJECT_TABLE, ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER"),
    )
    .await?;
    let events = mysql_rows(
        conn,
        &format!("SELECT EVENT_NAME FROM information_schema.EVENTS WHERE EVENT_SCHEMA = {quoted}"),
    )
    .await?;

    let of_type = |t: &str| -> Vec<String> {
        objects.iter().filter(|o| cell(o, 1) == t).map(|o| cell(o, 0)).collect()
    };
    let tables = of_type("BASE TABLE");
    let mut views = of_type("VIEW");
    let others: Vec<String> = objects
        .iter()
        .filter(|o| !matches!(cell(o, 1).as_str(), "BASE TABLE" | "VIEW"))
        .map(|o| cell(o, 0))
        .collect();
    if !others.is_empty() {
        out.summary.notes.push(format!("No se incluyeron objetos de otro tipo: {}.", others.join(", ")));
    }
    if !events.is_empty() {
        out.summary.notes.push(format!(
            "No se incluyeron los eventos programados: {}.",
            events.iter().map(|e| cell(e, 0)).collect::<Vec<_>>().join(", ")
        ));
    }
    let unsafe_tables: Vec<String> = objects
        .iter()
        .filter(|o| cell(o, 1) == "BASE TABLE" && !cell(o, 2).eq_ignore_ascii_case("InnoDB"))
        .map(|o| cell(o, 0))
        .collect();
    if options.data && !unsafe_tables.is_empty() {
        out.summary.notes.push(format!(
            "Estas tablas no usan InnoDB; si alguien escribía en ellas durante el respaldo, sus datos pueden no cuadrar con el resto: {}.",
            unsafe_tables.join(", ")
        ));
    }

    out.progress.total = tables.len() as u64;
    out.write(&format!(
        "-- Respaldo de DataSybil\n-- Base: {}\n-- Servidor: MySQL {}\n-- Sin DEFINER: vistas, rutinas y triggers quedan a nombre de quien importe.\n\n\
         SET NAMES utf8mb4;\nSET @OLD_TIME_ZONE = @@TIME_ZONE, TIME_ZONE = '+00:00';\n\
         SET @OLD_UNIQUE_CHECKS = @@UNIQUE_CHECKS, UNIQUE_CHECKS = 0;\n\
         SET @OLD_FOREIGN_KEY_CHECKS = @@FOREIGN_KEY_CHECKS, FOREIGN_KEY_CHECKS = 0;\n\
         SET @OLD_SQL_MODE = @@SQL_MODE, SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';\n\
         SET @OLD_COLLATION = @@COLLATION_CONNECTION;\n",
        schema.replace(['\n', '\r'], " "),
        version
    ))
    .await?;

    // Primero las rutinas: las vistas pueden usar funciones.
    for routine in &routines {
        check(cancelled)?;
        let (kind, name) = (cell(routine, 0), cell(routine, 1));
        let rows = mysql_rows(conn, &format!("SHOW CREATE {kind} {db}.{}", backtick(&name))).await?;
        let Some(row) = rows.first().filter(|r| r.get(2).is_some_and(Option::is_some)) else {
            return Err(format!("Tu usuario no tiene permiso para leer el código de {name}: el respaldo quedaría incompleto.").into());
        };
        out.write(&format!("\n-- {kind} {}\n", name.replace(['\n', '\r'], " "))).await?;
        if options.replace {
            out.write(&format!("DROP {kind} IF EXISTS {};\n", backtick(&name))).await?;
        }
        out.write(&code_block(&cell(row, 1), &cell(row, 4), &cell(row, 2))).await?;
        out.summary.routines += 1;
    }

    for table in &tables {
        check(cancelled)?;
        out.start_table(table);
        let name = backtick(table);
        let create = mysql_rows(conn, &format!("SHOW CREATE TABLE {db}.{name}")).await?;
        out.write(&format!("\n-- Tabla {}\n", table.replace(['\n', '\r'], " "))).await?;
        if options.replace {
            out.write(&format!("DROP TABLE IF EXISTS {name};\n")).await?;
        }
        out.write(&with_semicolon(&cell(&create[0], 1))).await?;
        if options.data {
            mysql_data(conn, out, cancelled, schema, table).await?;
        }
        out.end_table();
    }

    // Una vista rota no se puede volver a crear: se avisa y se deja fuera.
    let mut broken = Vec::new();
    for view in std::mem::take(&mut views) {
        match mysql_rows(conn, &format!("SELECT 1 FROM {db}.{} LIMIT 0", backtick(&view))).await {
            Ok(_) => views.push(view),
            Err(sqlx::Error::Database(_)) => broken.push(view),
            Err(e) => return Err(e.into()),
        }
    }
    if !broken.is_empty() {
        out.summary.notes.push(format!("No se incluyeron vistas que ya no funcionan: {}.", broken.join(", ")));
    }
    // Vistas provisionales, para que unas puedan depender de otras.
    if !views.is_empty() {
        out.write("\n-- Vistas (primero provisionales: unas pueden usar otras)\n").await?;
    }
    for view in &views {
        check(cancelled)?;
        let columns = mysql_rows(
            conn,
            &format!("SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {quoted} AND TABLE_NAME = {} ORDER BY ORDINAL_POSITION", mysql_string(view)),
        )
        .await?;
        let columns: Vec<String> =
            columns.iter().map(|c| format!("1 AS {}", backtick(&cell(c, 0)))).collect();
        if options.replace {
            out.write(&format!("DROP VIEW IF EXISTS {};\n", backtick(view))).await?;
        }
        out.write(&format!("CREATE VIEW {} AS SELECT {};\n", backtick(view), columns.join(", "))).await?;
    }
    for view in &views {
        check(cancelled)?;
        let rows = mysql_rows(conn, &format!("SHOW CREATE VIEW {db}.{}", backtick(view))).await?;
        let row = &rows[0];
        out.write(&format!(
            "DROP VIEW {};\nSET COLLATION_CONNECTION = {};\n{}",
            backtick(view),
            mysql_string(&cell(row, 3)),
            with_semicolon(&without_definer(&cell(row, 1)))
        ))
        .await?;
        out.summary.views += 1;
    }

    // Los triggers al final, para que no se disparen al cargar los datos.
    for trigger in &triggers {
        check(cancelled)?;
        let name = cell(trigger, 0);
        let rows = mysql_rows(conn, &format!("SHOW CREATE TRIGGER {db}.{}", backtick(&name))).await?;
        let row = &rows[0];
        out.write(&format!("\n-- Trigger {}\n", name.replace(['\n', '\r'], " "))).await?;
        if options.replace {
            out.write(&format!("DROP TRIGGER IF EXISTS {};\n", backtick(&name))).await?;
        }
        out.write(&code_block(&cell(row, 1), &cell(row, 4), &cell(row, 2))).await?;
        out.summary.triggers += 1;
    }

    out.write(
        "\nSET SQL_MODE = @OLD_SQL_MODE;\nSET COLLATION_CONNECTION = @OLD_COLLATION;\n\
         SET FOREIGN_KEY_CHECKS = @OLD_FOREIGN_KEY_CHECKS;\nSET UNIQUE_CHECKS = @OLD_UNIQUE_CHECKS;\n\
         SET TIME_ZONE = @OLD_TIME_ZONE;\n\n-- Respaldo completo\n",
    )
    .await
}

/// Rutina o trigger, con el `sql_mode` y el cotejamiento con que se creó.
fn code_block(sql_mode: &str, collation: &str, sql: &str) -> String {
    format!(
        "SET SQL_MODE = {};\nSET COLLATION_CONNECTION = {};\n{}SET SQL_MODE = 'NO_AUTO_VALUE_ON_ZERO';\n",
        mysql_string(sql_mode),
        mysql_string(collation),
        delimited(&without_definer(sql))
    )
}

// --------------------------------------------------------------- SQLite

fn sqlite_literal(row: &SqliteRow, index: usize) -> Result<String, sqlx::Error> {
    let raw = row.try_get_raw(index)?;
    if raw.is_null() {
        return Ok("NULL".into());
    }
    let kind = raw.type_info().name().to_string();
    Ok(match kind.as_str() {
        "INTEGER" => row.try_get_unchecked::<i64, _>(index)?.to_string(),
        "REAL" => {
            let v = row.try_get_unchecked::<f64, _>(index)?;
            if v.is_infinite() {
                if v > 0.0 { "9e999".into() } else { "-9e999".into() }
            } else {
                format!("{v:?}")
            }
        }
        "BLOB" => format!("X'{}'", hex(row.try_get_unchecked::<&[u8], _>(index)?)),
        _ => {
            let bytes = row.try_get_unchecked::<&[u8], _>(index)?;
            match std::str::from_utf8(bytes) {
                Ok(text) if !text.contains('\0') => format!("'{}'", text.replace('\'', "''")),
                _ => format!("CAST(X'{}' AS TEXT)", hex(bytes)),
            }
        }
    })
}

fn sqlite_rows<'a>(
    conn: &'a mut SqliteConnection,
    sql: &'a str,
) -> BoxFuture<'a, Result<Vec<SqliteRow>, sqlx::Error>> {
    Box::pin(async move { conn.fetch_all(sqlx::raw_sql(sql)).await })
}

async fn sqlite_export(
    conn: &mut SqliteConnection,
    out: &mut Output,
    cancelled: &AtomicBool,
    options: &ExportOptions,
) -> Result<(), Failure> {
    sqlite_rows(conn, "BEGIN").await?;
    let mut objects: Vec<(String, String, String)> = Vec::new();
    for row in sqlite_rows(
        conn,
        "SELECT type, name, sql FROM main.sqlite_master WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY rowid",
    )
    .await?
    {
        objects.push((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?));
    }
    let of_type = |t: &str| -> Vec<(String, String)> {
        objects.iter().filter(|o| o.0 == t).map(|o| (o.1.clone(), o.2.clone())).collect()
    };
    let tables = of_type("table");
    if let Some((name, _)) = tables
        .iter()
        .find(|(_, sql)| sql.trim_start().to_uppercase().starts_with("CREATE VIRTUAL"))
    {
        return Err(format!("La base usa tablas virtuales ({name}), que no se pueden guardar en un .sql. Copia el archivo de la base.").into());
    }

    out.progress.total = tables.len() as u64;
    out.write("-- Respaldo de DataSybil (SQLite)\n\nPRAGMA foreign_keys = OFF;\nBEGIN TRANSACTION;\n").await?;
    for (table, sql) in &tables {
        check(cancelled)?;
        out.start_table(table);
        let name = double_quoted(table);
        out.write(&format!("\n-- Tabla {}\n", table.replace(['\n', '\r'], " "))).await?;
        if options.replace {
            out.write(&format!("DROP TABLE IF EXISTS {name};\n")).await?;
        }
        out.write(&with_semicolon(sql)).await?;
        if options.data {
            let mut columns = Vec::new();
            for row in sqlite_rows(conn, &format!("PRAGMA main.table_xinfo({name})")).await? {
                if row.try_get::<i64, _>("hidden")? == 0 {
                    columns.push(double_quoted(&row.try_get::<String, _>("name")?));
                }
            }
            let list = columns.join(", ");
            let insert = format!("INSERT INTO {name} ({list}) VALUES\n");
            let select = format!("SELECT {list} FROM main.{name}");
            let mut pending = String::new();
            let mut stream = sqlx::raw_sql(&select).fetch(&mut *conn);
            while let Some(row) = stream.try_next().await? {
                check(cancelled)?;
                let values = (0..columns.len())
                    .map(|i| sqlite_literal(&row, i))
                    .collect::<Result<Vec<_>, _>>()?;
                out.row(&insert, &mut pending, &format!("({})", values.join(","))).await?;
            }
            drop(stream);
            out.flush_rows(&mut pending).await?;
        }
        out.end_table();
    }
    // Contadores de AUTOINCREMENT.
    if options.data
        && !sqlite_rows(conn, "SELECT 1 FROM main.sqlite_master WHERE name = 'sqlite_sequence'").await?.is_empty()
    {
        for row in sqlite_rows(conn, "SELECT name, seq FROM main.sqlite_sequence").await? {
            let name = sqlite_literal(&row, 0)?;
            let seq = sqlite_literal(&row, 1)?;
            out.write(&format!(
                "DELETE FROM sqlite_sequence WHERE name = {name};\nINSERT INTO sqlite_sequence (name, seq) VALUES ({name}, {seq});\n"
            ))
            .await?;
        }
    }
    for kind in ["index", "view", "trigger"] {
        for (name, sql) in of_type(kind) {
            if options.replace && kind != "index" {
                out.write(&format!("DROP {} IF EXISTS {};\n", kind.to_uppercase(), double_quoted(&name))).await?;
            }
            out.write(&with_semicolon(&sql)).await?;
            match kind {
                "view" => out.summary.views += 1,
                "trigger" => out.summary.triggers += 1,
                _ => {}
            }
        }
    }
    sqlite_rows(conn, "COMMIT").await?;
    out.write("\nCOMMIT;\n\n-- Respaldo completo\n").await
}

// ---------------------------------------------------------- Importación

/// Quita `/*!40101 ` y separa en palabras, para reconocer la orden.
fn plain_words(sql: &str) -> Vec<String> {
    let mut text = String::new();
    let mut rest = sql.get(..sql.len().min(400)).unwrap_or_else(|| {
        let end = (0..=400).rev().find(|i| sql.is_char_boundary(*i)).unwrap_or(0);
        &sql[..end]
    });
    while let Some(at) = rest.find("/*") {
        text.push_str(&rest[..at]);
        text.push(' ');
        let end = rest[at..].find("*/").map_or(rest.len(), |e| at + e);
        if let Some(code) = rest[at..end].strip_prefix("/*!") {
            text.push_str(code.trim_start_matches(|c: char| c.is_ascii_digit()));
            text.push(' ');
        }
        rest = rest.get(end + 2..).unwrap_or("");
    }
    text.push_str(rest);
    text.split_whitespace().map(str::to_string).collect()
}

/// Base que la sentencia elige, crea o borra por su cuenta.
fn other_database(words: &[String], driver: &DriverType) -> Option<String> {
    // En PostgreSQL no se puede cambiar de base sin reconectar.
    if !matches!(driver, DriverType::MySql) {
        return None;
    }
    let is = |i: usize, options: &[&str]| {
        words.get(i).is_some_and(|w| options.iter().any(|o| w.eq_ignore_ascii_case(o)))
    };
    let from = if is(0, &["USE"]) {
        1
    } else if is(0, &["CREATE", "DROP", "ALTER"]) && is(1, &["DATABASE", "SCHEMA"]) {
        2
    } else {
        return None;
    };
    words[from..]
        .iter()
        .find(|w| !["IF", "NOT", "EXISTS"].iter().any(|k| w.eq_ignore_ascii_case(k)))
        .map(|w| w.trim_matches(|c| matches!(c, '`' | '"' | ';')).replace("``", "`"))
}

struct Reader {
    file: File,
    splitter: Splitter,
    buffer: Vec<u8>,
    read: u64,
    eof: bool,
}

impl Reader {
    async fn open(path: &Path, driver: DriverType) -> Result<(Self, u64), String> {
        let fail = |e: std::io::Error| format!("No se pudo leer el archivo: {e}");
        let mut file = File::open(path).await.map_err(fail)?;
        let size = file.metadata().await.map_err(fail)?.len();
        let mut splitter = Splitter::new(driver);
        let mut head = Vec::new();
        (&mut file).take(3).read_to_end(&mut head).await.map_err(fail)?;
        if head.starts_with(&[0xff, 0xfe]) || head.starts_with(&[0xfe, 0xff]) {
            return Err("El archivo está en UTF-16 (pasa al redirigir mysqldump con «>» en PowerShell). Vuelve a generarlo con la opción --result-file.".into());
        }
        if !head.starts_with(&[0xef, 0xbb, 0xbf]) {
            splitter.push(&head);
        }
        Ok((
            Self { file, splitter, buffer: vec![0; READ_SIZE], read: head.len() as u64, eof: false },
            size,
        ))
    }

    async fn next(&mut self) -> Result<Step, String> {
        loop {
            match self.splitter.next(self.eof)? {
                Step::NeedMore => {
                    let n = self
                        .file
                        .read(&mut self.buffer)
                        .await
                        .map_err(|e| format!("No se pudo leer el archivo: {e}"))?;
                    self.read += n as u64;
                    self.eof = n == 0;
                    self.splitter.push(&self.buffer[..n]);
                }
                step => return Ok(step),
            }
        }
    }
}

struct ImportJob {
    reader: Reader,
    size: u64,
    driver: DriverType,
    schema: String,
    allow_other_databases: bool,
    /// Sentencias terminadas y línea de la que está en curso.
    done: Arc<AtomicU64>,
    line: Arc<AtomicU64>,
    on_progress: OnProgress,
}

impl ImportJob {
    async fn run(
        &mut self,
        session: &mut Session,
        cancelled: &AtomicBool,
    ) -> Result<Vec<String>, Failure> {
        // SQLite y PostgreSQL pueden deshacerlo todo; MySQL confirma cada
        // CREATE por su cuenta, así que ahí se ejecuta tal cual.
        let atomic = !matches!(self.driver, DriverType::MySql);
        match self.driver {
            DriverType::MySql => {
                session.run(&format!("USE {}", backtick(&self.schema))).await?;
            }
            DriverType::Postgres => {
                session.run("BEGIN").await?;
                session.run(&format!("SET LOCAL search_path TO {}", double_quoted(&self.schema))).await?;
            }
            DriverType::Sqlite => {
                session.run("PRAGMA foreign_keys = OFF").await?;
                session.run("BEGIN IMMEDIATE").await?;
            }
        }
        let mut last = Instant::now();
        loop {
            check(cancelled)?;
            let (sql, line) = match self.reader.next().await? {
                Step::Statement { sql, line } => (sql, line),
                _ => break,
            };
            self.line.store(line, Ordering::Relaxed);
            let words = plain_words(&sql);
            if let Some(name) = other_database(&words, &self.driver)
                && !self.allow_other_databases
                && !name.eq_ignore_ascii_case(&self.schema)
            {
                return Err(format!("El archivo cambia por su cuenta a la base «{name}».").into());
            }
            let first = words.first().map(|w| w.trim_end_matches(';').to_uppercase()).unwrap_or_default();
            if atomic && first == "ROLLBACK" {
                return Err("El archivo termina en ROLLBACK: el respaldo se generó con errores.".to_string().into());
            }
            if first == "COPY"
                && let Session::Postgres(conn) = session
                && sql.to_uppercase().contains("FROM STDIN")
            {
                let mut copy = conn.copy_in_raw(&sql).await?;
                loop {
                    match self.reader.next().await {
                        Ok(Step::CopyData(data)) if !cancelled.load(Ordering::Relaxed) => {
                            copy.send(data).await?;
                        }
                        Ok(Step::CopyEnd) => break,
                        other => {
                            copy.abort("cancelado").await?;
                            return Err(other.err().unwrap_or_else(|| CANCELLED.to_string()).into());
                        }
                    }
                }
                copy.finish().await?;
            } else if !(atomic && matches!(first.as_str(), "BEGIN" | "START" | "COMMIT" | "END")) {
                session.run(&sql).await?;
            }
            self.done.fetch_add(1, Ordering::Relaxed);
            if last.elapsed() > Duration::from_millis(200) {
                last = Instant::now();
                (self.on_progress)(Progress {
                    done: self.reader.read,
                    total: self.size,
                    detail: format!("{} sentencias", self.done.load(Ordering::Relaxed)),
                });
            }
        }
        let mut notes = Vec::new();
        if matches!(self.driver, DriverType::Sqlite) {
            let broken = session.run("PRAGMA foreign_key_check").await?.rows.len();
            if broken > 0 {
                notes.push(format!("{broken} filas apuntan a registros que no existen (claves foráneas)."));
            }
        }
        if atomic {
            session.run("COMMIT").await?;
        }
        Ok(notes)
    }
}

// Futuros en caja con `Send` explícito (ver `Session::run`).
fn export_work<'a>(
    session: &'a mut Session,
    cancelled: &'a AtomicBool,
    mut out: Output,
    schema: String,
    options: ExportOptions,
) -> Work<'a, ExportSummary> {
    Box::pin(async move {
        let result = async {
            match session {
                Session::MySql(conn) => mysql_export(conn, &mut out, cancelled, &schema, &options).await?,
                Session::Sqlite(conn) => sqlite_export(conn, &mut out, cancelled, &options).await?,
                Session::Postgres(conn) => postgres::export(conn, &mut out, cancelled, &schema, &options).await?,
            }
            out.file.flush().await?;
            out.file.get_ref().sync_all().await?;
            Ok(std::mem::take(&mut out.summary))
        }
        .await;
        to_work(result)
    })
}

fn import_work<'a>(
    session: &'a mut Session,
    cancelled: &'a AtomicBool,
    mut job: ImportJob,
) -> Work<'a, Vec<String>> {
    Box::pin(async move {
        let result = job.run(session, cancelled).await;
        if result.is_err() && !matches!(session, Session::MySql(_)) {
            let _ = session.run("ROLLBACK").await;
        }
        to_work(result)
    })
}

fn partial_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".parcial");
    PathBuf::from(name)
}

impl DatabaseManager {
    /// Escribe en `<archivo>.parcial` y solo al terminar bien lo renombra: un
    /// respaldo a medias nunca parece bueno ni pisa al anterior.
    pub async fn export_backup(
        &self,
        id: &str,
        session_id: &str,
        schema: &str,
        path: &Path,
        options: ExportOptions,
        on_progress: OnProgress,
    ) -> Result<ExportSummary, String> {
        let partial = partial_path(path);
        let file = File::create(&partial)
            .await
            .map_err(|e| format!("No se pudo crear el archivo: {e}"))?;
        let out = Output {
            file: BufWriter::with_capacity(READ_SIZE, file),
            on_progress,
            last: Instant::now(),
            progress: Progress::default(),
            summary: ExportSummary::default(),
        };
        let schema = schema.to_string();
        let result = self
            .with_own_session(id, session_id, move |session, cancelled| {
                export_work(session, cancelled, out, schema, options)
            })
            .await;
        match result {
            Ok(summary) => match tokio::fs::rename(&partial, path).await {
                Ok(()) => Ok(summary),
                Err(e) => Err(format!(
                    "El respaldo está completo, pero no se pudo poner su nombre final ({e}). Quedó en {}.",
                    partial.display()
                )),
            },
            Err(e) => {
                let _ = tokio::fs::remove_file(&partial).await;
                Err(format!("No se creó el respaldo. {e}"))
            }
        }
    }

    pub async fn import_sql(
        &self,
        id: &str,
        session_id: &str,
        schema: &str,
        path: &Path,
        allow_other_databases: bool,
        on_progress: OnProgress,
    ) -> Result<ImportSummary, String> {
        let driver = self.driver(id).await?;
        let (reader, size) = Reader::open(path, driver.clone()).await?;
        let done = Arc::new(AtomicU64::new(0));
        let line = Arc::new(AtomicU64::new(0));
        let job = ImportJob {
            reader,
            size,
            driver: driver.clone(),
            schema: schema.to_string(),
            allow_other_databases,
            done: done.clone(),
            line: line.clone(),
            on_progress,
        };
        let result = self
            .with_own_session(id, session_id, move |session, cancelled| {
                import_work(session, cancelled, job)
            })
            .await;
        let statements = done.load(Ordering::Relaxed);
        match result {
            Ok(notes) => Ok(ImportSummary { statements, notes }),
            Err(e) => {
                let line = line.load(Ordering::Relaxed);
                let place = if line > 0 { format!("Línea {line} del archivo: ") } else { String::new() };
                Err(format!(
                    "{place}{e}\n{}",
                    if !matches!(driver, DriverType::MySql) {
                        "No se importó nada: se deshizo todo.".to_string()
                    } else if statements > 0 {
                        format!("Las {statements} sentencias anteriores ya quedaron aplicadas: MySQL no permite deshacerlas.")
                    } else {
                        "No se aplicó ninguna sentencia.".to_string()
                    }
                ))
            }
        }
    }
}

/// Recorre el archivo entero sin ejecutar nada, para avisar antes de importar.
pub async fn inspect_sql(path: &Path, driver: DriverType) -> Result<SqlFileInfo, String> {
    let (mut reader, size) = Reader::open(path, driver.clone()).await?;
    let mut info = SqlFileInfo { path: path.to_string_lossy().into_owned(), size, ..Default::default() };
    loop {
        match reader.next().await? {
            Step::Statement { sql, .. } => {
                info.statements += 1;
                let words = plain_words(&sql);
                if words.first().is_some_and(|w| w.eq_ignore_ascii_case("DROP")) {
                    info.drops += 1;
                }
                if let Some(rest) = sql.split(postgres::REPLACE_MARK).nth(1).filter(|_| words[0] == "DO") {
                    info.drops += rest.split_whitespace().next().and_then(|n| n.parse::<u64>().ok()).unwrap_or(1);
                }
                if let Some(name) = other_database(&words, &driver)
                    && !info.databases.contains(&name)
                {
                    info.databases.push(name);
                }
            }
            Step::End => return Ok(info),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn quiet() -> OnProgress {
        Arc::new(|_| {})
    }

    fn file(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("datasybil-{}-{name}.sql", std::process::id()))
    }

    const ALL: ExportOptions = ExportOptions { data: true, replace: false };

    async fn connect(id: &str, extra: Value) -> DatabaseManager {
        let m = DatabaseManager::new();
        add(&m, id, extra).await;
        m
    }

    async fn add(m: &DatabaseManager, id: &str, mut config: Value) {
        config["id"] = json!(id);
        config["name"] = json!(id);
        m.connect(serde_json::from_value(config).unwrap()).await.unwrap();
    }

    fn server(variable: &str, driver: &str) -> Value {
        let settings = std::env::var(variable).expect(variable);
        let p: Vec<&str> = settings.split(',').collect();
        json!({"driver": driver, "host": "127.0.0.1", "port": p[0].parse::<u16>().unwrap(), "username": p[1], "password": p[2]})
    }

    async fn run(m: &DatabaseManager, id: &str, sql: &str) -> Vec<Vec<Value>> {
        m.execute_query(id, "t", sql).await.unwrap_or_else(|e| panic!("{sql}: {e}")).rows
    }

    #[test]
    fn auxiliares() {
        assert_eq!(without_definer("CREATE DEFINER=`ro``ot`@`%` TRIGGER t"), "CREATE TRIGGER t");
        assert_eq!(without_definer("CREATE DEFINER=admin@localhost PROCEDURE p()"), "CREATE PROCEDURE p()");
        assert_eq!(without_definer("CREATE VIEW v AS SELECT 1"), "CREATE VIEW v AS SELECT 1");
        assert!(delimited("BEGIN SET @a=';;'; END").starts_with("DELIMITER $$\n"));
        assert_eq!(with_semicolon("SELECT 1 -- x"), "SELECT 1 -- x\n;\n");
        let other = |sql: &str| other_database(&plain_words(sql), &DriverType::MySql);
        assert_eq!(other("USE `tienda`").as_deref(), Some("tienda"));
        assert_eq!(other("CREATE DATABASE /*!32312 IF NOT EXISTS*/ `x` /*!40100 DEFAULT */").as_deref(), Some("x"));
        assert_eq!(other("/*!40000 DROP DATABASE IF EXISTS `x`*/").as_deref(), Some("x"));
        assert_eq!(other("INSERT INTO t VALUES ('USE x')"), None);
    }

    #[tokio::test]
    async fn sqlite_ida_y_vuelta() {
        let m = connect("a", json!({"driver": "sqlite", "file_path": ":memory:"})).await;
        add(&m, "b", json!({"driver": "sqlite", "file_path": ":memory:"})).await;
        for sql in [
            "CREATE TABLE padre (id INTEGER PRIMARY KEY AUTOINCREMENT, t TEXT) -- fin",
            "CREATE TABLE \"hi\"\"jo;\" (a, b REAL, c BLOB, p REFERENCES padre(id), g AS (a || 'x'))",
            "INSERT INTO padre VALUES (1,'O''Ana; ñ\n--'),(7,NULL)",
            "DELETE FROM padre WHERE id = 7",
            "INSERT INTO \"hi\"\"jo;\" (a,b,c,p) VALUES (9007199254740993, 0.1, X'00FF', 1), ('1.50', 1e300, X'', NULL), (CAST(X'610062' AS TEXT), 9e999, 'texto', 1)",
            "CREATE INDEX i ON padre(t)",
            "CREATE VIEW v AS SELECT count(*) AS n FROM padre",
            "CREATE TRIGGER tr AFTER INSERT ON padre BEGIN UPDATE padre SET t = 'no' WHERE id = 1; END",
        ] {
            run(&m, "a", sql).await;
        }
        let path = file("sqlite");
        let done = m.export_backup("a", "r", "main", &path, ALL, quiet()).await.unwrap();
        assert_eq!((done.tables, done.rows, done.views, done.triggers), (2, 4, 1, 1));
        assert!(!partial_path(&path).exists());
        m.import_sql("b", "i", "main", &path, false, quiet()).await.unwrap();
        for sql in [
            "SELECT type, name, sql FROM sqlite_master ORDER BY type, name",
            "SELECT id, t FROM padre",
            "SELECT typeof(a), hex(a), typeof(b), b, typeof(c), hex(c), p, g FROM \"hi\"\"jo;\" ORDER BY rowid",
            "SELECT * FROM sqlite_sequence",
        ] {
            assert_eq!(run(&m, "a", sql).await, run(&m, "b", sql).await, "{sql}");
        }

        // Repetir sobre lo mismo falla y no deja nada a medias.
        run(&m, "b", "DELETE FROM \"hi\"\"jo;\"").await;
        run(&m, "b", "DELETE FROM padre").await;
        let e = m.import_sql("b", "i", "main", &path, false, quiet()).await.unwrap_err();
        assert!(e.contains("Línea") && e.contains("se deshizo todo"), "{e}");
        assert_eq!(run(&m, "b", "SELECT count(*) FROM padre").await[0][0], json!(0));
        // Con reemplazo sí se puede restaurar encima.
        m.export_backup("a", "r", "main", &path, ExportOptions { data: true, replace: true }, quiet()).await.unwrap();
        m.import_sql("b", "i", "main", &path, false, quiet()).await.unwrap();
        assert_eq!(run(&m, "b", "SELECT id, t FROM padre").await, run(&m, "a", "SELECT id, t FROM padre").await);

        let s = m.table_structure("a", "e", "main", "hi\"jo;").await.unwrap();
        let titles: Vec<_> = s.sections.iter().map(|s| (s.title.as_str(), s.rows.len())).collect();
        assert_eq!(titles, [("Columnas", 5), ("Índices", 0), ("Llaves foráneas", 1), ("La usan", 0), ("Triggers", 0)]);
        let s = m.table_structure("a", "e", "main", "padre").await.unwrap();
        assert_eq!((s.sections[1].rows.len(), s.sections[3].rows.len(), s.sections[4].rows.len()), (1, 1, 1));
        assert!(s.ddl.unwrap().contains("CREATE INDEX i"));
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn fallo_no_pisa_el_respaldo_anterior() {
        let m = connect("a", json!({"driver": "sqlite", "file_path": ":memory:"})).await;
        run(&m, "a", "CREATE VIRTUAL TABLE f USING fts5(x)").await;
        let path = file("previo");
        std::fs::write(&path, "bueno").unwrap();
        let e = m.export_backup("a", "r", "main", &path, ALL, quiet()).await.unwrap_err();
        assert!(e.contains("virtuales"), "{e}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "bueno");
        assert!(!partial_path(&path).exists());
        std::fs::write(&path, [0xff, 0xfe, b'S', 0]).unwrap();
        assert!(inspect_sql(&path, DriverType::Sqlite).await.unwrap_err().contains("UTF-16"));
        std::fs::remove_file(path).unwrap();
    }

    const SOURCE: &str = "datasybil_respaldo";

    async fn mysql_source(m: &DatabaseManager) {
        for sql in [
            "DROP DATABASE IF EXISTS datasybil_respaldo",
            "CREATE DATABASE datasybil_respaldo CHARACTER SET utf8mb4",
            "USE datasybil_respaldo",
            "SET SESSION sql_mode = 'NO_AUTO_VALUE_ON_ZERO', time_zone = '-06:00'",
            "CREATE FUNCTION doble(n INT) RETURNS INT DETERMINISTIC BEGIN DECLARE r INT; SET r = n * 2; RETURN r; END",
            "CREATE PROCEDURE `mi proc`() BEGIN SELECT ';;' AS a; SELECT '$$'; END",
            "CREATE TABLE zpadre (id INT UNSIGNED AUTO_INCREMENT PRIMARY KEY, `raro``;` VARCHAR(80) UNIQUE COMMENT 'co''m;')",
            "INSERT INTO zpadre VALUES (0, 'cero'), (5, 'O''Ana \\\\ \\n\\r\\0\\Z ñ 😀 ;')",
            "CREATE TABLE tipos (id BIGINT PRIMARY KEY, padre INT UNSIGNED, f FLOAT, d DOUBLE, n DECIMAL(40,5), b BIT(9), bin VARBINARY(20), bl BLOB, j JSON, ts TIMESTAMP(3) NULL, dt DATETIME, ti TIME, y YEAR, e ENUM('a','b'), s SET('x','y'), g GEOMETRY, l1 VARCHAR(20) CHARACTER SET latin1, gen INT AS (YEAR(creado) * 2) STORED, creado DATETIME DEFAULT CURRENT_TIMESTAMP, KEY por_e (e, y), CONSTRAINT fk FOREIGN KEY (padre) REFERENCES zpadre (id) ON DELETE CASCADE)",
            "INSERT INTO tipos (id, padre, f, d, n, b, bin, bl, j, ts, dt, ti, y, e, s, g, l1, creado) VALUES (9223372036854775807, 5, 0.1234567, 1.7976931348623157e308, 12345678901234567890123456789012345.12345, b'100000001', 0x00FF27, 0x5C27, '{\"a\": \"x\\\\\"y\", \"n\": 1.0}', '2024-03-10 02:30:00.123', '0000-00-00', '-838:59:59', 1999, 'b', 'x,y', ST_GeomFromText('POINT(1 2)'), 'año', '2020-01-01'), (1, NULL, NULL, NULL, NULL, NULL, '', '', NULL, NULL, NULL, NULL, NULL, NULL, '', NULL, '', '2020-01-01')",
            "CREATE TABLE vacia (x INT)",
            "CREATE VIEW a_vista AS SELECT doble(id) AS dos, `raro``;` AS nombre FROM z_vista WHERE `raro``;` <> 'ñ'",
        ] {
            // `a_vista` depende de `z_vista`: se crea antes.
            if sql.starts_with("CREATE VIEW a_vista") {
                run(m, "c", "CREATE VIEW z_vista AS SELECT * FROM zpadre").await;
            }
            run(m, "c", sql).await;
        }
        run(m, "c", "CREATE TABLE temporal (x INT)").await;
        run(m, "c", "CREATE VIEW rota AS SELECT * FROM temporal").await;
        run(m, "c", "DROP TABLE temporal").await;
        run(m, "c", "CREATE TRIGGER tr BEFORE INSERT ON zpadre FOR EACH ROW BEGIN SET NEW.`raro``;` = CONCAT(NEW.`raro``;`, ';'); END").await;
        // Muchas filas: varios INSERT y lecturas a trozos.
        run(m, "c", "CREATE TABLE grande (id INT PRIMARY KEY, t TEXT)").await;
        run(m, "c", "INSERT INTO grande SELECT a.n * 100 + b.n, REPEAT(CONCAT('ñ;''', a.n), 60) FROM (SELECT ROW_NUMBER() OVER () n FROM information_schema.COLLATIONS LIMIT 100) a, (SELECT ROW_NUMBER() OVER () n FROM information_schema.COLLATIONS LIMIT 99) b").await;
    }

    /// Todo lo que debe quedar igual tras restaurar en `db`.
    async fn picture(m: &DatabaseManager, db: &str) -> Vec<Vec<Vec<Value>>> {
        let mut out = Vec::new();
        run(m, "c", &format!("USE {db}")).await;
        run(m, "c", "SET SESSION time_zone = '+00:00'").await;
        for sql in [
            "SELECT *, f + 0e0, HEX(bin), HEX(bl), HEX(l1), HEX(g), JSON_TYPE(j->'$.n') FROM tipos ORDER BY id",
            "SELECT *, HEX(`raro``;`) FROM zpadre ORDER BY id",
            "SELECT COUNT(*), SUM(CRC32(CONCAT(id, t))) FROM grande",
            "SELECT * FROM a_vista ORDER BY 1",
            "SELECT TABLE_NAME, TABLE_TYPE FROM information_schema.TABLES WHERE TABLE_SCHEMA = DATABASE() AND TABLE_NAME <> 'rota' ORDER BY 1",
            "SHOW CREATE TABLE tipos",
            "SHOW CREATE TABLE zpadre",
            "SHOW CREATE TABLE vacia",
        ] {
            out.push(run(m, "c", sql).await);
        }
        for (sql, columns) in [
            ("SHOW CREATE TRIGGER tr", [1, 2, 4]),
            ("SHOW CREATE FUNCTION doble", [1, 2, 4]),
            ("SHOW CREATE PROCEDURE `mi proc`", [1, 2, 4]),
        ] {
            let row = run(m, "c", sql).await.remove(0);
            out.push(vec![columns.iter().map(|i| json!(without_definer(row[*i].as_str().unwrap()))).collect()]);
        }
        out
    }

    async fn recreate(m: &DatabaseManager, db: &str) {
        run(m, "c", &format!("DROP DATABASE IF EXISTS {db}")).await;
        run(m, "c", &format!("CREATE DATABASE {db} CHARACTER SET utf8mb4")).await;
    }

    /// `DATASYBIL_TEST_MYSQL_BIN`: carpeta con `mysql` y `mysqldump`.
    #[tokio::test]
    #[ignore]
    async fn mysql_real_respaldo() {
        let m = Arc::new(connect("c", server("DATASYBIL_TEST_MYSQL", "mysql")).await);
        mysql_source(&m).await;
        let expected = picture(&m, SOURCE).await;
        let path = file("mysql");
        let done = m.export_backup("c", "r", SOURCE, &path, ALL, quiet()).await.unwrap();
        assert_eq!((done.tables, done.rows, done.views, done.routines, done.triggers), (4, 9904, 2, 2, 1));
        assert!(done.notes.iter().any(|n| n.contains("rota")), "{:?}", done.notes);
        let info = inspect_sql(&path, DriverType::MySql).await.unwrap();
        assert!(info.databases.is_empty(), "{info:?}");

        // Nuestro respaldo, con nuestra importación.
        recreate(&m, "datasybil_copia").await;
        m.import_sql("c", "i", "datasybil_copia", &path, false, quiet()).await.unwrap();
        assert_eq!(picture(&m, "datasybil_copia").await, expected);
        // Sin reemplazo no pisa nada.
        let e = m.import_sql("c", "i", "datasybil_copia", &path, false, quiet()).await.unwrap_err();
        assert!(e.contains("already exists") && e.contains("ya quedaron aplicadas"), "{e}");
        m.export_backup("c", "r", SOURCE, &path, ExportOptions { data: true, replace: true }, quiet()).await.unwrap();
        m.import_sql("c", "i", "datasybil_copia", &path, false, quiet()).await.unwrap();
        assert_eq!(picture(&m, "datasybil_copia").await, expected);

        // Contra las herramientas oficiales, en los dos sentidos.
        let bin = PathBuf::from(std::env::var("DATASYBIL_TEST_MYSQL_BIN").unwrap());
        let settings = std::env::var("DATASYBIL_TEST_MYSQL").unwrap();
        let p: Vec<String> = settings.split(',').map(str::to_string).collect();
        let tool = |name: &str| {
            let mut c = std::process::Command::new(bin.join(name));
            c.env("MYSQL_PWD", &p[2]).args(["--no-defaults", "-h127.0.0.1"]).arg(format!("-P{}", p[0])).arg(format!("-u{}", p[1]));
            c
        };
        recreate(&m, "datasybil_copia").await;
        let run_tool = tool("mysql").args(["--default-character-set=utf8mb4", "datasybil_copia"]).stdin(std::fs::File::open(&path).unwrap()).output().unwrap();
        assert!(run_tool.status.success(), "{}", String::from_utf8_lossy(&run_tool.stderr));
        assert_eq!(picture(&m, "datasybil_copia").await, expected);

        run(&m, "c", "DROP VIEW datasybil_respaldo.rota").await;
        let dump = file("mysqldump");
        for extra in [vec![SOURCE], vec!["--skip-extended-insert", SOURCE], vec!["--databases", SOURCE]] {
            let own_database = extra[0] == "--databases";
            let out = tool("mysqldump").args(["--routines", "--no-tablespaces", "--set-gtid-purged=OFF"]).arg(format!("--result-file={}", dump.display())).args(&extra).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            recreate(&m, "datasybil_copia").await;
            let result = m.import_sql("c", "i", "datasybil_copia", &dump, false, quiet()).await;
            if own_database {
                assert_eq!(inspect_sql(&dump, DriverType::MySql).await.unwrap().databases, [SOURCE]);
                let e = result.unwrap_err();
                assert!(e.contains("cambia por su cuenta"), "{e}");
            } else {
                result.unwrap();
                // mysqldump redondea FLOAT; el resto debe ser idéntico.
                let mut copy = picture(&m, "datasybil_copia").await;
                let mut original = expected.clone();
                for p in [&mut copy, &mut original] {
                    for row in &mut p[0] {
                        row[2] = Value::Null;
                        row[19] = Value::Null;
                    }
                }
                assert_eq!(copy, original);
            }
        }

        // Cancelar deja el archivo anterior intacto.
        std::fs::write(&dump, "bueno").unwrap();
        run(&m, "c", "CREATE VIEW datasybil_respaldo.lenta AS SELECT SLEEP(20) AS s").await;
        run(&m, "c", "CREATE TABLE datasybil_copia.x (a INT)").await;
        std::fs::write(&path, "INSERT INTO x VALUES (1);\nSELECT SLEEP(20);\nINSERT INTO x VALUES (2);").unwrap();
        let task = {
            let (m, path) = (m.clone(), path.clone());
            tokio::spawn(async move { m.import_sql("c", "i", "datasybil_copia", &path, false, quiet()).await })
        };
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert!(m.cancel_query("c", "i").await.unwrap());
        let r = task.await.unwrap();
        let e = r.unwrap_err();
        assert!(e.contains("ancelad") && e.contains("ya quedaron"), "{e}");
        assert_eq!(run(&m, "c", "SELECT COUNT(*) FROM datasybil_copia.x").await[0][0], json!(1));

        let s = m.table_structure("c", "e", SOURCE, "tipos").await.unwrap();
        let rows: Vec<_> = s.sections.iter().map(|s| s.rows.len()).collect();
        assert_eq!(rows, [19, 3, 1, 0, 0]);
        assert_eq!(s.sections[2].rows[0][2], json!("datasybil_respaldo.zpadre"));
        assert!(s.ddl.unwrap().starts_with("CREATE TABLE `tipos`"));
        let s = m.table_structure("c", "e", SOURCE, "zpadre").await.unwrap();
        assert_eq!((s.sections[3].rows.len(), s.sections[4].rows.len()), (1, 1));
        for db in [SOURCE, "datasybil_copia"] {
            run(&m, "c", &format!("DROP DATABASE {db}")).await;
        }
        let _ = (std::fs::remove_file(path), std::fs::remove_file(dump));
    }

    /// `DATASYBIL_TEST_PG_DUMP`: archivo de `pg_dump` con la tabla `resp.t`.
    #[tokio::test]
    #[ignore]
    async fn postgres_real_importacion() {
        let m = connect("c", server("DATASYBIL_TEST_PG", "postgres")).await;
        run(&m, "c", "DROP SCHEMA IF EXISTS resp CASCADE").await;
        let dump = PathBuf::from(std::env::var("DATASYBIL_TEST_PG_DUMP").unwrap());
        m.import_sql("c", "i", "public", &dump, false, quiet()).await.unwrap();
        assert_eq!(run(&m, "c", "SELECT id, txt FROM resp.t ORDER BY id").await, [
            vec![json!(1), json!("a;b\t'ñ\\")],
            vec![json!(2), Value::Null],
        ]);
        assert_eq!(run(&m, "c", "SELECT resp.f(2)").await[0][0], json!(4));
        let s = m.table_structure("c", "e", "resp", "t").await.unwrap();
        assert_eq!((s.sections[0].rows.len(), s.sections[1].rows.len()), (2, 1));

        // Un fallo al final deshace todo.
        let path = file("pg");
        std::fs::write(&path, "CREATE TABLE a_medias (x int);\nCOPY a_medias (x) FROM stdin;\n1\nno\n\\.\n").unwrap();
        let e = m.import_sql("c", "i", "public", &path, false, quiet()).await.unwrap_err();
        assert!(e.contains("se deshizo todo"), "{e}");
        assert_eq!(run(&m, "c", "SELECT to_regclass('public.a_medias')").await[0][0], Value::Null);
        run(&m, "c", "DROP SCHEMA resp CASCADE").await;
        std::fs::remove_file(path).unwrap();
    }
}
