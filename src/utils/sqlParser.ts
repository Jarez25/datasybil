import type { DriverType } from '../types';

export interface SqlStatement {
  /** Texto que se envía al motor (sin el delimitador final de `DELIMITER`). */
  sql: string;
  startLine: number;
  endLine: number;
  /** Desplazamientos dentro del script: [start, end). */
  start: number;
  end: number;
}

const isWordChar = (c: string | undefined) => !!c && /[A-Za-z0-9_$]/.test(c);

/**
 * Separa un script en sentencias según las reglas léxicas de cada motor:
 * - comillas simples, dobles y `backticks` (MySQL), corchetes (SQLite)
 * - escapes con barra invertida solo en MySQL y en cadenas E'...' de PostgreSQL
 * - comentarios `--`, `#` (MySQL) y bloques anidados (PostgreSQL)
 * - bloques `$tag$ ... $tag$` (PostgreSQL)
 * - `DELIMITER` (MySQL, como Workbench) y triggers `BEGIN ... END;` (SQLite)
 *
 * Las sentencias formadas solo por comentarios se descartan. Un comentario en
 * la misma línea tras el `;` pertenece a la sentencia anterior.
 */
export function extractStatements(fullSql: string, driver: DriverType | null = null): SqlStatement[] {
  const mysql = driver === 'mysql';
  const postgres = driver === 'postgres';
  const sqlite = driver === 'sqlite';
  const statements: SqlStatement[] = [];
  const text = fullSql;
  const n = text.length;

  let delimiter = ';';
  let stmtStart = 0;
  let hasCode = false;
  // Palabras de código de la sentencia actual (para triggers de SQLite).
  let words: string[] = [];
  let i = 0;

  const lineAt = (offset: number) => {
    let line = 1;
    for (let k = 0; k < offset && k < n; k++) if (text[k] === '\n') line++;
    return line;
  };

  const push = (end: number, sqlEnd: number) => {
    if (hasCode) {
      const raw = text.slice(stmtStart, sqlEnd);
      const leading = raw.length - raw.trimStart().length;
      const start = stmtStart + leading;
      statements.push({
        sql: raw.trim(),
        start,
        end,
        startLine: lineAt(start),
        endLine: lineAt(Math.max(start, end - 1)),
      });
    }
    stmtStart = end;
    hasCode = false;
    words = [];
  };

  const skipLineComment = (from: number) => {
    const nl = text.indexOf('\n', from);
    return nl === -1 ? n : nl;
  };

  const isLineComment = (k: number) =>
    (text[k] === '-' && text[k + 1] === '-' && (!mysql || k + 2 >= n || /\s/.test(text[k + 2]))) ||
    (mysql && text[k] === '#');

  // ¿El trigger de SQLite sigue abierto? Termina en `END;`.
  const insideSqliteTrigger = () => {
    if (!sqlite) return false;
    const head = words.slice(0, 4).join(' ');
    if (!/^CREATE (TEMP |TEMPORARY )?TRIGGER/.test(head)) return false;
    // CASE ... END también usa END: el trigger cierra cuando se equilibran.
    const count = (w: string) => words.filter((x) => x === w).length;
    const opened = count('BEGIN') + count('CASE');
    return !(count('BEGIN') > 0 && words[words.length - 1] === 'END' && count('END') >= opened);
  };

  while (i < n) {
    const c = text[i];

    // DELIMITER al comienzo de una línea (MySQL)
    if (mysql && !hasCode && /^delimiter[ \t]+\S/i.test(text.slice(i, i + 12)) && /^[ \t]*$/.test(text.slice(text.lastIndexOf('\n', i - 1) + 1, i))) {
      const eol = skipLineComment(i);
      delimiter = text.slice(i + 9, eol).trim();
      i = eol;
      stmtStart = i;
      continue;
    }

    if (isLineComment(i)) {
      i = skipLineComment(i);
      continue;
    }

    if (c === '/' && text[i + 1] === '*') {
      // `/*! ... */` de MySQL es código ejecutable
      if (mysql && text[i + 2] === '!') hasCode = true;
      let depth = 1;
      i += 2;
      while (i < n && depth > 0) {
        if (postgres && text[i] === '/' && text[i + 1] === '*') {
          depth++;
          i += 2;
        } else if (text[i] === '*' && text[i + 1] === '/') {
          depth--;
          i += 2;
        } else i++;
      }
      continue;
    }

    if (text.startsWith(delimiter, i) && !insideSqliteTrigger()) {
      let end = i + delimiter.length;
      const sqlEnd = delimiter === ';' ? end : i;
      // Comentario en la misma línea, tras el delimitador
      let k = end;
      while (k < n && (text[k] === ' ' || text[k] === '\t')) k++;
      if (isLineComment(k) || (text[k] === '/' && text[k + 1] === '*' && !text.slice(k, text.indexOf('*/', k)).includes('\n'))) {
        end = isLineComment(k) ? skipLineComment(k) : text.indexOf('*/', k) + 2;
      }
      push(end, sqlEnd);
      i = end;
      continue;
    }

    if (c === "'" || c === '"' || (mysql && c === '`') || (sqlite && (c === '`' || c === '['))) {
      const close = c === '[' ? ']' : c;
      const escapes =
        (mysql && c !== '`') || (postgres && c === "'" && /^[eE]$/.test(text[i - 1] ?? '') && !isWordChar(text[i - 2]));
      hasCode = true;
      i++;
      while (i < n) {
        if (escapes && text[i] === '\\') {
          i += 2;
        } else if (text[i] === close) {
          if (close !== ']' && text[i + 1] === close) i += 2;
          else {
            i++;
            break;
          }
        } else i++;
      }
      continue;
    }

    if (postgres && c === '$' && !isWordChar(text[i - 1])) {
      const tag = /^\$([A-Za-z_][A-Za-z0-9_]*)?\$/.exec(text.slice(i));
      if (tag) {
        const close = text.indexOf(tag[0], i + tag[0].length);
        hasCode = true;
        i = close === -1 ? n : close + tag[0].length;
        continue;
      }
    }

    if (isWordChar(c)) {
      let k = i;
      while (k < n && isWordChar(text[k])) k++;
      words.push(text.slice(i, k).toUpperCase());
      hasCode = true;
      i = k;
      continue;
    }

    if (!/\s/.test(c)) hasCode = true;
    i++;
  }

  push(n, n);
  return statements;
}

/**
 * Sentencia en la posición del cursor (línea y columna desde 1), o `null` si
 * el cursor no está sobre ninguna: nunca se elige "la más cercana", porque eso
 * podría ejecutar un DELETE anterior por accidente.
 */
export function getStatementAt(
  fullSql: string,
  lineNumber: number,
  column: number,
  driver: DriverType | null = null,
): SqlStatement | null {
  const lines = fullSql.split('\n');
  let offset = 0;
  for (let l = 0; l < lineNumber - 1 && l < lines.length; l++) offset += lines[l].length + 1;
  offset += column - 1;

  const statements = extractStatements(fullSql, driver);
  // Si el cursor toca dos sentencias (justo tras un `;`), gana la que empieza ahí.
  const hits = statements.filter((s) => offset >= s.start && offset <= s.end);
  if (hits.length > 0) return hits[hits.length - 1];

  // Sangría o espacios de una línea que contiene una sentencia.
  const sameLine = statements.filter((s) => lineNumber >= s.startLine && lineNumber <= s.endLine);
  return sameLine.length === 1 ? sameLine[0] : null;
}
