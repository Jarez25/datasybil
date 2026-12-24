import { test } from 'node:test';
import assert from 'node:assert/strict';
import { countEdits, editedText, noEdits, setCell, toChanges, toggleDelete } from './edits.ts';

const cell = (row: number, col: number, isNew = false) => ({ isNew, row, col });

test('volver al valor original quita el cambio', () => {
  const edited = setCell(noEdits, cell(3, 1), 'x');
  assert.equal(countEdits(edited), 1);
  assert.equal(countEdits(setCell(edited, cell(3, 1), undefined)), 0);
  assert.equal(countEdits(noEdits), 0);
});

test('una fila editada y eliminada solo se elimina', () => {
  let edits = setCell(noEdits, cell(0, 1), 'x');
  edits = toggleDelete(edits, false, 0);
  assert.equal(countEdits(edits), 1);
  assert.deepEqual(toChanges(edits, [[1, 'a']]), [{ kind: 'delete', row: [1, 'a'] }]);
  // Al desmarcarla se recupera la edición.
  assert.deepEqual(toChanges(toggleDelete(edits, false, 0), [[1, 'a']]), [
    { kind: 'update', row: [1, 'a'], set: [[1, 'x']] },
  ]);
});

test('NULL y cadena vacía son distintos; las filas nuevas van al final', () => {
  let edits = { ...noEdits, inserts: [{}, {}] };
  edits = setCell(edits, cell(1, 0, true), null);
  edits = setCell(edits, cell(1, 1, true), '');
  edits = toggleDelete(edits, true, 0);
  edits = toggleDelete(edits, false, 0);
  assert.deepEqual(toChanges(edits, [[1, 'a']]), [
    { kind: 'delete', row: [1, 'a'] },
    { kind: 'insert', set: [[0, null], [1, '']] },
  ]);
});

test('conserva los saltos de línea de Windows del valor original', () => {
  assert.equal(editedText('a\r\nb', 'a\nc'), 'a\r\nc');
  assert.equal(editedText('a\nb', 'a\nc'), 'a\nc');
  assert.equal(editedText(null, 'a\nc'), 'a\nc');
});
