//! Procedimientos y funciones: su código y una llamada lista para completar.

use crate::backup::{delimited, without_definer};
use crate::db::{DatabaseManager, Session, Work};
use crate::models::DriverType;
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Clone, Deserialize)]
pub struct Routine {
    pub schema: String,
    pub name: String,
    /// `FUNCTION` o `PROCEDURE`.
    pub kind: String,
    /// `oid` en PostgreSQL, donde varias pueden llamarse igual.
    pub id: Option<String>,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Script {
    Code,
    Call,
}

pub(crate) const MYSQL_LIST: &str = "SELECT CAST(ROUTINE_SCHEMA AS CHAR), CAST(ROUTINE_NAME AS CHAR), CAST(ROUTINE_TYPE AS CHAR), '', CAST(DATA_TYPE AS CHAR), NULL FROM information_schema.ROUTINES WHERE ROUTINE_TYPE IN ('PROCEDURE', 'FUNCTION') AND ROUTINE_SCHEMA NOT IN ('information_schema', 'performance_schema', 'mysql', 'sys') ORDER BY 1, 2, 3";

/// Sin agregados (no tienen código que mostrar) ni las que instaló una extensión.
pub(crate) const POSTGRES_LIST: &str = "SELECT n.nspname::text, p.proname::text, CASE p.prokind WHEN 'p' THEN 'PROCEDURE' ELSE 'FUNCTION' END, pg_get_function_identity_arguments(p.oid), pg_get_function_result(p.oid), p.oid::text FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE p.prokind <> 'a' AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') ORDER BY 1, 2, 4";

fn backtick(name: &str) -> String {
    format!("`{}`", name.replace('`', "``"))
}

fn double_quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn mysql_text(text: &str) -> String {
    format!("'{}'", text.replace('\\', "\\\\").replace('\'', "''"))
}

/// Nombre y tipo del parámetro, sin poder cerrar el comentario.
fn note(name: &str, data_type: &str) -> String {
    format!("/* {} */", format!("{name} {data_type}").trim().replace("*/", "* /").replace("/*", "/ *"))
}

fn text(row: &[Value], index: usize) -> &str {
    row.get(index).and_then(Value::as_str).unwrap_or("")
}

/// Pone la base delante del nombre: la pestaña puede no tener ninguna elegida.
fn qualified(sql: &str, routine: &Routine) -> String {
    let bare = without_definer(sql);
    for name in [backtick(&routine.name), double_quoted(&routine.name)] {
        if let Some(rest) = bare.strip_prefix(&format!("CREATE {} {name}", routine.kind)) {
            let head = &sql[..sql.len() - rest.len() - name.len()];
            return format!("{head}{}.{}{rest}", backtick(&routine.schema), backtick(&routine.name));
        }
    }
    sql.to_string()
}

fn mysql_code(routine: &Routine, sql: &str, mode: &str, current_mode: &str) -> String {
    let name = format!("{}.{}", backtick(&routine.schema), backtick(&routine.name));
    // El DROP va comentado: ejecutar todo con un error en el CREATE la borraría.
    let mut out = format!(
        "-- Para guardar cambios, ejecuta primero el DROP (sin los guiones) y luego el CREATE.\n-- DROP {} {};\n",
        routine.kind,
        name.replace(['\n', '\r'], " ")
    );
    if mode != current_mode {
        out.push_str(&format!("-- Se creó con otro sql_mode: SET SESSION sql_mode = {};\n", mysql_text(mode)));
    }
    out + &delimited(&qualified(sql, routine))
}

/// `params`: modo, nombre y tipo.
fn mysql_call(routine: &Routine, params: &[Vec<Value>]) -> String {
    let name = format!("{}.{}", backtick(&routine.schema), backtick(&routine.name));
    let (mut before, mut arguments, mut after) = (String::new(), Vec::new(), Vec::new());
    for p in params {
        let (mode, param, comment) = (text(p, 0), text(p, 1), note(text(p, 1), text(p, 2)));
        if matches!(mode, "OUT" | "INOUT") {
            let variable = format!("@{}", backtick(param));
            if mode == "INOUT" {
                before.push_str(&format!("SET {variable} = NULL; {comment}\n"));
            }
            after.push(variable.clone());
            arguments.push(variable);
        } else {
            arguments.push(format!("NULL {comment}"));
        }
    }
    let arguments = arguments.join(", ");
    if routine.kind == "FUNCTION" {
        return format!("SELECT {name}({arguments}) AS resultado;\n");
    }
    let after = if after.is_empty() { String::new() } else { format!("SELECT {};\n", after.join(", ")) };
    format!("{before}CALL {name}({arguments});\n{after}")
}

/// `params`: modo (`i`, `o`, `b`, `v`), nombre, tipo y si tiene valor por defecto.
fn postgres_call(routine: &Routine, params: &[Vec<Value>]) -> String {
    let name = format!("{}.{}", double_quoted(&routine.schema), double_quoted(&routine.name));
    let (mut arguments, mut optional) = (Vec::new(), Vec::new());
    for p in params {
        let (mode, param, data_type) = (text(p, 0), text(p, 1), text(p, 2));
        if text(p, 3) == "t" {
            optional.push(format!("{param} {data_type}").trim().replace(['\n', '\r'], " "));
            continue;
        }
        let variadic = if mode == "v" { "VARIADIC " } else { "" };
        // Con su tipo, para acertar entre varias que se llamen igual.
        let comment = if param.is_empty() { String::new() } else { format!(" {}", note(param, "")) };
        arguments.push(format!("{variadic}NULL::{data_type}{comment}"));
    }
    let arguments = arguments.join(", ");
    let head = if optional.is_empty() {
        String::new()
    } else {
        format!("-- Opcionales, con valor por defecto: {}\n", optional.join(", "))
    };
    if routine.kind == "PROCEDURE" {
        format!("{head}CALL {name}({arguments});\n")
    } else {
        format!("{head}SELECT * FROM {name}({arguments});\n")
    }
}

fn script<'a>(session: &'a mut Session, driver: DriverType, routine: Routine, script: Script) -> Work<'a, String> {
    Box::pin(async move {
        let gone = || Ok(Err(format!("{} ya no existe. Recarga la conexión.", routine.name)));
        match (driver, script) {
            (DriverType::MySql, Script::Code) => {
                let current = session.run("SELECT @@SESSION.sql_mode").await?.rows;
                let show = format!("SHOW CREATE {} {}.{}", routine.kind, backtick(&routine.schema), backtick(&routine.name));
                let rows = session.run(&show).await?.rows;
                let Some(row) = rows.first() else { return gone() };
                if !row.get(2).is_some_and(Value::is_string) {
                    return Ok(Err(format!("Tu usuario no tiene permiso para ver el código de {}.", routine.name)));
                }
                let current = current.first().map_or("", |r| text(r, 0));
                Ok(Ok(mysql_code(&routine, text(row, 2), text(row, 1), current)))
            }
            (DriverType::MySql, Script::Call) => {
                let sql = format!(
                    "SELECT CAST(PARAMETER_MODE AS CHAR), CAST(PARAMETER_NAME AS CHAR), CAST(DTD_IDENTIFIER AS CHAR) FROM information_schema.PARAMETERS WHERE SPECIFIC_SCHEMA = {} AND SPECIFIC_NAME = {} AND ROUTINE_TYPE = {} AND ORDINAL_POSITION > 0 ORDER BY ORDINAL_POSITION",
                    mysql_text(&routine.schema),
                    mysql_text(&routine.name),
                    mysql_text(&routine.kind)
                );
                let rows = session.run(&sql).await?.rows;
                Ok(Ok(mysql_call(&routine, &rows)))
            }
            (DriverType::Postgres, script) => {
                let Some(oid) = routine.id.as_deref().and_then(|id| id.parse::<u32>().ok()) else {
                    return gone();
                };
                let rows = session
                    .run(&format!("SELECT pg_get_functiondef(oid), prorettype::regtype::text FROM pg_proc WHERE oid = {oid}"))
                    .await?
                    .rows;
                let Some(row) = rows.first() else { return gone() };
                if script == Script::Code {
                    return Ok(Ok(format!("{};\n", text(row, 0).trim_end())));
                }
                if matches!(text(row, 1), "trigger" | "event_trigger") {
                    return Ok(Err(format!("{} es una función de trigger: la llama el servidor, no se puede ejecutar a mano.", routine.name)));
                }
                // Los OUT se pasan al llamar a un procedimiento (desde la 14), no a una función.
                let sql = format!(
                    "SELECT m, coalesce(a, ''), format_type(t, NULL), CASE WHEN m IN ('i', 'b', 'v') AND inputs > pronargs - pronargdefaults THEN 't' ELSE 'f' END FROM (
                        SELECT p.pronargs, p.pronargdefaults, p.prokind, u.n, coalesce(p.proargmodes[u.n]::text, 'i') AS m, p.proargnames[u.n] AS a, u.t,
                            count(*) FILTER (WHERE coalesce(p.proargmodes[u.n]::text, 'i') IN ('i', 'b', 'v') OR p.prokind = 'p' AND p.pronargs = cardinality(p.proallargtypes)) OVER (ORDER BY u.n) AS inputs
                        FROM pg_proc p, unnest(coalesce(p.proallargtypes, p.proargtypes::oid[])) WITH ORDINALITY u(t, n) WHERE p.oid = {oid}
                    ) x WHERE m IN ('i', 'b', 'v') OR m = 'o' AND prokind = 'p' ORDER BY n"
                );
                let rows = session.run(&sql).await?.rows;
                Ok(Ok(postgres_call(&routine, &rows)))
            }
            (DriverType::Sqlite, _) => gone(),
        }
    })
}

impl DatabaseManager {
    pub async fn routine_script(
        &self,
        id: &str,
        session_id: &str,
        routine: Routine,
        what: Script,
    ) -> Result<String, String> {
        if !matches!(routine.kind.as_str(), "FUNCTION" | "PROCEDURE") {
            return Err("Tipo de rutina desconocido.".into());
        }
        let driver = self.driver(id).await?;
        self.with_own_session(id, session_id, move |session, _| script(session, driver, routine, what))
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn routine(schema: &str, name: &str, kind: &str) -> Routine {
        Routine { schema: schema.into(), name: name.into(), kind: kind.into(), id: None }
    }

    #[test]
    fn mysql_codigo_y_llamada() {
        let r = routine("ti`enda", "mi proc", "PROCEDURE");
        let sql = "CREATE DEFINER=`ana`@`%` PROCEDURE `mi proc`(IN a INT)\nBEGIN SELECT 1; END";
        let code = mysql_code(&r, sql, "ANSI", "");
        assert!(code.contains("DELIMITER ;;\nCREATE DEFINER=`ana`@`%` PROCEDURE `ti``enda`.`mi proc`(IN a INT)\nBEGIN"), "{code}");
        assert!(code.contains("\n-- DROP PROCEDURE") && code.contains("sql_mode = 'ANSI'"));
        assert!(qualified("CREATE PROCEDURE \"mi proc\"()", &r).starts_with("CREATE PROCEDURE `ti``enda`.`mi proc`()"));
        let params = [
            vec![json!("IN"), json!("a*/b"), json!("int")],
            vec![json!("INOUT"), json!("c"), json!("text")],
            vec![json!("OUT"), json!("d"), json!("int")],
        ];
        assert_eq!(
            mysql_call(&r, &params),
            "SET @`c` = NULL; /* c text */\nCALL `ti``enda`.`mi proc`(NULL /* a* /b int */, @`c`, @`d`);\nSELECT @`c`, @`d`;\n"
        );
        assert_eq!(mysql_call(&routine("t", "f", "FUNCTION"), &[]), "SELECT `t`.`f`() AS resultado;\n");
    }

    fn server(variable: &str, driver: &str) -> Value {
        let settings = std::env::var(variable).expect(variable);
        let p: Vec<&str> = settings.split(',').collect();
        json!({"id": "c", "name": "c", "driver": driver, "host": "127.0.0.1", "port": p[0].parse::<u16>().unwrap(), "username": p[1], "password": p[2]})
    }

    async fn run(m: &DatabaseManager, sql: &str) -> Vec<Vec<Value>> {
        m.execute_query("c", "t", sql).await.unwrap_or_else(|e| panic!("{sql}: {e}")).rows
    }

    /// Como la aparece en el explorador.
    async fn find(m: &DatabaseManager, schema: &str, name: &str, arguments: &str) -> Routine {
        let meta = m.get_schema_metadata("c").await.unwrap();
        let s = meta.schemas.into_iter().find(|s| s.name == schema).unwrap();
        let r = s.routines.iter().find(|r| r.name == name && r.arguments == arguments);
        let r = r.unwrap_or_else(|| panic!("{name}({arguments}) no está en {:?}", s.routines));
        Routine { schema: schema.into(), name: r.name.clone(), kind: r.kind.clone(), id: r.id.clone() }
    }

    /// Lo que haría el editor: quita los comentarios y el `DELIMITER`.
    fn create(code: &str) -> String {
        let lines: Vec<&str> = code.lines().filter(|l| !l.starts_with("-- ") && !l.starts_with("DELIMITER") && *l != ";;").collect();
        lines.join("\n")
    }

    #[tokio::test]
    #[ignore]
    async fn mysql_real_rutinas() {
        let m = DatabaseManager::new();
        m.connect(serde_json::from_value(server("DATASYBIL_TEST_MYSQL", "mysql")).unwrap()).await.unwrap();
        for sql in [
            "DROP DATABASE IF EXISTS `ds rut`",
            "CREATE DATABASE `ds rut`",
            "CREATE PROCEDURE `ds rut`.`mi proc`(IN a INT, INOUT b INT, OUT c VARCHAR(20)) COMMENT 'x' BEGIN SET b = COALESCE(b, 5) + 1; SET c = 'ñ;'; SELECT a AS a; END",
            "CREATE FUNCTION `ds rut`.doble(n DECIMAL(10,2)) RETURNS DECIMAL(10,2) DETERMINISTIC RETURN n * 2",
        ] {
            run(&m, sql).await;
        }
        let p = find(&m, "ds rut", "mi proc", "").await;
        let f = find(&m, "ds rut", "doble", "").await;
        assert_eq!((p.kind.as_str(), f.kind.as_str()), ("PROCEDURE", "FUNCTION"));

        let code = m.routine_script("c", "r", p.clone(), Script::Code).await.unwrap();
        run(&m, "DROP PROCEDURE `ds rut`.`mi proc`").await;
        run(&m, &create(&code)).await;
        assert_eq!(m.routine_script("c", "r", p.clone(), Script::Code).await.unwrap(), code);

        let call = m.routine_script("c", "r", p.clone(), Script::Call).await.unwrap();
        assert!(call.contains("NULL /* a int */"), "{call}");
        let mut last = Vec::new();
        for sql in call.lines() {
            last = run(&m, sql).await;
        }
        assert_eq!(last, [[json!(6), json!("ñ;")]]);
        let call = m.routine_script("c", "r", f, Script::Call).await.unwrap();
        assert_eq!(run(&m, &call.replace("NULL", "2.5")).await, [[json!("5.00")]]);
        run(&m, "DROP PROCEDURE `ds rut`.`mi proc`").await;
        assert!(m.routine_script("c", "r", p, Script::Code).await.is_err());
        run(&m, "DROP DATABASE `ds rut`").await;
    }

    #[tokio::test]
    #[ignore]
    async fn postgres_real_rutinas() {
        let m = DatabaseManager::new();
        m.connect(serde_json::from_value(server("DATASYBIL_TEST_PG", "postgres")).unwrap()).await.unwrap();
        for sql in [
            "DROP SCHEMA IF EXISTS \"ds Rut\" CASCADE",
            "CREATE SCHEMA \"ds Rut\"",
            "CREATE EXTENSION IF NOT EXISTS citext SCHEMA \"ds Rut\"",
            "CREATE FUNCTION \"ds Rut\".\"Suma\"(a int, b int DEFAULT 2, OUT total int, OUT t text) LANGUAGE plpgsql AS $x$ BEGIN total := coalesce(a, 1) + b; t := 'ñ;'; END $x$",
            "CREATE FUNCTION \"ds Rut\".\"Suma\"(a text) RETURNS SETOF text LANGUAGE sql AS 'SELECT coalesce(a, ''nada'')'",
            "CREATE FUNCTION \"ds Rut\".varios(sep text, VARIADIC v int[]) RETURNS int LANGUAGE sql AS 'SELECT cardinality(v)'",
            "CREATE FUNCTION \"ds Rut\".disparo() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
            "CREATE PROCEDURE \"ds Rut\".proc(IN a int, INOUT b int, IN c text DEFAULT 'x') LANGUAGE plpgsql AS 'BEGIN b := coalesce(b, 5) + 1; END'",
        ] {
            run(&m, sql).await;
        }
        let version = run(&m, "SELECT current_setting('server_version_num')").await[0][0].as_str().unwrap().parse::<i32>().unwrap();
        let meta = m.get_schema_metadata("c").await.unwrap();
        let schema = meta.schemas.iter().find(|s| s.name == "ds Rut").unwrap();
        // Las de citext no aparecen.
        assert_eq!(schema.routines.len(), 5, "{:?}", schema.routines);

        let sum = find(&m, "ds Rut", "Suma", "a integer, b integer, OUT total integer, OUT t text").await;
        let code = m.routine_script("c", "r", sum.clone(), Script::Code).await.unwrap();
        assert!(code.starts_with("CREATE OR REPLACE FUNCTION \"ds Rut\".\"Suma\""));
        run(&m, &code).await;
        assert_eq!(m.routine_script("c", "r", sum.clone(), Script::Code).await.unwrap(), code);
        let call = m.routine_script("c", "r", sum, Script::Call).await.unwrap();
        assert!(call.starts_with("-- Opcionales, con valor por defecto: b integer\n"), "{call}");
        assert_eq!(run(&m, &call).await, [[json!(3), json!("ñ;")]]);

        let call = m.routine_script("c", "r", find(&m, "ds Rut", "Suma", "a text").await, Script::Call).await.unwrap();
        assert_eq!(run(&m, &call).await, [[json!("nada")]]);
        let call = m.routine_script("c", "r", find(&m, "ds Rut", "varios", "sep text, VARIADIC v integer[]").await, Script::Call).await.unwrap();
        run(&m, &call).await;
        let e = m.routine_script("c", "r", find(&m, "ds Rut", "disparo", "").await, Script::Call).await.unwrap_err();
        assert!(e.contains("trigger"), "{e}");
        let proc = schema.routines.iter().find(|r| r.name == "proc").unwrap();
        let proc = find(&m, "ds Rut", "proc", &proc.arguments).await;
        let call = m.routine_script("c", "r", proc, Script::Call).await.unwrap();
        assert_eq!(run(&m, &call).await, [[json!(6)]], "{call}");
        if version >= 140000 {
            run(&m, "CREATE PROCEDURE \"ds Rut\".con_out(a int, OUT z int, b int DEFAULT 1) LANGUAGE plpgsql AS 'BEGIN z := 9; END'").await;
            let r = m.get_schema_metadata("c").await.unwrap();
            let r = r.schemas.iter().find(|s| s.name == "ds Rut").unwrap().routines.iter().find(|r| r.name == "con_out").unwrap().arguments.clone();
            let call = m.routine_script("c", "r", find(&m, "ds Rut", "con_out", &r).await, Script::Call).await.unwrap();
            assert!(call.contains("Opcionales") && call.contains("b integer"), "{call}");
            assert_eq!(run(&m, &call).await, [[json!(9)]], "{call}");
        }
        run(&m, "DROP SCHEMA \"ds Rut\" CASCADE").await;
    }
}
