//! Estructura de una tabla: columnas, índices, llaves, triggers y su SQL.

use crate::db::{DatabaseManager, Session, Work};
use crate::models::DriverType;
use serde::Serialize;
use serde_json::Value;

#[derive(Debug, Serialize)]
pub struct Section {
    pub title: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

#[derive(Debug, Serialize)]
pub struct TableStructure {
    pub sections: Vec<Section>,
    pub ddl: Option<String>,
}

fn queries(driver: &DriverType, schema: &str, table: &str) -> (Vec<(&'static str, String)>, String) {
    let text = |s: &str| match driver {
        DriverType::MySql => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
        _ => format!("'{}'", s.replace('\'', "''")),
    };
    let (s, t) = (text(schema), text(table));
    match driver {
        DriverType::MySql => (
            vec![
                ("Columnas", format!("SELECT COLUMN_NAME AS `Columna`, COLUMN_TYPE AS `Tipo`, IF(IS_NULLABLE = 'YES', 'Sí', 'No') AS `Admite NULL`, COLUMN_DEFAULT AS `Por defecto`, EXTRA AS `Extra`, COLLATION_NAME AS `Cotejamiento`, COLUMN_COMMENT AS `Comentario` FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t} ORDER BY ORDINAL_POSITION")),
                ("Índices", format!("SELECT INDEX_NAME AS `Índice`, GROUP_CONCAT(COALESCE(COLUMN_NAME, '(expresión)') ORDER BY SEQ_IN_INDEX SEPARATOR ', ') AS `Columnas`, IF(MAX(NON_UNIQUE) = 0, 'Sí', 'No') AS `Único`, MAX(INDEX_TYPE) AS `Tipo` FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = {s} AND TABLE_NAME = {t} GROUP BY INDEX_NAME ORDER BY INDEX_NAME <> 'PRIMARY', INDEX_NAME")),
                ("Llaves foráneas", format!("SELECT k.CONSTRAINT_NAME AS `Llave`, GROUP_CONCAT(k.COLUMN_NAME ORDER BY k.ORDINAL_POSITION SEPARATOR ', ') AS `Columnas`, CONCAT(MAX(k.REFERENCED_TABLE_SCHEMA), '.', MAX(k.REFERENCED_TABLE_NAME)) AS `Apunta a`, GROUP_CONCAT(k.REFERENCED_COLUMN_NAME ORDER BY k.ORDINAL_POSITION SEPARATOR ', ') AS `Columnas destino`, MAX(r.UPDATE_RULE) AS `Al actualizar`, MAX(r.DELETE_RULE) AS `Al borrar` FROM information_schema.KEY_COLUMN_USAGE k JOIN information_schema.REFERENTIAL_CONSTRAINTS r ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME AND r.TABLE_NAME = k.TABLE_NAME WHERE k.TABLE_SCHEMA = {s} AND k.TABLE_NAME = {t} AND k.REFERENCED_TABLE_NAME IS NOT NULL GROUP BY k.CONSTRAINT_NAME ORDER BY k.CONSTRAINT_NAME")),
                ("La usan", format!("SELECT CONCAT(TABLE_SCHEMA, '.', TABLE_NAME) AS `Tabla`, COLUMN_NAME AS `Columna`, REFERENCED_COLUMN_NAME AS `Apunta a`, CONSTRAINT_NAME AS `Llave` FROM information_schema.KEY_COLUMN_USAGE WHERE REFERENCED_TABLE_SCHEMA = {s} AND REFERENCED_TABLE_NAME = {t} ORDER BY 1, CONSTRAINT_NAME, ORDINAL_POSITION")),
                ("Triggers", format!("SELECT TRIGGER_NAME AS `Trigger`, CONCAT(ACTION_TIMING, ' ', EVENT_MANIPULATION) AS `Cuándo`, ACTION_STATEMENT AS `Código` FROM information_schema.TRIGGERS WHERE EVENT_OBJECT_SCHEMA = {s} AND EVENT_OBJECT_TABLE = {t} ORDER BY ACTION_TIMING, EVENT_MANIPULATION, ACTION_ORDER")),
            ],
            format!("SHOW CREATE TABLE `{}`.`{}`", schema.replace('`', "``"), table.replace('`', "``")),
        ),
        DriverType::Sqlite => (
            vec![
                ("Columnas", format!("SELECT name AS \"Columna\", type AS \"Tipo\", CASE \"notnull\" WHEN 0 THEN 'Sí' ELSE 'No' END AS \"Admite NULL\", dflt_value AS \"Por defecto\", CASE WHEN pk > 0 THEN 'Sí' ELSE '' END AS \"Clave primaria\" FROM pragma_table_xinfo({t}) WHERE hidden <> 1")),
                ("Índices", format!("SELECT l.name AS \"Índice\", (SELECT group_concat(COALESCE(i.name, '(expresión)'), ', ') FROM pragma_index_info(l.name) i) AS \"Columnas\", CASE l.\"unique\" WHEN 1 THEN 'Sí' ELSE 'No' END AS \"Único\" FROM pragma_index_list({t}) l ORDER BY l.name")),
                ("Llaves foráneas", format!("SELECT \"from\" AS \"Columna\", \"table\" AS \"Apunta a\", \"to\" AS \"Columna destino\", on_update AS \"Al actualizar\", on_delete AS \"Al borrar\" FROM pragma_foreign_key_list({t}) ORDER BY id, seq")),
                ("La usan", format!("SELECT m.name AS \"Tabla\", f.\"from\" AS \"Columna\", f.\"to\" AS \"Apunta a\" FROM sqlite_master m, pragma_foreign_key_list(m.name) f WHERE m.type = 'table' AND f.\"table\" = {t} COLLATE NOCASE ORDER BY 1, f.id, f.seq")),
                ("Triggers", format!("SELECT name AS \"Trigger\", sql AS \"Código\" FROM sqlite_master WHERE type = 'trigger' AND tbl_name = {t} COLLATE NOCASE ORDER BY name")),
            ],
            format!("SELECT '', group_concat(sql, char(59, 10)) FROM (SELECT sql FROM sqlite_master WHERE tbl_name = {t} COLLATE NOCASE AND sql IS NOT NULL ORDER BY rowid)"),
        ),
        DriverType::Postgres => {
            let oid = format!("(SELECT c.oid FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = {s} AND c.relname = {t})");
            (
                vec![
                    ("Columnas", format!("SELECT a.attname AS \"Columna\", format_type(a.atttypid, a.atttypmod) AS \"Tipo\", CASE WHEN a.attnotnull THEN 'No' ELSE 'Sí' END AS \"Admite NULL\", pg_get_expr(d.adbin, d.adrelid) AS \"Por defecto\", col_description(a.attrelid, a.attnum) AS \"Comentario\" FROM pg_attribute a LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum")),
                    ("Índices", format!("SELECT indexname AS \"Índice\", indexdef AS \"Definición\" FROM pg_indexes WHERE schemaname = {s} AND tablename = {t} ORDER BY indexname")),
                    ("Restricciones y llaves", format!("SELECT conname AS \"Nombre\", pg_get_constraintdef(oid) AS \"Definición\" FROM pg_constraint WHERE conrelid = {oid} ORDER BY contype, conname")),
                    ("La usan", format!("SELECT conrelid::regclass::text AS \"Tabla\", pg_get_constraintdef(oid) AS \"Definición\" FROM pg_constraint WHERE confrelid = {oid} AND contype = 'f' ORDER BY 1, conname")),
                    ("Triggers", format!("SELECT tgname AS \"Trigger\", pg_get_triggerdef(oid) AS \"Código\" FROM pg_trigger WHERE tgrelid = {oid} AND NOT tgisinternal ORDER BY tgname")),
                ],
                format!("SELECT '', CASE WHEN relkind IN ('v', 'm') THEN pg_get_viewdef(oid, true) END FROM pg_class WHERE oid = {oid}"),
            )
        }
    }
}

fn read<'a>(
    session: &'a mut Session,
    sections: Vec<(&'static str, String)>,
    ddl: String,
) -> Work<'a, TableStructure> {
    Box::pin(async move {
        let mut out = Vec::new();
        for (title, sql) in sections {
            let set = session.run(&sql).await?;
            out.push(Section {
                title: title.to_string(),
                columns: set.columns.into_iter().map(|c| c.name).collect(),
                rows: set.rows,
            });
        }
        let set = session.run(&ddl).await?;
        let ddl = set.rows.first().and_then(|r| r.get(1)).and_then(Value::as_str).map(str::to_string);
        Ok(Ok(TableStructure { sections: out, ddl }))
    })
}

impl DatabaseManager {
    pub async fn table_structure(
        &self,
        id: &str,
        session_id: &str,
        schema: &str,
        table: &str,
    ) -> Result<TableStructure, String> {
        let (sections, ddl) = queries(&self.driver(id).await?, schema, table);
        self.with_own_session(id, session_id, move |session, _| read(session, sections, ddl))
            .await
    }
}
