import { test } from 'node:test';
import assert from 'node:assert/strict';
import { extractStatements, getStatementAt } from './sqlParser.ts';

const sqls = (script: string, driver: 'mysql' | 'postgres' | 'sqlite' | null = null) =>
  extractStatements(script, driver).map((s) => s.sql);

test('dos sentencias en la misma línea: se elige la del cursor', () => {
  const script = 'DELETE FROM a; SELECT 1;';
  assert.equal(getStatementAt(script, 1, 3)?.sql, 'DELETE FROM a;');
  assert.equal(getStatementAt(script, 1, 18)?.sql, 'SELECT 1;');
});

test('en una línea vacía no se ejecuta la sentencia anterior', () => {
  const script = 'DELETE FROM a;\n\n\nSELECT 1;';
  assert.equal(getStatementAt(script, 2, 1), null);
  assert.equal(getStatementAt(script, 1, 15)?.sql, 'DELETE FROM a;');
  assert.equal(getStatementAt(script, 4, 1)?.sql, 'SELECT 1;');
});

test('los comentarios iniciales pertenecen a la sentencia', () => {
  const script = '-- Bienvenido\n-- otra\n\nSELECT * FROM users;\n';
  assert.equal(getStatementAt(script, 1, 1)?.sql, script.trim());
  assert.equal(getStatementAt(script, 3, 1)?.startLine, 1);
});

test('comentario tras el punto y coma pertenece a la sentencia anterior', () => {
  const script = 'SELECT 1; -- nota\nSELECT 2;';
  assert.equal(getStatementAt(script, 1, 14)?.sql, 'SELECT 1;');
  assert.deepEqual(sqls(script), ['SELECT 1;', 'SELECT 2;']);
});

test('un script solo de comentarios no tiene sentencias', () => {
  assert.deepEqual(sqls('-- nada\n/* tampoco */'), []);
});

test('MySQL: comentarios con # y -- seguido de espacio', () => {
  assert.deepEqual(sqls("# don't\nSELECT 1;\nSELECT 5--3;", 'mysql'), ["# don't\nSELECT 1;", 'SELECT 5--3;']);
});

test('MySQL: barra invertida escapa comillas; PostgreSQL no', () => {
  assert.deepEqual(sqls("SELECT 'a\\';b';\nSELECT 2;", 'mysql'), ["SELECT 'a\\';b';", 'SELECT 2;']);
  assert.deepEqual(sqls("SELECT 'C:\\';\nSELECT 2;", 'postgres'), ["SELECT 'C:\\';", 'SELECT 2;']);
  assert.deepEqual(sqls("SELECT E'a\\'b;';\nSELECT 2;", 'postgres'), ["SELECT E'a\\'b;';", 'SELECT 2;']);
});

test('MySQL: DELIMITER como en Workbench', () => {
  const script = 'DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END //\nDELIMITER ;\nCALL p();';
  assert.deepEqual(sqls(script, 'mysql'), ['CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END', 'CALL p();']);
});

test('MySQL: comentario ejecutable /*! */ cuenta como código', () => {
  assert.deepEqual(sqls('/*!40101 SET NAMES utf8 */;', 'mysql'), ['/*!40101 SET NAMES utf8 */;']);
});

test('PostgreSQL: bloques $$ y comentarios anidados', () => {
  const fn = 'CREATE FUNCTION f() RETURNS int AS $body$ BEGIN RETURN 1; END; $body$ LANGUAGE plpgsql;';
  assert.deepEqual(sqls(`${fn}\n/* a /* b; */ c; */ SELECT $1;`, 'postgres'), [fn, '/* a /* b; */ c; */ SELECT $1;']);
});

test('SQLite: un trigger es una sola sentencia', () => {
  const trigger = 'CREATE TRIGGER t AFTER INSERT ON a BEGIN UPDATE a SET v = 1; SELECT CASE WHEN 1 THEN 2 END; END;';
  assert.deepEqual(sqls(`${trigger}\nSELECT [a;b] FROM a;`, 'sqlite'), [trigger, 'SELECT [a;b] FROM a;']);
});

test('cadenas con punto y coma y comillas dobladas', () => {
  assert.deepEqual(sqls("SELECT 'a;''b'; SELECT \"x;y\";"), ["SELECT 'a;''b';", 'SELECT "x;y";']);
});
