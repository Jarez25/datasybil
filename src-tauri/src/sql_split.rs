//! Separa un `.sql` en sentencias leyéndolo por trozos, para poder importar
//! archivos más grandes que la memoria. Mismas reglas que `sqlParser.ts`, más
//! lo propio de los respaldos: `COPY ... FROM stdin` y binarios de mysqldump.

use crate::models::DriverType;

#[derive(Debug, PartialEq)]
pub enum Step {
    /// Hacen falta más datos (`push`).
    NeedMore,
    Statement { sql: String, line: u64 },
    /// Filas de un `COPY ... FROM stdin` de PostgreSQL.
    CopyData(Vec<u8>),
    CopyEnd,
    End,
}

enum State {
    Normal,
    Quote { open: usize, close: u8, escapes: bool },
    LineComment,
    Block { depth: u32 },
    Dollar { tag: Vec<u8> },
    /// Resto de la línea de `COPY ...;`, antes de los datos.
    CopyHeader,
    Copy,
}

/// Palabras de la sentencia actual, para saber si un `;` está dentro de un
/// trigger de SQLite o de una función `BEGIN ATOMIC` de PostgreSQL.
#[derive(Default)]
struct Words {
    head: Vec<String>,
    last: String,
    opened: u32,
    begun: bool,
    atomic: bool,
    ended: u32,
}

impl Words {
    fn add(&mut self, word: &[u8]) {
        let word = String::from_utf8_lossy(word).to_uppercase();
        match word.as_str() {
            "BEGIN" => {
                self.opened += 1;
                self.begun = true;
            }
            "CASE" => self.opened += 1,
            "END" => self.ended += 1,
            "ATOMIC" if self.last == "BEGIN" => self.atomic = true,
            _ => {}
        }
        if self.head.len() < 4 {
            self.head.push(word.clone());
        }
        self.last = word;
    }

    fn inside_body(&self, driver: &DriverType) -> bool {
        let compound = match driver {
            DriverType::MySql => false,
            DriverType::Postgres => self.atomic,
            DriverType::Sqlite => {
                let trigger = match self.head.get(1).map(String::as_str) {
                    Some("TEMP" | "TEMPORARY") => self.head.get(2),
                    _ => self.head.get(1),
                };
                self.head.first().is_some_and(|w| w == "CREATE")
                    && trigger.is_some_and(|w| w == "TRIGGER")
            }
        };
        compound && !(self.begun && self.last == "END" && self.ended >= self.opened)
    }
}

pub struct Splitter {
    driver: DriverType,
    buf: Vec<u8>,
    /// Comienzo de la sentencia actual y siguiente byte por leer.
    start: usize,
    pos: usize,
    line: u64,
    start_line: u64,
    state: State,
    delimiter: Vec<u8>,
    has_code: bool,
    words: Words,
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$' || b >= 0x80
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

impl Splitter {
    pub fn new(driver: DriverType) -> Self {
        Self {
            driver,
            buf: Vec::new(),
            start: 0,
            pos: 0,
            line: 1,
            start_line: 1,
            state: State::Normal,
            delimiter: b";".to_vec(),
            has_code: false,
            words: Words::default(),
        }
    }

    pub fn push(&mut self, bytes: &[u8]) {
        let keep = if self.has_code { self.start } else { self.pos };
        self.buf.drain(..keep);
        self.pos -= keep;
        self.start = 0;
        if let State::Quote { open, .. } = &mut self.state {
            *open -= keep;
        }
        self.buf.extend_from_slice(bytes);
    }

    fn advance(&mut self, to: usize) {
        self.line += self.buf[self.pos..to].iter().filter(|b| **b == b'\n').count() as u64;
        self.pos = to;
    }

    fn code(&mut self) {
        if !self.has_code {
            self.has_code = true;
            self.start = self.pos;
            self.start_line = self.line;
        }
    }

    fn unfinished(&self, what: &str) -> String {
        format!(
            "El archivo parece incompleto: {what} sin cerrar en la sentencia de la línea {}.",
            self.start_line
        )
    }

    fn statement(&mut self, end: usize) -> Result<Step, String> {
        let sql = std::str::from_utf8(&self.buf[self.start..end])
            .map_err(|_| {
                format!(
                    "La sentencia de la línea {} tiene texto que no está en UTF-8. Vuelve a generar el respaldo en UTF-8 (en mysqldump, con --default-character-set=utf8mb4 --hex-blob).",
                    self.start_line
                )
            })?
            .trim()
            .to_string();
        self.has_code = false;
        let words = std::mem::take(&mut self.words);
        if matches!(self.driver, DriverType::Postgres)
            && words.head.first().is_some_and(|w| w == "COPY")
        {
            let tail = sql.trim_end_matches(';').to_uppercase();
            if tail.contains("FROM STDIN") {
                self.state = State::CopyHeader;
            }
        }
        Ok(Step::Statement { sql, line: self.start_line })
    }

    /// mysqldump escribe los binarios como `_binary '...'` con bytes sueltos;
    /// se pasan a hexadecimal, que significa lo mismo y es texto válido.
    fn close_quote(&mut self, open: usize) {
        if !matches!(self.driver, DriverType::MySql)
            || std::str::from_utf8(&self.buf[open..self.pos]).is_ok()
        {
            return;
        }
        let before = self.buf[self.start..open].trim_ascii_end();
        if !before.to_ascii_lowercase().ends_with(b"_binary") {
            return;
        }
        let quote = self.buf[open];
        let inner = &self.buf[open + 1..self.pos - 1];
        let mut hex = String::from("0x");
        let mut i = 0;
        while i < inner.len() {
            let mut byte = inner[i];
            if byte == b'\\' && i + 1 < inner.len() {
                i += 1;
                byte = match inner[i] {
                    b'0' => 0,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'b' => 8,
                    b'Z' => 0x1a,
                    other => other,
                };
            } else if byte == quote {
                i += 1;
            }
            hex.push_str(&format!("{byte:02x}"));
            i += 1;
        }
        self.buf.splice(open..self.pos, hex.bytes());
        self.pos = open + hex.len();
    }

    pub fn next(&mut self, eof: bool) -> Result<Step, String> {
        loop {
            let len = self.buf.len();
            match &self.state {
                State::Normal => {}
                State::Quote { open, close, escapes } => {
                    let (open, close, escapes) = (*open, *close, *escapes);
                    let mut i = self.pos;
                    let end = loop {
                        let Some(&b) = self.buf.get(i) else { break None };
                        let escape = escapes && b == b'\\';
                        if escape || b == close {
                            let next = self.buf.get(i + 1).copied();
                            if next.is_none() && !eof {
                                break None;
                            }
                            if escape || (close != b']' && next == Some(close)) {
                                i += 2;
                                continue;
                            }
                            break Some(i + 1);
                        }
                        i += 1;
                    };
                    let Some(end) = end else {
                        if eof {
                            return Err(self.unfinished("hay un texto"));
                        }
                        self.advance(i.min(len));
                        return Ok(Step::NeedMore);
                    };
                    self.advance(end);
                    self.close_quote(open);
                    self.state = State::Normal;
                    continue;
                }
                State::LineComment => {
                    match self.buf[self.pos..].iter().position(|b| *b == b'\n') {
                        Some(n) => {
                            self.pos += n;
                            self.state = State::Normal;
                        }
                        None => {
                            self.pos = len;
                            if !eof {
                                return Ok(Step::NeedMore);
                            }
                            self.state = State::Normal;
                        }
                    }
                    continue;
                }
                State::Block { depth } => {
                    let mut depth = *depth;
                    let mut i = self.pos;
                    while depth > 0 && i + 1 < len {
                        match &self.buf[i..i + 2] {
                            b"*/" => {
                                depth -= 1;
                                i += 2;
                            }
                            b"/*" if matches!(self.driver, DriverType::Postgres) => {
                                depth += 1;
                                i += 2;
                            }
                            _ => i += 1,
                        }
                    }
                    self.advance(i);
                    if depth > 0 {
                        if eof {
                            return Err(self.unfinished("hay un comentario"));
                        }
                        self.state = State::Block { depth };
                        return Ok(Step::NeedMore);
                    }
                    self.state = State::Normal;
                    continue;
                }
                State::Dollar { tag } => {
                    let size = tag.len();
                    match find(&self.buf[self.pos..], tag) {
                        Some(n) => {
                            self.advance(self.pos + n + size);
                            self.state = State::Normal;
                            continue;
                        }
                        None if eof => return Err(self.unfinished("hay un bloque $$")),
                        None => {
                            self.advance(self.pos.max(len.saturating_sub(size)));
                            return Ok(Step::NeedMore);
                        }
                    }
                }
                State::CopyHeader => {
                    match self.buf[self.pos..].iter().position(|b| *b == b'\n') {
                        Some(n) => {
                            self.advance(self.pos + n + 1);
                            self.state = State::Copy;
                            continue;
                        }
                        None if eof => return Err(self.unfinished("hay un COPY")),
                        None => return Ok(Step::NeedMore),
                    }
                }
                State::Copy => {
                    let from = self.pos;
                    let mut i = from;
                    let mut finished = None;
                    while let Some(n) = self.buf[i..].iter().position(|b| *b == b'\n') {
                        if matches!(&self.buf[i..i + n], b"\\." | b"\\.\r") {
                            finished = Some(i + n + 1);
                            break;
                        }
                        i += n + 1;
                    }
                    if i > from {
                        let data = self.buf[from..i].to_vec();
                        self.advance(i);
                        return Ok(Step::CopyData(data));
                    }
                    if finished.is_none() && eof && self.buf[i..].trim_ascii_end() == b"\\." {
                        finished = Some(len);
                    }
                    return match finished {
                        Some(end) => {
                            self.advance(end);
                            self.state = State::Normal;
                            Ok(Step::CopyEnd)
                        }
                        None if eof => Err(self.unfinished("hay un COPY")),
                        None => Ok(Step::NeedMore),
                    };
                }
            }

            let i = self.pos;
            if i >= len {
                if !eof {
                    return Ok(Step::NeedMore);
                }
                if !self.has_code {
                    return Ok(Step::End);
                }
                if self.words.inside_body(&self.driver) {
                    return Err(self.unfinished("hay un BEGIN"));
                }
                return self.statement(len);
            }
            // Margen para mirar adelante sin cortar un símbolo.
            if len - i < 80 && !eof {
                let rest_is_blank = self.buf[i..].iter().all(u8::is_ascii_whitespace);
                if !rest_is_blank {
                    return Ok(Step::NeedMore);
                }
            }
            let mysql = matches!(self.driver, DriverType::MySql);
            let postgres = matches!(self.driver, DriverType::Postgres);
            let sqlite = matches!(self.driver, DriverType::Sqlite);
            let rest = &self.buf[i..];
            let c = rest[0];

            if c.is_ascii_whitespace() {
                self.advance(i + 1);
                continue;
            }
            if (rest.starts_with(b"--")
                && (!mysql || rest.get(2).is_none_or(u8::is_ascii_whitespace)))
                || (mysql && c == b'#')
            {
                self.state = State::LineComment;
                continue;
            }
            if rest.starts_with(b"/*") {
                // `/*! ... */` de MySQL es código que se ejecuta.
                if mysql && rest.get(2) == Some(&b'!') {
                    self.code();
                }
                self.pos += 2;
                self.state = State::Block { depth: 1 };
                continue;
            }
            if rest.starts_with(&self.delimiter) && !self.words.inside_body(&self.driver) {
                let end = i + self.delimiter.len();
                self.pos = end;
                if !self.has_code {
                    continue;
                }
                return self.statement(i);
            }
            if postgres && c == b'\\' && !self.has_code {
                let Some(n) = rest.iter().position(|b| *b == b'\n').or(eof.then_some(rest.len()))
                else {
                    return Ok(Step::NeedMore);
                };
                let command = String::from_utf8_lossy(&rest[..n]).trim().to_string();
                if !command.starts_with("\\restrict") && !command.starts_with("\\unrestrict") {
                    return Err(format!(
                        "Línea {}: «{}» es una orden de psql y no se puede ejecutar aquí.",
                        self.line, command
                    ));
                }
                self.advance(i + n);
                continue;
            }
            if matches!(c, b'\'' | b'"') || (c == b'`' && !postgres) || (c == b'[' && sqlite) {
                let escapes = (mysql && c != b'`')
                    || (postgres
                        && c == b'\''
                        && i > 0
                        && matches!(self.buf[i - 1], b'e' | b'E')
                        && (i < 2 || !is_word(self.buf[i - 2])));
                self.code();
                self.pos = i + 1;
                self.state = State::Quote {
                    open: i,
                    close: if c == b'[' { b']' } else { c },
                    escapes,
                };
                continue;
            }
            if postgres && c == b'$' {
                let name = rest[1..].iter().take_while(|b| is_word(**b) && **b != b'$').count();
                if rest.get(1 + name) == Some(&b'$') && !rest[1..].first().is_some_and(u8::is_ascii_digit) {
                    let tag = rest[..name + 2].to_vec();
                    self.code();
                    self.pos = i + tag.len();
                    self.state = State::Dollar { tag };
                    continue;
                }
            }
            if is_word(c) {
                let n = rest.iter().take_while(|b| is_word(**b)).count();
                if i + n == len && !eof && n <= 64 {
                    return Ok(Step::NeedMore);
                }
                if mysql && !self.has_code && rest[..n].eq_ignore_ascii_case(b"delimiter") {
                    let Some(eol) = rest.iter().position(|b| *b == b'\n').or(eof.then_some(rest.len()))
                    else {
                        return Ok(Step::NeedMore);
                    };
                    let delimiter = rest[n..eol].trim_ascii().to_vec();
                    if delimiter.is_empty() {
                        return Err(format!("Línea {}: DELIMITER sin símbolo.", self.line));
                    }
                    self.delimiter = delimiter;
                    self.advance(i + eol);
                    continue;
                }
                self.code();
                if n <= 64 {
                    let word = self.buf[i..i + n].to_vec();
                    self.words.add(&word);
                }
                self.pos = i + n;
                continue;
            }
            self.code();
            self.pos = i + 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split_by(sql: &[u8], driver: DriverType, chunk: usize) -> Result<Vec<Step>, String> {
        let mut s = Splitter::new(driver);
        let mut chunks = sql.chunks(chunk);
        let mut eof = false;
        let mut out: Vec<Step> = Vec::new();
        loop {
            match s.next(eof)? {
                Step::NeedMore => match chunks.next() {
                    Some(c) => s.push(c),
                    None => eof = true,
                },
                Step::End => return Ok(out),
                // Los datos de COPY llegan en trozos arbitrarios: se unen.
                Step::CopyData(d) => match out.last_mut() {
                    Some(Step::CopyData(prev)) => prev.extend(d),
                    _ => out.push(Step::CopyData(d)),
                },
                other => out.push(other),
            }
        }
    }

    /// El resultado no puede depender de dónde se corte la lectura.
    fn split(sql: &[u8], driver: DriverType) -> Vec<Step> {
        let whole = split_by(sql, driver.clone(), usize::MAX).unwrap();
        for chunk in [1, 2, 3, 7, 64, 100] {
            assert_eq!(split_by(sql, driver.clone(), chunk).unwrap(), whole, "trozos de {chunk}");
        }
        whole
    }

    fn texts(steps: &[Step]) -> Vec<&str> {
        steps
            .iter()
            .map(|s| match s {
                Step::Statement { sql, .. } => sql.as_str(),
                _ => "<datos>",
            })
            .collect()
    }

    #[test]
    fn mysql() {
        let out = split(
            b"-- hola; mundo\n/*!40101 SET NAMES utf8mb4 */;\nINSERT INTO `a;b` VALUES ('it\\'s; ok','x''y;',\"q;\"); # fin;\nDELIMITER ;;\nCREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN SET @a = 1; SET @b = ';;'; END ;;\nDELIMITER ;\nSELECT 5--1;\nSELECT 2",
            DriverType::MySql,
        );
        assert_eq!(
            texts(&out),
            [
                "/*!40101 SET NAMES utf8mb4 */",
                "INSERT INTO `a;b` VALUES ('it\\'s; ok','x''y;',\"q;\")",
                "CREATE TRIGGER t BEFORE INSERT ON x FOR EACH ROW BEGIN SET @a = 1; SET @b = ';;'; END",
                "SELECT 5--1",
                "SELECT 2",
            ]
        );
        assert!(matches!(out[2], Step::Statement { line: 5, .. }));
    }

    #[test]
    fn binarios_de_mysqldump() {
        let out = split(b"INSERT INTO t VALUES (_binary '\xff\\0\\'\\\\a''',_binary 'ok','\xc3\xb1');", DriverType::MySql);
        assert_eq!(texts(&out), ["INSERT INTO t VALUES (_binary 0xff00275c6127,_binary 'ok','ñ')"]);
        assert!(split_by(b"INSERT INTO t VALUES ('\xff');", DriverType::MySql, 99).unwrap_err().contains("UTF-8"));
    }

    #[test]
    fn sqlite() {
        let sql = "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET x = CASE WHEN 1 THEN 2 END; DELETE FROM b; END; SELECT [a;b];";
        assert_eq!(
            texts(&split(sql.as_bytes(), DriverType::Sqlite)),
            [
                "CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET x = CASE WHEN 1 THEN 2 END; DELETE FROM b; END",
                "SELECT [a;b]"
            ]
        );
    }

    #[test]
    fn postgres() {
        let out = split(
            b"\\restrict abc\nCREATE FUNCTION f() AS $x$ a; $$ b; $x$;\nCREATE FUNCTION g() RETURNS int BEGIN ATOMIC SELECT 1; SELECT 2; END;\nSELECT E'\\';', '\\';\nCOPY public.t (a, b) FROM stdin;\n1\tx;y\n2\t\\\\.\n\\.\n\nCOPY public.v (a) FROM stdin;\n\\.\nSELECT 3;\n\\unrestrict abc\n",
            DriverType::Postgres,
        );
        assert_eq!(
            texts(&out),
            [
                "CREATE FUNCTION f() AS $x$ a; $$ b; $x$",
                "CREATE FUNCTION g() RETURNS int BEGIN ATOMIC SELECT 1; SELECT 2; END",
                "SELECT E'\\';', '\\'",
                "COPY public.t (a, b) FROM stdin",
                "<datos>",
                "<datos>",
                "COPY public.v (a) FROM stdin",
                "<datos>",
                "SELECT 3",
            ]
        );
        assert_eq!(out[4], Step::CopyData(b"1\tx;y\n2\t\\\\.\n".to_vec()));
        assert_eq!(out[7], Step::CopyEnd);
        assert!(split_by(b"\\connect otra\n", DriverType::Postgres, 99).is_err());
    }

    #[test]
    fn archivo_cortado() {
        for (sql, driver) in [
            ("INSERT INTO t VALUES ('a", DriverType::MySql),
            ("SELECT 1; /* a", DriverType::MySql),
            ("SELECT $$ a", DriverType::Postgres),
            ("COPY t FROM stdin;\n1\n", DriverType::Postgres),
            ("CREATE TRIGGER t AFTER INSERT ON a BEGIN DELETE FROM b;", DriverType::Sqlite),
        ] {
            assert!(split_by(sql.as_bytes(), driver, 5).unwrap_err().contains("incompleto"), "{sql}");
        }
    }
}
