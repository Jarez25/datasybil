import { test } from 'node:test';
import assert from 'node:assert/strict';
import type { QueryTab } from '../types';
import { fileName, fromWorkspace, isDirty, refreshFromFile, samePath, toWorkspace } from './workspace.ts';

const tab = (changes: Partial<QueryTab>): QueryTab => ({
  id: 'a',
  title: 'Consola 1',
  sql: 'SELECT 1',
  connectionId: 'c',
  result: null,
  isExecuting: false,
  error: null,
  ...changes,
});
const file = { path: 'C:\\x\\a.sql', stamp: '1', bom: false, crlf: true };
const disk = { sql: 'del disco', stamp: '2', bom: true, crlf: false };
const restored = (t: QueryTab) => {
  const saved = toWorkspace([t], t.id);
  return { tab: fromWorkspace(saved)!.tabs[0], saved: saved.tabs[0] };
};

test('las pestañas vuelven como estaban, sin resultados', () => {
  const tabs = [
    tab({ error: 'x', messages: ['m'] }),
    tab({ id: 'b', sql: 'SELECT 2', generatedSql: 'SELECT 2', connectionId: 'demo-sqlite' }),
    tab({ id: 'c', file, savedSql: 'otro' }),
  ];
  const back = fromWorkspace(toWorkspace(tabs, 'b'))!;
  assert.equal(back.active, 'b');
  assert.deepEqual(back.tabs.map((t) => [t.sql, t.connectionId, t.error, isDirty(t)]), [
    ['SELECT 1', 'c', null, false],
    ['SELECT 2', null, null, false],
    ['SELECT 1', 'c', null, true],
  ]);
  assert.equal(back.tabs[1].generatedSql, 'SELECT 2');
  assert.equal(fromWorkspace({ active: 'z', tabs: [] }), null);
  assert.equal(fromWorkspace(toWorkspace(tabs, 'z'))!.active, 'a');
});

test('un archivo sin cambios se relee; uno con cambios se respeta', () => {
  const clean = restored(tab({ file, savedSql: 'SELECT 1' }));
  const read = refreshFromFile(clean.tab, clean.saved, disk);
  assert.deepEqual([read.sql, read.file?.stamp, read.file?.bom, isDirty(read)], ['del disco', '2', true, false]);
  // Editado mientras se leía.
  assert.equal(refreshFromFile({ ...clean.tab, sql: 'mío' }, clean.saved, disk).sql, 'mío');
  // Ya no existe: queda pendiente de guardar.
  assert.equal(isDirty(refreshFromFile(clean.tab, clean.saved, null)), true);

  const dirty = restored(tab({ file, savedSql: 'otro' }));
  const kept = refreshFromFile(dirty.tab, dirty.saved, disk);
  assert.deepEqual([kept.sql, kept.file?.stamp, isDirty(kept)], ['SELECT 1', '1', true]);
  const same = refreshFromFile(dirty.tab, dirty.saved, { ...disk, sql: 'SELECT 1', stamp: '1' });
  assert.equal(isDirty(same), false);
});

test('sin texto guardado no se enlaza al archivo hasta releerlo', () => {
  const saved = { ...toWorkspace([tab({ file, savedSql: 'SELECT 1' })], 'a').tabs[0], sql: null };
  const back = fromWorkspace({ active: 'a', tabs: [saved] })!.tabs[0];
  assert.equal(back.file, undefined);
  assert.match(back.sql, /contraseña/);
  assert.equal(refreshFromFile(back, saved, null), back);
  const read = refreshFromFile(back, saved, disk);
  assert.deepEqual([read.sql, read.file?.path, isDirty(read)], ['del disco', file.path, false]);
});

test('rutas', () => {
  assert.equal(fileName('C:\\x\\a b.sql'), 'a b.sql');
  assert.equal(fileName('/x/a.sql'), 'a.sql');
  assert.ok(samePath('C:\\X\\a.sql', 'c:/x/A.sql'));
  assert.ok(!samePath('/x/a.sql', '/x/A.sql'));
});
