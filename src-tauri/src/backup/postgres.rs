//! Exporta un esquema de PostgreSQL leyendo el catálogo: no hace falta tener
//! `pg_dump`. Con `search_path` puesto en ese esquema, el servidor escribe sus
//! nombres sin prefijo y el respaldo se puede restaurar en cualquier otro.

use super::*;
use sqlx::postgres::PgConnection;
use std::collections::{HashMap, HashSet};

fn rows<'a>(
    conn: &'a mut PgConnection,
    sql: &'a str,
) -> BoxFuture<'a, Result<Vec<TextRow>, sqlx::Error>> {
    Box::pin(async move {
        let rows = conn.fetch_all(sqlx::raw_sql(sql)).await?;
        rows.iter()
            .map(|row| (0..row.len()).map(|i| row.try_get_unchecked::<Option<String>, _>(i)).collect())
            .collect()
    })
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

fn is_true(row: &TextRow, index: usize) -> bool {
    matches!(cell(row, index).as_str(), "t" | "true")
}

/// Objetos que instaló una extensión: vuelven con ella.
fn not_extension(class: &str, oid: &str) -> String {
    format!("NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = '{class}'::regclass AND e.objid = {oid} AND e.deptype = 'e')")
}

/// A qué objeto del respaldo pertenece cada pieza del catálogo: `r` relación,
/// `t` tipo, `f` rutina.
fn owners(ns: &str) -> String {
    format!(
        "types AS (
            SELECT t.oid, CASE WHEN t.typrelid <> 0 AND c.relkind <> 'c' THEN 'r' || t.typrelid ELSE 't' || t.oid END AS node
            FROM pg_type t LEFT JOIN pg_class c ON c.oid = t.typrelid WHERE t.typnamespace = {ns}
        ), own AS (
            SELECT 'pg_class'::regclass::oid AS cls, c.oid AS obj, CASE WHEN c.relkind = 'c' THEN 't' || c.reltype ELSE 'r' || c.oid END AS node
            FROM pg_class c WHERE c.relnamespace = {ns} AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f', 'c')
            UNION ALL SELECT 'pg_type'::regclass, t.oid, coalesce(e.node, m.node, s.node)
            FROM types s JOIN pg_type t ON t.oid = s.oid
            LEFT JOIN pg_type el ON el.typarray = t.oid LEFT JOIN types e ON e.oid = el.oid
            LEFT JOIN pg_range r ON (to_jsonb(r) ->> 'rngmultitypid')::oid = t.oid LEFT JOIN types m ON m.oid = r.rngtypid
            UNION ALL SELECT 'pg_proc'::regclass, p.oid, 'f' || p.oid FROM pg_proc p WHERE p.pronamespace = {ns}
            UNION ALL SELECT 'pg_rewrite'::regclass, w.oid, 'r' || w.ev_class FROM pg_rewrite w JOIN pg_class c ON c.oid = w.ev_class WHERE c.relnamespace = {ns} AND w.rulename = '_RETURN'
            UNION ALL SELECT 'pg_attrdef'::regclass, d.oid, 'r' || d.adrelid FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid JOIN pg_attribute a ON a.attrelid = d.adrelid AND a.attnum = d.adnum WHERE c.relnamespace = {ns} AND a.attgenerated <> ''
            UNION ALL SELECT 'pg_constraint'::regclass, k.oid, 't' || k.contypid FROM pg_constraint k WHERE k.connamespace = {ns} AND k.contypid <> 0
        )"
    )
}

struct Node {
    key: String,
    /// `relkind`, o `e`num, `d`ominio, `c`ompuesto, `g` rango, `f`unción.
    kind: String,
    /// Nombre ya entre comillas si hace falta; las rutinas, con argumentos.
    name: String,
    plain: String,
}

impl Node {
    fn oid(&self) -> &str {
        &self.key[1..]
    }

    fn is_view(&self) -> bool {
        self.key.starts_with('r') && matches!(self.kind.as_str(), "v" | "m")
    }

    fn is_table(&self) -> bool {
        self.key.starts_with('r') && matches!(self.kind.as_str(), "r" | "p")
    }
}

/// Orden en que cada objeto aparece después de los que usa. El segundo valor
/// son los que forman un ciclo.
fn sorted(nodes: &[Node], uses: &HashMap<String, Vec<String>>) -> (Vec<usize>, Vec<usize>) {
    let index: HashMap<&str, usize> = nodes.iter().enumerate().map(|(i, n)| (n.key.as_str(), i)).collect();
    let (mut order, mut cycles) = (Vec::new(), Vec::new());
    // 0 sin ver, 1 en curso, 2 listo.
    let mut state = vec![0u8; nodes.len()];
    for start in 0..nodes.len() {
        let mut stack = vec![(start, 0)];
        while let Some((node, next)) = stack.pop() {
            if next == 0 {
                if state[node] != 0 {
                    continue;
                }
                state[node] = 1;
            }
            let needed = uses.get(&nodes[node].key).map_or(&[][..], Vec::as_slice);
            match needed.get(next) {
                Some(key) => {
                    stack.push((node, next + 1));
                    if let Some(&i) = index.get(key.as_str()) {
                        match state[i] {
                            0 => stack.push((i, 0)),
                            1 => cycles.push(i),
                            _ => {}
                        }
                    }
                }
                None => {
                    state[node] = 2;
                    order.push(node);
                }
            }
        }
    }
    (order, cycles)
}

/// Rutina con nombre sin esquema y sin `OR REPLACE`.
fn routine_sql(definition: &str, schema: &str) -> String {
    for kind in ["FUNCTION", "PROCEDURE"] {
        if let Some(rest) = definition.strip_prefix(&format!("CREATE OR REPLACE {kind} ")) {
            return format!("CREATE {kind} {}", rest.strip_prefix(&format!("{schema}.")).unwrap_or(rest));
        }
    }
    definition.to_string()
}

fn array(items: &[&str]) -> String {
    let list: Vec<String> = items.iter().map(|i| literal(i)).collect();
    format!("ARRAY[{}]::text[]", list.join(", "))
}

/// Marca que `inspect_sql` reconoce para avisar de cuántos objetos se borran.
pub(super) const REPLACE_MARK: &str = "datasybil-reemplaza:";

/// Borra lo que se va a volver a crear, sin CASCADE: si algo ajeno al respaldo
/// lo usa, falla en vez de llevárselo por delante.
fn replace_block(relations: &[&str], routines: &[&str], types: &[&str]) -> String {
    let body = format!(
        "-- {REPLACE_MARK} {}
DECLARE
  ns oid := (SELECT oid FROM pg_namespace WHERE nspname = current_schema());
  rels text[] := {};
  routs text[] := {};
  typs text[] := {};
  item record;
  moved boolean;
  pending text;
BEGIN
  -- Primero, lo que ata unas piezas con otras dentro de las propias tablas.
  FOR item IN
    WITH rel AS (SELECT c.oid, c.relname, format('%I.%I', current_schema(), c.relname) AS name FROM pg_class c WHERE c.relnamespace = ns AND c.relname = ANY (rels) AND c.relkind IN ('r', 'p', 'v', 'm', 'f'))
    SELECT format('DROP TRIGGER %I ON %s', t.tgname, rel.name) AS sql FROM pg_trigger t JOIN rel ON rel.oid = t.tgrelid WHERE NOT t.tgisinternal AND coalesce(to_jsonb(t) ->> 'tgparentid', '0') = '0'
    UNION ALL SELECT format('DROP POLICY %I ON %s', p.polname, rel.name) FROM pg_policy p JOIN rel ON rel.oid = p.polrelid
    UNION ALL SELECT format('DROP RULE %I ON %s', w.rulename, rel.name) FROM pg_rewrite w JOIN rel ON rel.oid = w.ev_class WHERE w.rulename <> '_RETURN'
    UNION ALL SELECT format('ALTER TABLE %s DROP CONSTRAINT %I', rel.name, k.conname) FROM pg_constraint k JOIN rel ON rel.oid = k.conrelid
      WHERE k.conparentid = 0 AND k.coninhcount = 0 AND (k.contype = 'c' OR k.contype = 'f' AND k.confrelid IN (SELECT oid FROM rel))
    UNION ALL SELECT format('ALTER TABLE ONLY %s ALTER COLUMN %I DROP DEFAULT', rel.name, a.attname) FROM pg_attribute a JOIN rel ON rel.oid = a.attrelid WHERE a.atthasdef AND a.attgenerated = '' AND NOT a.attisdropped
    UNION ALL SELECT format('DROP INDEX %I.%I', current_schema(), c.relname) FROM pg_index i JOIN rel ON rel.oid = i.indrelid JOIN pg_class c ON c.oid = i.indexrelid
      WHERE (i.indexprs IS NOT NULL OR i.indpred IS NOT NULL) AND NOT c.relispartition AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid)
  LOOP
    EXECUTE item.sql;
  END LOOP;
  -- Después, cada objeto cuando ya nadie lo use.
  LOOP
    moved := false;
    pending := NULL;
    FOR item IN
      SELECT format('DROP %s %I.%I', CASE c.relkind WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW' WHEN 'S' THEN 'SEQUENCE' WHEN 'f' THEN 'FOREIGN TABLE' ELSE 'TABLE' END, current_schema(), c.relname) AS sql
      FROM pg_class c WHERE c.relnamespace = ns AND c.relname = ANY (rels) AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'f')
      UNION ALL SELECT format('DROP ROUTINE %I.%I(%s)', current_schema(), p.proname, pg_get_function_identity_arguments(p.oid))
      FROM pg_proc p WHERE p.pronamespace = ns AND format('%I(%s)', p.proname, pg_get_function_identity_arguments(p.oid)) = ANY (routs)
      UNION ALL SELECT format('DROP TYPE %I.%I', current_schema(), t.typname)
      FROM pg_type t LEFT JOIN pg_class c ON c.oid = t.typrelid WHERE t.typnamespace = ns AND t.typname = ANY (typs) AND (t.typtype IN ('e', 'd', 'r') OR c.relkind = 'c')
    LOOP
      BEGIN
        EXECUTE item.sql;
        moved := true;
      EXCEPTION
        WHEN dependent_objects_still_exist THEN
          GET STACKED DIAGNOSTICS pending = PG_EXCEPTION_DETAIL;
          pending := item.sql || ': ' || pending;
        WHEN undefined_table OR undefined_object OR undefined_function THEN
          moved := true;
      END;
    END LOOP;
    EXIT WHEN pending IS NULL;
    IF NOT moved THEN
      RAISE EXCEPTION 'No se puede reemplazar: algo que no está en el respaldo lo usa. %', pending;
    END IF;
  END LOOP;
END
",
        relations.len() + routines.len() + types.len(),
        array(relations),
        array(routines),
        array(types)
    );
    let mut tag = "datasybil".to_string();
    while body.contains(&format!("${tag}$")) {
        tag.push('_');
    }
    format!("DO ${tag}$\n{body}${tag}$;\n")
}

struct Export<'a> {
    conn: &'a mut PgConnection,
    out: &'a mut Output,
    cancelled: &'a AtomicBool,
    ns: String,
    /// Esquema entre comillas si hace falta.
    schema: String,
    data: bool,
}

impl Export<'_> {
    async fn rows(&mut self, sql: &str) -> Result<Vec<TextRow>, Failure> {
        check(self.cancelled)?;
        Ok(rows(self.conn, sql).await?)
    }

    /// Escribe la primera columna de cada fila como sentencia.
    async fn statements(&mut self, title: &str, sql: &str) -> Result<u64, Failure> {
        let found = self.rows(sql).await?;
        if !found.is_empty() && !title.is_empty() {
            self.out.write(&format!("\n-- {title}\n")).await?;
        }
        for row in &found {
            self.out.write(&with_semicolon(&cell(row, 0))).await?;
        }
        Ok(found.len() as u64)
    }

    fn note(&mut self, title: &str, names: Vec<String>) {
        if !names.is_empty() {
            self.out.summary.notes.push(format!("{title}: {}.", names.join(", ")));
        }
    }

    async fn names(&mut self, sql: &str) -> Result<Vec<String>, Failure> {
        Ok(self.rows(sql).await?.iter().map(|r| cell(r, 0)).collect())
    }

    async fn nodes(&mut self) -> Result<Vec<Node>, Failure> {
        let ns = self.ns.clone();
        let sql = format!(
            "SELECT * FROM (
                SELECT 'r' || c.oid AS key, c.relkind::text AS kind, quote_ident(c.relname) AS name, c.relname::text AS plain, CASE c.relkind WHEN 'S' THEN 1 ELSE 3 END AS rank
                FROM pg_class c WHERE c.relnamespace = {ns} AND c.relkind IN ('r', 'p', 'v', 'm', 'S') AND {}
                  AND NOT EXISTS (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_class'::regclass AND i.objid = c.oid AND i.refclassid = 'pg_class'::regclass AND i.deptype = 'i' AND c.relkind = 'S')
                UNION ALL SELECT 't' || t.oid, CASE t.typtype WHEN 'r' THEN 'g' ELSE t.typtype::text END, quote_ident(t.typname), t.typname::text, 0
                FROM pg_type t LEFT JOIN pg_class c ON c.oid = t.typrelid WHERE t.typnamespace = {ns} AND (t.typtype IN ('e', 'd', 'r') OR c.relkind = 'c') AND {}
                UNION ALL SELECT 'f' || p.oid, 'f', format('%I(%s)', p.proname, pg_get_function_identity_arguments(p.oid)), p.proname::text, 2
                FROM pg_proc p WHERE p.pronamespace = {ns} AND p.prokind <> 'a' AND {}
                  AND NOT EXISTS (SELECT 1 FROM pg_depend i WHERE i.classid = 'pg_proc'::regclass AND i.objid = p.oid AND i.deptype = 'i')
            ) x ORDER BY rank, plain COLLATE \"C\", name COLLATE \"C\"",
            not_extension("pg_class", "c.oid"),
            not_extension("pg_type", "t.oid"),
            not_extension("pg_proc", "p.oid"),
        );
        Ok(self
            .rows(&sql)
            .await?
            .iter()
            .map(|r| Node { key: cell(r, 0), kind: cell(r, 1), name: cell(r, 2), plain: cell(r, 3) })
            .collect())
    }

    /// Lo que este respaldo no sabe escribir: se avisa, y si algo lo necesita
    /// no se hace un respaldo que después no se podría restaurar.
    async fn unsupported(&mut self) -> Result<(), Failure> {
        let ns = self.ns.clone();
        let mut parts = vec![
            format!("SELECT 'pg_proc'::regclass::oid AS cls, oid AS obj FROM pg_proc WHERE pronamespace = {ns} AND prokind = 'a'"),
            format!("SELECT 'pg_class'::regclass, oid FROM pg_class WHERE relnamespace = {ns} AND relkind = 'f'"),
            format!("SELECT 'pg_type'::regclass, t.oid FROM pg_type t WHERE t.typnamespace = {ns} AND (t.typtype = 'b' AND NOT EXISTS (SELECT 1 FROM pg_type e WHERE e.typarray = t.oid) OR EXISTS (SELECT 1 FROM pg_range r WHERE r.rngtypid = t.oid AND r.rngcanonical <> 0))"),
        ];
        for (class, column) in [
            ("pg_operator", "oprnamespace"),
            ("pg_opclass", "opcnamespace"),
            ("pg_opfamily", "opfnamespace"),
            ("pg_collation", "collnamespace"),
            ("pg_conversion", "connamespace"),
            ("pg_ts_config", "cfgnamespace"),
            ("pg_ts_dict", "dictnamespace"),
            ("pg_ts_parser", "prsnamespace"),
            ("pg_ts_template", "tmplnamespace"),
        ] {
            parts.push(format!("SELECT '{class}'::regclass, oid FROM {class} WHERE {column} = {ns}"));
        }
        let with = format!(
            "WITH bad AS (SELECT * FROM ({}) b WHERE NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = b.cls AND e.objid = b.obj AND e.deptype = 'e'))",
            parts.join(" UNION ALL ")
        );
        let used = self
            .names(&format!(
                "{with} SELECT DISTINCT pg_describe_object(d.classid, d.objid, 0) || ' usa ' || pg_describe_object(d.refclassid, d.refobjid, 0)
                 FROM pg_depend d JOIN bad ON bad.cls = d.refclassid AND bad.obj = d.refobjid
                 WHERE d.deptype IN ('n', 'a') AND NOT EXISTS (SELECT 1 FROM bad x WHERE x.cls = d.classid AND x.obj = d.objid)
                   AND d.classid NOT IN ('pg_amop'::regclass, 'pg_amproc'::regclass, 'pg_cast'::regclass) ORDER BY 1 LIMIT 10"
            ))
            .await?;
        if !used.is_empty() {
            return Err(format!(
                "Este esquema usa objetos que DataSybil todavía no sabe respaldar, y sin ellos no se podría restaurar: {}. Usa pg_dump.",
                used.join("; ")
            )
            .into());
        }
        let left = self.names(&format!("{with} SELECT pg_describe_object(cls, obj, 0) FROM bad ORDER BY 1")).await?;
        self.note("No se incluyeron", left);
        Ok(())
    }

    async fn write_type(&mut self, node: &Node) -> Result<(), Failure> {
        let (oid, name) = (node.oid(), &node.name);
        let sql = match node.kind.as_str() {
            "e" => format!("SELECT format('CREATE TYPE %s AS ENUM (%s)', {n}, (SELECT coalesce(string_agg(quote_literal(enumlabel), ', ' ORDER BY enumsortorder), '') FROM pg_enum WHERE enumtypid = {oid}))", n = literal(name)),
            "d" => format!(
                "SELECT format('CREATE DOMAIN %s AS %s', {n}, format_type(t.typbasetype, t.typtypmod)) || {collation}
                   || coalesce(' DEFAULT ' || pg_get_expr(t.typdefaultbin, 0), '') || CASE WHEN t.typnotnull THEN ' NOT NULL' ELSE '' END
                 FROM pg_type t JOIN pg_type b ON b.oid = t.typbasetype WHERE t.oid = {oid}
                 UNION ALL SELECT s FROM (SELECT format('ALTER DOMAIN %s ADD CONSTRAINT %I %s', {n}, conname, pg_get_constraintdef(oid)) AS s FROM pg_constraint WHERE contypid = {oid} AND contype = 'c' ORDER BY conname) k",
                n = literal(name),
                collation = collation("t.typcollation", "b.typcollation")
            ),
            "c" => format!(
                "SELECT format('CREATE TYPE %s AS (%s)', {n}, coalesce(string_agg(format('%I %s', a.attname, format_type(a.atttypid, a.atttypmod)) || {collation}, ', ' ORDER BY a.attnum), ''))
                 FROM pg_type c LEFT JOIN pg_attribute a ON a.attrelid = c.typrelid AND a.attnum > 0 AND NOT a.attisdropped LEFT JOIN pg_type t ON t.oid = a.atttypid WHERE c.oid = {oid}",
                n = literal(name),
                collation = collation("a.attcollation", "t.typcollation")
            ),
            _ => format!(
                "SELECT format('CREATE TYPE %s AS RANGE (SUBTYPE = %s', {n}, format_type(r.rngsubtype, NULL))
                   || CASE WHEN o.opcdefault THEN '' ELSE (SELECT format(', SUBTYPE_OPCLASS = %I.%I', nspname, o.opcname) FROM pg_namespace WHERE oid = o.opcnamespace) END
                   || CASE WHEN r.rngcollation = 0 OR r.rngcollation = t.typcollation THEN '' ELSE (SELECT format(', COLLATION = %I.%I', n.nspname, c.collname) FROM pg_collation c JOIN pg_namespace n ON n.oid = c.collnamespace WHERE c.oid = r.rngcollation) END
                   || CASE WHEN r.rngsubdiff = 0 THEN '' ELSE ', SUBTYPE_DIFF = ' || r.rngsubdiff::regproc END
                   || coalesce((SELECT format(', MULTIRANGE_TYPE_NAME = %I', typname) FROM pg_type WHERE oid = (to_jsonb(r) ->> 'rngmultitypid')::oid), '') || ')'
                 FROM pg_range r JOIN pg_opclass o ON o.oid = r.rngsubopc JOIN pg_type t ON t.oid = r.rngsubtype WHERE r.rngtypid = {oid}",
                n = literal(name)
            ),
        };
        self.statements("", &sql).await?;
        Ok(())
    }

    async fn write_table(&mut self, node: &Node) -> Result<(), Failure> {
        let (oid, name) = (node.oid(), &node.name);
        let info = self
            .rows(&format!(
                "SELECT c.relpersistence = 'u', c.relispartition,
                    (SELECT string_agg(format('%I=%L', split_part(o, '=', 1), substr(o, strpos(o, '=') + 1)), ', ') FROM unnest(c.reloptions) o),
                    pg_get_partkeydef(c.oid), pg_get_expr(c.relpartbound, c.oid),
                    (SELECT string_agg(i.inhparent::regclass::text, ', ' ORDER BY i.inhseqno) FROM pg_inherits i WHERE i.inhrelid = c.oid),
                    (SELECT bool_and(p.relnamespace = c.relnamespace) FROM pg_inherits i JOIN pg_class p ON p.oid = i.inhparent WHERE i.inhrelid = c.oid)
                 FROM pg_class c WHERE c.oid = {oid}"
            ))
            .await?
            .remove(0);
        let is_partition = is_true(&info, 1);
        let parents = cell(&info, 5);
        let inherits = !parents.is_empty() && !is_partition;
        let columns = self
            .rows(&format!(
                "SELECT format('%I %s', a.attname, format_type(a.atttypid, a.atttypmod)) || {}
                    || CASE a.attgenerated WHEN '' THEN '' WHEN 's' THEN format(' GENERATED ALWAYS AS (%s) STORED', pg_get_expr(d.adbin, d.adrelid)) ELSE format(' GENERATED ALWAYS AS (%s)', pg_get_expr(d.adbin, d.adrelid)) END
                    || CASE WHEN NOT a.attnotnull OR k.convalidated IS FALSE THEN '' ELSE coalesce(' CONSTRAINT ' || quote_ident(nullif(k.conname, r.relname || '_' || a.attname || '_not_null')), '') || ' NOT NULL' || CASE WHEN k.connoinherit THEN ' NO INHERIT' ELSE '' END END
                    || coalesce((SELECT format(' GENERATED %s AS IDENTITY (SEQUENCE NAME %I %s)', CASE a.attidentity WHEN 'a' THEN 'ALWAYS' ELSE 'BY DEFAULT' END, sc.relname, {})
                        FROM pg_depend i JOIN pg_class sc ON sc.oid = i.objid JOIN pg_sequence s ON s.seqrelid = sc.oid
                        WHERE a.attidentity <> '' AND NOT {is_partition} AND i.classid = 'pg_class'::regclass AND i.refclassid = 'pg_class'::regclass AND i.refobjid = a.attrelid AND i.refobjsubid = a.attnum AND i.deptype = 'i'), ''),
                    a.attislocal, a.attnotnull AND k.convalidated IS NOT FALSE AND k.conislocal IS NOT FALSE, quote_ident(a.attname),
                    CASE WHEN a.attstorage <> t.typstorage THEN CASE a.attstorage WHEN 'p' THEN 'PLAIN' WHEN 'e' THEN 'EXTERNAL' WHEN 'm' THEN 'MAIN' ELSE 'EXTENDED' END END
                 FROM pg_attribute a JOIN pg_type t ON t.oid = a.atttypid LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
                 JOIN pg_class r ON r.oid = a.attrelid
                 -- Desde PostgreSQL 18, NOT NULL es una restricción con nombre.
                 LEFT JOIN pg_constraint k ON k.conrelid = a.attrelid AND k.contype = 'n' AND k.conkey = ARRAY[a.attnum]
                 WHERE a.attrelid = {oid} AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
                collation("a.attcollation", "t.typcollation"),
                SEQUENCE_OPTIONS
            ))
            .await?;
        let list: Vec<String> = columns
            .iter()
            .filter(|c| !inherits || is_true(c, 1))
            .map(|c| format!("\n  {}", cell(c, 0)))
            .collect();
        let mut sql = format!(
            "CREATE {}TABLE {name} ({}\n)",
            if is_true(&info, 0) { "UNLOGGED " } else { "" },
            list.join(",")
        );
        if inherits {
            sql.push_str(&format!(" INHERITS ({parents})"));
        }
        if node.kind == "p" {
            sql.push_str(&format!(" PARTITION BY {}", cell(&info, 3)));
        }
        if !cell(&info, 2).is_empty() {
            sql.push_str(&format!(" WITH ({})", cell(&info, 2)));
        }
        sql.push_str(";\n");
        for c in &columns {
            let column = cell(c, 3);
            if inherits && !is_true(c, 1) && is_true(c, 2) {
                sql.push_str(&format!("ALTER TABLE ONLY {name} ALTER COLUMN {column} SET NOT NULL;\n"));
            }
            if !cell(c, 4).is_empty() {
                sql.push_str(&format!("ALTER TABLE ONLY {name} ALTER COLUMN {column} SET STORAGE {};\n", cell(c, 4)));
            }
        }
        if is_partition {
            if is_true(&info, 6) {
                sql.push_str(&format!("ALTER TABLE ONLY {parents} ATTACH PARTITION {name} {};\n", cell(&info, 4)));
            } else {
                self.note("Quedará como tabla suelta, porque es una partición de otra que está en otro esquema", vec![node.plain.clone()]);
            }
        }
        self.out.write(&sql).await
    }

    async fn write_node(&mut self, node: &Node) -> Result<(), Failure> {
        let oid = node.oid().to_string();
        if node.key.starts_with('t') {
            return self.write_type(node).await;
        }
        if node.key.starts_with('f') {
            let definition = self.rows(&format!("SELECT pg_get_functiondef({oid})")).await?;
            let sql = routine_sql(&cell(&definition[0], 0), &self.schema);
            self.out.summary.routines += 1;
            return self.out.write(&format!("\n{}", with_semicolon(&sql))).await;
        }
        match node.kind.as_str() {
            "S" => {
                self.statements("", &format!("SELECT format('CREATE SEQUENCE %s AS %s %s', {}, format_type(s.seqtypid, NULL), {SEQUENCE_OPTIONS}) FROM pg_sequence s WHERE s.seqrelid = {oid}", literal(&node.name))).await?;
            }
            "v" | "m" => {
                let row = self
                    .rows(&format!(
                        "SELECT pg_get_viewdef(c.oid), (SELECT string_agg(format('%I=%L', split_part(o, '=', 1), substr(o, strpos(o, '=') + 1)), ', ') FROM unnest(c.reloptions) o) FROM pg_class c WHERE c.oid = {oid}"
                    ))
                    .await?
                    .remove(0);
                let options = match cell(&row, 1) {
                    o if o.is_empty() => o,
                    o => format!(" WITH ({o})"),
                };
                let body = cell(&row, 0);
                let body = body.trim_end().trim_end_matches(';');
                let sql = if node.kind == "v" {
                    format!("CREATE VIEW {}{options} AS\n{body};\n", node.name)
                } else {
                    format!("CREATE MATERIALIZED VIEW {}{options} AS\n{body}\nWITH NO DATA;\n", node.name)
                };
                self.out.write(&format!("\n{sql}")).await?;
                self.out.summary.views += 1;
            }
            _ => {
                self.out.write(&format!("\n-- Tabla {}\n", node.plain.replace(['\n', '\r'], " "))).await?;
                self.write_table(node).await?;
            }
        }
        Ok(())
    }

    async fn write_data(&mut self, node: &Node) -> Result<(), Failure> {
        let columns = self
            .names(&format!("SELECT quote_ident(attname) FROM pg_attribute WHERE attrelid = {} AND attnum > 0 AND NOT attisdropped AND attgenerated = '' ORDER BY attnum", node.oid()))
            .await?;
        let target = if columns.is_empty() { node.name.clone() } else { format!("{} ({})", node.name, columns.join(", ")) };
        let mut stream = self.conn.copy_out_raw(&format!("COPY {target} TO STDOUT")).await?;
        let mut started = false;
        while let Some(chunk) = stream.try_next().await? {
            check(self.cancelled)?;
            if !started {
                self.out.write(&format!("\nCOPY {target} FROM stdin;\n")).await?;
                started = true;
            }
            self.out.file.write_all(&chunk).await?;
            self.out.summary.rows += chunk.iter().filter(|b| **b == b'\n').count() as u64;
            self.out.report(false);
        }
        if started {
            self.out.write("\\.\n").await?;
        }
        Ok(())
    }

    /// Restricciones de las tablas del esquema, ya como sentencias.
    fn constraints(&self, kinds: &str, filter: &str) -> String {
        format!(
            "SELECT format('ALTER TABLE %s%I ADD CONSTRAINT %I %s', CASE WHEN k.contype IN ('p', 'u', 'x') OR k.contype = 'f' AND c.relkind = 'r' THEN 'ONLY ' ELSE '' END, c.relname, k.conname, pg_get_constraintdef(k.oid))
             FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid
             WHERE c.relnamespace = {} AND c.relkind IN ('r', 'p') AND k.contype IN ({kinds}) AND {filter} AND {}
             ORDER BY k.coninhcount, c.relname COLLATE \"C\", k.conname COLLATE \"C\"",
            self.ns,
            not_extension("pg_class", "c.oid")
        )
    }
}

const SEQUENCE_OPTIONS: &str = "format('START WITH %s INCREMENT BY %s MINVALUE %s MAXVALUE %s CACHE %s%s', s.seqstart, s.seqincrement, s.seqmin, s.seqmax, s.seqcache, CASE WHEN s.seqcycle THEN ' CYCLE' ELSE '' END)";

/// ` COLLATE x` si no es la propia del tipo.
fn collation(actual: &str, usual: &str) -> String {
    format!("CASE WHEN {actual} = 0 OR {actual} = {usual} THEN '' ELSE (SELECT format(' COLLATE %I.%I', cn.nspname, co.collname) FROM pg_collation co JOIN pg_namespace cn ON cn.oid = co.collnamespace WHERE co.oid = {actual}) END")
}

pub(super) async fn export(
    conn: &mut PgConnection,
    out: &mut Output,
    cancelled: &AtomicBool,
    schema: &str,
    options: &ExportOptions,
) -> Result<(), Failure> {
    // Una sola foto de los datos aunque otros sigan escribiendo.
    for sql in [
        "BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY",
        &format!("SET LOCAL search_path TO {}", double_quoted(schema)),
        "SET LOCAL DateStyle = 'ISO, YMD'",
        "SET LOCAL IntervalStyle = 'postgres'",
        "SET LOCAL extra_float_digits = 3",
        "SET LOCAL bytea_output = 'hex'",
        "SET LOCAL statement_timeout = 0",
        "SET LOCAL quote_all_identifiers = off",
        // Falla, en vez de callar, si las políticas ocultan filas al usuario.
        "SET LOCAL row_security = off",
    ] {
        rows(conn, sql).await?;
    }
    let server = rows(conn, "SELECT current_setting('server_version'), current_setting('server_version_num')::int >= 120000, current_database()").await?.remove(0);
    if !is_true(&server, 1) {
        return Err(format!("Exportar necesita PostgreSQL 12 o posterior; este servidor es {}.", cell(&server, 0)).into());
    }
    let found = rows(conn, &format!("SELECT oid::text, quote_ident(nspname) FROM pg_namespace WHERE nspname = {}", literal(schema))).await?;
    let Some(found) = found.first() else {
        return Err(format!("No existe el esquema {schema}.").into());
    };
    let (ns, quoted) = (cell(found, 0), cell(found, 1));
    let mut x = Export { conn, out, cancelled, ns: ns.clone(), schema: quoted.clone(), data: options.data };

    let nodes = x.nodes().await?;
    // Nadie podrá cambiar las tablas mientras se leen.
    let tables: Vec<&Node> = nodes.iter().filter(|n| n.is_table()).collect();
    for group in tables.chunks(200) {
        let list: Vec<&str> = group.iter().map(|t| t.name.as_str()).collect();
        x.rows(&format!("LOCK TABLE ONLY {} IN ACCESS SHARE MODE", list.join(", ONLY "))).await?;
    }
    x.unsupported().await?;

    let mut uses: HashMap<String, Vec<String>> = HashMap::new();
    for row in x
        .rows(&format!(
            "WITH {} SELECT DISTINCT a.node, b.node FROM pg_depend d JOIN own a ON a.cls = d.classid AND a.obj = d.objid JOIN own b ON b.cls = d.refclassid AND b.obj = d.refobjid
             WHERE a.node <> b.node AND NOT EXISTS (SELECT 1 FROM pg_class s WHERE 'r' || s.oid = a.node AND s.relkind = 'S') ORDER BY 1, 2",
            owners(&ns)
        ))
        .await?
    {
        uses.entry(cell(&row, 0)).or_default().push(cell(&row, 1));
    }
    let (order, cycles) = sorted(&nodes, &uses);
    x.note(
        "Estos objetos se usan entre sí en círculo y puede que haya que restaurarlos a mano",
        cycles.iter().map(|i| nodes[*i].plain.clone()).collect(),
    );
    // Las vistas van después de los datos y las claves primarias (un GROUP BY
    // puede necesitarlas), y con ellas todo lo que las use.
    let mut late: HashSet<&str> = HashSet::new();
    for i in &order {
        let node = &nodes[*i];
        if node.is_view() || uses.get(&node.key).is_some_and(|u| u.iter().any(|k| late.contains(k.as_str()))) {
            if node.is_table() {
                return Err(format!("La tabla {} depende de una vista y DataSybil todavía no sabe respaldar ese caso. Usa pg_dump.", node.plain).into());
            }
            late.insert(&node.key);
        }
    }

    x.out.progress.total = tables.len() as u64;
    let header = format!(
        "-- Respaldo de DataSybil\n-- Base: {}\n-- Esquema: {}\n-- Servidor: PostgreSQL {}\n\
         -- Sin propietarios ni permisos: todo queda a nombre de quien importe.\n\
         -- Con psql, elige antes el esquema de destino: SET search_path TO ...;\n\n\
         SET client_encoding = 'UTF8';\nSET standard_conforming_strings = on;\nSET check_function_bodies = off;\n\
         SET client_min_messages = warning;\nSET row_security = off;\nSET xmloption = content;\nSET IntervalStyle = 'postgres';\n\nBEGIN;\n",
        cell(&server, 2).replace(['\n', '\r'], " "),
        schema.replace(['\n', '\r'], " "),
        cell(&server, 0)
    );
    x.out.write(&header).await?;

    let of = |letter: char| -> Vec<&Node> { nodes.iter().filter(|n| n.key.starts_with(letter)).collect() };
    if options.replace && !nodes.is_empty() {
        let relations: Vec<&str> = of('r').iter().map(|n| n.plain.as_str()).collect();
        let routines: Vec<&str> = of('f').iter().map(|n| n.name.as_str()).collect();
        let types: Vec<&str> = of('t').iter().map(|n| n.plain.as_str()).collect();
        x.out.write(&format!("\n{}", replace_block(&relations, &routines, &types))).await?;
    }

    // Extensiones instaladas en este esquema, si algo las usa.
    let extensions = |used: &str| {
        format!(
            "SELECT format('CREATE EXTENSION IF NOT EXISTS %I', x.extname), x.extname::text FROM pg_extension x WHERE x.extnamespace = {ns} AND {used} EXISTS (
                SELECT 1 FROM pg_depend m JOIN pg_depend d ON d.refclassid = m.classid AND d.refobjid = m.objid AND d.deptype IN ('n', 'a')
                WHERE m.refclassid = 'pg_extension'::regclass AND m.refobjid = x.oid AND m.deptype = 'e'
                  AND NOT EXISTS (SELECT 1 FROM pg_depend e WHERE e.classid = d.classid AND e.objid = d.objid AND e.deptype = 'e')) ORDER BY 2"
        )
    };
    x.statements("Extensiones", &extensions("")).await?;
    let unused = x.rows(&extensions("NOT")).await?.iter().map(|r| cell(r, 1)).collect();
    x.note("No se incluyeron extensiones que ninguna tabla o vista usa", unused);

    for i in order.iter().filter(|i| !late.contains(nodes[**i].key.as_str())) {
        x.write_node(&nodes[*i]).await?;
    }
    for table in &tables {
        x.out.start_table(&table.plain);
        if options.data && table.kind == "r" {
            x.write_data(table).await?;
        }
        x.out.end_table();
    }
    let sql = x.constraints("'p', 'u'", "true");
    x.statements("Claves primarias y únicas", &sql).await?;
    let mut refresh = Vec::new();
    for i in order.iter().filter(|i| late.contains(nodes[**i].key.as_str())) {
        x.write_node(&nodes[*i]).await?;
        if nodes[*i].is_view() && nodes[*i].kind == "m" {
            refresh.push(&nodes[*i]);
        }
    }

    let ours = not_extension("pg_class", "c.oid");
    x.statements(
        "Valores por defecto",
        &format!("SELECT format('ALTER TABLE ONLY %I ALTER COLUMN %I SET DEFAULT %s', c.relname, a.attname, pg_get_expr(d.adbin, d.adrelid)) FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.adnum WHERE c.relnamespace = {ns} AND c.relkind IN ('r', 'p', 'v') AND a.attgenerated = '' AND {ours} ORDER BY c.relname COLLATE \"C\", a.attnum"),
    )
    .await?;
    x.statements(
        "Secuencias de cada columna",
        &format!("SELECT format('ALTER SEQUENCE %I OWNED BY %s.%I', s.relname, t.oid::regclass, a.attname) FROM pg_depend d JOIN pg_class s ON s.oid = d.objid AND s.relkind = 'S' JOIN pg_class t ON t.oid = d.refobjid JOIN pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid WHERE d.classid = 'pg_class'::regclass AND d.refclassid = 'pg_class'::regclass AND d.deptype = 'a' AND s.relnamespace = {ns} AND t.relnamespace = {ns} ORDER BY s.relname COLLATE \"C\""),
    )
    .await?;
    if x.data {
        let sequences = x.names(&format!("SELECT quote_ident(c.relname) FROM pg_class c WHERE c.relnamespace = {ns} AND c.relkind = 'S' AND {ours} ORDER BY c.relname COLLATE \"C\"")).await?;
        for sequence in sequences {
            let row = x.rows(&format!("SELECT last_value::text, is_called FROM {sequence}")).await?.remove(0);
            x.out.write(&format!("SELECT pg_catalog.setval({}, {}, {});\n", literal(&sequence), cell(&row, 0), is_true(&row, 1))).await?;
        }
    }
    let sql = x.constraints("'c', 'x', 'n'", "k.conislocal AND (k.contype <> 'n' OR NOT k.convalidated)");
    x.statements("Restricciones", &sql).await?;
    x.statements(
        "Índices",
        &format!("SELECT pg_get_indexdef(i.indexrelid, 0, true) FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_class n ON n.oid = i.indexrelid WHERE c.relnamespace = {ns} AND c.relkind IN ('r', 'p', 'm') AND (i.indisvalid OR c.relkind = 'p') AND {ours} AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = i.indexrelid AND k.contype IN ('p', 'u', 'x')) ORDER BY n.relname COLLATE \"C\""),
    )
    .await?;
    x.statements(
        "",
        &format!("SELECT format('ALTER INDEX %I ATTACH PARTITION %I', p.relname, n.relname) FROM pg_inherits h JOIN pg_class p ON p.oid = h.inhparent AND p.relkind = 'I' JOIN pg_class n ON n.oid = h.inhrelid WHERE p.relnamespace = {ns} AND n.relnamespace = {ns} ORDER BY n.relname COLLATE \"C\""),
    )
    .await?;
    let statistics = x
        .rows(&format!("SELECT pg_get_statisticsobjdef(oid), format('CREATE STATISTICS %s.', {}) FROM pg_statistic_ext WHERE stxnamespace = {ns} ORDER BY stxname COLLATE \"C\"", literal(&quoted)))
        .await?;
    for row in statistics {
        let (sql, prefix) = (cell(&row, 0), cell(&row, 1));
        let sql = sql.strip_prefix(&prefix).map_or(sql.clone(), |rest| format!("CREATE STATISTICS {rest}"));
        x.out.write(&with_semicolon(&sql)).await?;
    }
    if x.data {
        for view in refresh {
            if is_true(&x.rows(&format!("SELECT relispopulated FROM pg_class WHERE oid = {}", view.oid())).await?[0], 0) {
                x.out.write(&format!("REFRESH MATERIALIZED VIEW {};\n", view.name)).await?;
            }
        }
    }
    let sql = x.constraints("'f'", "k.conparentid = 0");
    x.statements("Llaves foráneas", &sql).await?;

    // Al final, para que no se disparen al cargar los datos.
    let state = |column: &str, what: &str, name: &str| {
        format!("CASE {column} WHEN 'O' THEN NULL ELSE format('ALTER TABLE %s%I %s {what} %I', CASE WHEN c.relkind = 'r' THEN 'ONLY ' ELSE '' END, c.relname, CASE {column} WHEN 'D' THEN 'DISABLE' WHEN 'R' THEN 'ENABLE REPLICA' ELSE 'ENABLE ALWAYS' END, {name}) END")
    };
    x.out.summary.triggers += x
        .statements("Triggers", &format!("SELECT pg_get_triggerdef(t.oid, true) FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid WHERE c.relnamespace = {ns} AND {ours} AND NOT t.tgisinternal AND coalesce(to_jsonb(t) ->> 'tgparentid', '0') = '0' ORDER BY c.relname COLLATE \"C\", t.tgname COLLATE \"C\""))
        .await?;
    x.statements("Reglas", &format!("SELECT pg_get_ruledef(w.oid, true) FROM pg_rewrite w JOIN pg_class c ON c.oid = w.ev_class WHERE c.relnamespace = {ns} AND {ours} AND w.rulename <> '_RETURN' ORDER BY c.relname COLLATE \"C\", w.rulename COLLATE \"C\"")).await?;
    x.statements("", &format!("SELECT s FROM (SELECT {} AS s FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid WHERE c.relnamespace = {ns} AND NOT t.tgisinternal UNION ALL SELECT {} FROM pg_rewrite w JOIN pg_class c ON c.oid = w.ev_class WHERE c.relnamespace = {ns} AND w.rulename <> '_RETURN') q WHERE s IS NOT NULL ORDER BY 1", state("t.tgenabled", "TRIGGER", "t.tgname"), state("w.ev_enabled", "RULE", "w.rulename"))).await?;
    x.statements(
        "Seguridad por filas",
        &format!(
            "SELECT format('ALTER TABLE ONLY %I ENABLE ROW LEVEL SECURITY', c.relname) FROM pg_class c WHERE c.relnamespace = {ns} AND c.relrowsecurity
             UNION ALL SELECT format('ALTER TABLE ONLY %I FORCE ROW LEVEL SECURITY', c.relname) FROM pg_class c WHERE c.relnamespace = {ns} AND c.relforcerowsecurity
             UNION ALL SELECT format('CREATE POLICY %I ON %I AS %s FOR %s TO %s', policyname, tablename, permissive, cmd, (SELECT string_agg(CASE r WHEN 'public' THEN 'PUBLIC' ELSE quote_ident(r) END, ', ') FROM unnest(roles) r)) || coalesce(format(' USING (%s)', qual), '') || coalesce(format(' WITH CHECK (%s)', with_check), '') FROM pg_policies WHERE schemaname = {} ORDER BY 1",
            literal(schema)
        ),
    )
    .await?;
    x.statements("Comentarios", &comments(&ns)).await?;
    x.out.write("\nCOMMIT;\n\n-- Respaldo completo\n").await?;

    let roles = x.names(&format!("SELECT DISTINCT r::text FROM pg_policies, unnest(roles) r WHERE schemaname = {} AND r <> 'public' ORDER BY 1", literal(schema))).await?;
    x.note("Las políticas de seguridad necesitan que existan estos roles donde se restaure", roles);
    let external = x
        .names(&format!(
            "WITH {}, mine AS (SELECT cls, obj FROM own
                UNION ALL SELECT 'pg_constraint'::regclass, k.oid FROM pg_constraint k WHERE k.connamespace = {ns}
                UNION ALL SELECT 'pg_attrdef'::regclass, d.oid FROM pg_attrdef d JOIN pg_class c ON c.oid = d.adrelid WHERE c.relnamespace = {ns}
                UNION ALL SELECT 'pg_trigger'::regclass, t.oid FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid WHERE c.relnamespace = {ns}
                UNION ALL SELECT 'pg_class'::regclass, c.oid FROM pg_class c WHERE c.relnamespace = {ns}),
             theirs AS (SELECT 'pg_class'::regclass::oid AS cls, oid AS obj, relnamespace AS ns FROM pg_class
                UNION ALL SELECT 'pg_type'::regclass, oid, typnamespace FROM pg_type UNION ALL SELECT 'pg_proc'::regclass, oid, pronamespace FROM pg_proc
                UNION ALL SELECT 'pg_opclass'::regclass, oid, opcnamespace FROM pg_opclass)
             SELECT DISTINCT n.nspname::text FROM pg_depend d JOIN mine m ON m.cls = d.classid AND m.obj = d.objid JOIN theirs t ON t.cls = d.refclassid AND t.obj = d.refobjid JOIN pg_namespace n ON n.oid = t.ns
             WHERE t.ns <> {ns} AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast') ORDER BY 1",
            owners(&ns)
        ))
        .await?;
    x.note("Usa objetos de otros esquemas, que no se incluyeron y deben existir donde se restaure", external);
    let fixed = x.names(&format!("SELECT DISTINCT p.proname::text FROM pg_proc p WHERE p.pronamespace = {ns} AND p.prokind <> 'a' AND strpos(p.prosrc, {}) > 0 AND {} ORDER BY 1", literal(&format!("{quoted}.")), not_extension("pg_proc", "p.oid"))).await?;
    x.note(&format!("Estas rutinas escriben «{schema}.» en su código: si restauras en un esquema con otro nombre, revísalas"), fixed);
    if is_true(&x.rows("SELECT EXISTS (SELECT 1 FROM pg_largeobject_metadata)").await?[0], 0) {
        x.out.summary.notes.push("La base tiene objetos grandes (large objects) y no se incluyeron.".into());
    }
    x.rows("COMMIT").await?;
    Ok(())
}

fn comments(ns: &str) -> String {
    let text = "quote_literal(d.description)";
    format!(
        "SELECT format('COMMENT ON %s %I IS %s', CASE c.relkind WHEN 'v' THEN 'VIEW' WHEN 'm' THEN 'MATERIALIZED VIEW' WHEN 'S' THEN 'SEQUENCE' WHEN 'i' THEN 'INDEX' WHEN 'I' THEN 'INDEX' ELSE 'TABLE' END, c.relname, {text})
           FROM pg_description d JOIN pg_class c ON c.oid = d.objoid WHERE d.classoid = 'pg_class'::regclass AND d.objsubid = 0 AND c.relnamespace = {ns} AND c.relkind IN ('r', 'p', 'v', 'm', 'S', 'i', 'I') AND {}
         UNION ALL SELECT format('COMMENT ON COLUMN %I.%I IS %s', c.relname, a.attname, {text})
           FROM pg_description d JOIN pg_class c ON c.oid = d.objoid JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = d.objsubid WHERE d.classoid = 'pg_class'::regclass AND d.objsubid > 0 AND c.relnamespace = {ns} AND c.relkind IN ('r', 'p', 'v', 'm', 'c') AND {}
         UNION ALL SELECT format('COMMENT ON ROUTINE %I(%s) IS %s', p.proname, pg_get_function_identity_arguments(p.oid), {text})
           FROM pg_description d JOIN pg_proc p ON p.oid = d.objoid WHERE d.classoid = 'pg_proc'::regclass AND p.pronamespace = {ns} AND p.prokind <> 'a' AND {}
         UNION ALL SELECT format('COMMENT ON %s %I IS %s', CASE t.typtype WHEN 'd' THEN 'DOMAIN' ELSE 'TYPE' END, t.typname, {text})
           FROM pg_description d JOIN pg_type t ON t.oid = d.objoid WHERE d.classoid = 'pg_type'::regclass AND t.typnamespace = {ns} AND {}
         UNION ALL SELECT format('COMMENT ON CONSTRAINT %I ON %I IS %s', k.conname, c.relname, {text})
           FROM pg_description d JOIN pg_constraint k ON k.oid = d.objoid JOIN pg_class c ON c.oid = k.conrelid WHERE d.classoid = 'pg_constraint'::regclass AND c.relnamespace = {ns} AND k.contype IN ('p', 'u', 'x', 'c', 'f')
         UNION ALL SELECT format('COMMENT ON TRIGGER %I ON %I IS %s', t.tgname, c.relname, {text})
           FROM pg_description d JOIN pg_trigger t ON t.oid = d.objoid JOIN pg_class c ON c.oid = t.tgrelid WHERE d.classoid = 'pg_trigger'::regclass AND c.relnamespace = {ns} AND NOT t.tgisinternal
         UNION ALL SELECT format('COMMENT ON POLICY %I ON %I IS %s', p.polname, c.relname, {text})
           FROM pg_description d JOIN pg_policy p ON p.oid = d.objoid JOIN pg_class c ON c.oid = p.polrelid WHERE d.classoid = 'pg_policy'::regclass AND c.relnamespace = {ns}
         ORDER BY 1",
        not_extension("pg_class", "c.oid"),
        not_extension("pg_class", "c.oid"),
        not_extension("pg_proc", "p.oid"),
        not_extension("pg_type", "t.oid"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordena_por_dependencias() {
        let node = |k: &str| Node { key: k.into(), kind: "r".into(), name: k.into(), plain: k.into() };
        let nodes = [node("r1"), node("r2"), node("f3"), node("t4")];
        let uses = |pairs: &[(&str, &str)]| {
            let mut map: HashMap<String, Vec<String>> = HashMap::new();
            for (a, b) in pairs {
                map.entry(a.to_string()).or_default().push(b.to_string());
            }
            map
        };
        let (order, cycles) = sorted(&nodes, &uses(&[("r1", "f3"), ("f3", "t4"), ("r1", "r2"), ("r2", "x9")]));
        assert_eq!((order, cycles.len()), (vec![3, 2, 1, 0], 0));
        let (order, cycles) = sorted(&nodes, &uses(&[("r1", "r2"), ("r2", "r1")]));
        assert_eq!((order.len(), cycles), (4, vec![0]));
    }

    #[test]
    fn rutinas_y_reemplazo() {
        assert_eq!(routine_sql("CREATE OR REPLACE FUNCTION \"a b\".f(x a.t)\n", "\"a b\""), "CREATE FUNCTION f(x a.t)\n");
        assert_eq!(routine_sql("CREATE OR REPLACE PROCEDURE public.p()", "public"), "CREATE PROCEDURE p()");
        let block = replace_block(&["o'x", "$datasybil$"], &[], &["t"]);
        assert!(block.starts_with("DO $datasybil_$\n-- datasybil-reemplaza: 3\n") && block.contains("'o''x'"));
    }

    fn config(id: &str, database: &str) -> serde_json::Value {
        let settings = std::env::var("DATASYBIL_TEST_PG").unwrap();
        let p: Vec<&str> = settings.split(',').collect();
        serde_json::json!({"id": id, "name": id, "driver": "postgres", "host": "127.0.0.1", "port": p[0].parse::<u16>().unwrap(), "username": p[1], "password": p[2], "database": database})
    }

    async fn run(m: &DatabaseManager, id: &str, sql: &str) -> Vec<Vec<serde_json::Value>> {
        m.execute_query(id, "t", sql).await.unwrap_or_else(|e| panic!("{sql}: {e}")).rows
    }

    /// Herramienta oficial dentro del servidor de prueba.
    fn tool(args: &[&str], input: Option<&Path>) -> String {
        let prefix = std::env::var("DATASYBIL_TEST_PG_EXEC").unwrap();
        let mut words = prefix.split(' ');
        let mut command = std::process::Command::new(words.next().unwrap());
        command.args(words).args(args);
        if let Some(path) = input {
            command.stdin(std::fs::File::open(path).unwrap());
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    /// Lo que ve `pg_dump`, el juez de que dos bases son iguales.
    fn dump(database: &str, extra: &[&str]) -> Vec<String> {
        let mut args = vec!["pg_dump", "-U", "postgres", "-N", "public", database];
        args.extend(extra);
        tool(&args, None).lines().filter(|l| !l.starts_with("\\restrict") && !l.starts_with("\\unrestrict")).map(str::to_string).collect()
    }

    fn same(left: &[String], right: &[String], what: &str) {
        let at = left.iter().zip(right).position(|(a, b)| a != b);
        if let Some(i) = at.or((left.len() != right.len()).then_some(left.len().min(right.len()))) {
            let near = |l: &[String]| l[i.saturating_sub(6).min(l.len())..(i + 6).min(l.len())].join("\n");
            panic!("{what}, línea {i}:\n{}\n======\n{}", near(left), near(right));
        }
    }

    async fn fresh(m: &DatabaseManager, database: &str, schema: &str) {
        let _ = m.disconnect(database).await;
        run(m, "admin", &format!("DROP DATABASE IF EXISTS {database}")).await;
        run(m, "admin", &format!("CREATE DATABASE {database}")).await;
        m.connect(serde_json::from_value(config(database, database)).unwrap()).await.unwrap();
        run(m, database, &format!("CREATE SCHEMA {}", double_quoted(schema))).await;
    }

    /// `DATASYBIL_TEST_PG_EXEC`: orden que ejecuta `pg_dump` y `psql` en el
    /// servidor de prueba, por ejemplo `docker exec -i ds-pg17`.
    #[tokio::test]
    #[ignore]
    async fn postgres_real_respaldo() {
        const SCHEMA: &str = "Mi esq";
        const ALL: ExportOptions = ExportOptions { data: true, replace: false };
        let quiet = || -> OnProgress { Arc::new(|_| {}) };
        let path = std::env::temp_dir().join(format!("datasybil-{}-pg-respaldo.sql", std::process::id()));
        let m = DatabaseManager::new();
        m.connect(serde_json::from_value(config("admin", "postgres")).unwrap()).await.unwrap();
        fresh(&m, "ds_origen", SCHEMA).await;
        let version: i32 = run(&m, "ds_origen", "SELECT current_setting('server_version_num')").await[0][0].as_str().unwrap().parse().unwrap();
        let mut source = include_str!("postgres_origen.sql").to_string();
        if version >= 180000 {
            source.push_str("CREATE TABLE nuevas (a int CONSTRAINT mi_nn NOT NULL, b int NOT NULL NO INHERIT, v int GENERATED ALWAYS AS (a * 2) VIRTUAL, z int);\nINSERT INTO nuevas VALUES (1, 2, DEFAULT, NULL);\nALTER TABLE nuevas ADD CONSTRAINT zz NOT NULL z NOT VALID;\n");
        }
        std::fs::write(&path, &source).unwrap();
        m.import_sql("ds_origen", "i", SCHEMA, &path, false, quiet()).await.unwrap();
        let expected = dump("ds_origen", &[]);

        let done = m.export_backup("ds_origen", "r", SCHEMA, &path, ALL, quiet()).await.unwrap();
        let more = u64::from(version >= 180000);
        assert_eq!((done.tables, done.rows, done.views, done.routines, done.triggers), (14 + more, 20014 + more, 5, 5, 2), "{:?}", done.notes);
        assert!(done.notes.is_empty(), "{:?}", done.notes);

        // Con nuestra importación, y encima con reemplazo.
        fresh(&m, "ds_copia", SCHEMA).await;
        m.import_sql("ds_copia", "i", SCHEMA, &path, false, quiet()).await.unwrap();
        same(&expected, &dump("ds_copia", &[]), "importado");
        let e = m.import_sql("ds_copia", "i", SCHEMA, &path, false, quiet()).await.unwrap_err();
        assert!(e.contains("already exists") && e.contains("se deshizo todo"), "{e}");
        m.export_backup("ds_origen", "r", SCHEMA, &path, ExportOptions { data: true, replace: true }, quiet()).await.unwrap();
        assert!(inspect_sql(&path, DriverType::Postgres).await.unwrap().drops > 20);
        run(&m, "ds_copia", "DELETE FROM \"Mi esq\".tipos").await;
        m.import_sql("ds_copia", "i", SCHEMA, &path, false, quiet()).await.unwrap();
        same(&expected, &dump("ds_copia", &[]), "reemplazado");
        // Lo ajeno al respaldo no se borra: se avisa.
        run(&m, "ds_copia", "CREATE VIEW public.ajena AS SELECT * FROM \"Mi esq\".tipos").await;
        let e = m.import_sql("ds_copia", "i", SCHEMA, &path, false, quiet()).await.unwrap_err();
        assert!(e.contains("No se puede reemplazar") && e.contains("ajena"), "{e}");

        // En un esquema con otro nombre (de igual largo).
        fresh(&m, "ds_copia", "Ot esq").await;
        m.import_sql("ds_copia", "i", "Ot esq", &path, false, quiet()).await.unwrap();
        let renamed: Vec<String> = dump("ds_copia", &[]).iter().map(|l| l.replace("Ot esq", SCHEMA)).collect();
        same(&expected, &renamed, "otro esquema");

        // Con psql.
        fresh(&m, "ds_copia", SCHEMA).await;
        run(&m, "admin", "ALTER DATABASE ds_copia SET search_path TO \"Mi esq\"").await;
        tool(&["psql", "-U", "postgres", "-q", "-v", "ON_ERROR_STOP=1", "-d", "ds_copia"], Some(&path));
        same(&expected, &dump("ds_copia", &[]), "psql");

        // Solo la estructura.
        m.export_backup("ds_origen", "r", SCHEMA, &path, ExportOptions { data: false, replace: false }, quiet()).await.unwrap();
        fresh(&m, "ds_copia", SCHEMA).await;
        m.import_sql("ds_copia", "i", SCHEMA, &path, false, quiet()).await.unwrap();
        same(&dump("ds_origen", &["-s"]), &dump("ds_copia", &["-s"]), "estructura");

        // Lo que no se sabe guardar: aviso si nadie lo usa, error si alguien sí.
        run(&m, "ds_origen", "CREATE AGGREGATE \"Mi esq\".junta(text) (SFUNC = textcat, STYPE = text)").await;
        let done = m.export_backup("ds_origen", "r", SCHEMA, &path, ALL, quiet()).await.unwrap();
        assert!(done.notes.len() == 1 && done.notes[0].contains("junta"), "{:?}", done.notes);
        run(&m, "ds_origen", "CREATE VIEW \"Mi esq\".con_junta AS SELECT \"Mi esq\".junta(nombre) FROM \"Mi esq\".clientes").await;
        let e = m.export_backup("ds_origen", "r", SCHEMA, &path, ALL, quiet()).await.unwrap_err();
        assert!(e.contains("junta") && e.contains("pg_dump"), "{e}");
        for database in ["ds_origen", "ds_copia"] {
            let _ = m.disconnect(database).await;
            run(&m, "admin", &format!("DROP DATABASE {database}")).await;
        }
        std::fs::remove_file(path).unwrap();
    }
}
