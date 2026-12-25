import type { QueryTab, SavedTab, SqlFile, Workspace } from '../types';

/** Tiene cambios que no están en su archivo. */
export const isDirty = (tab: QueryTab): boolean => !!tab.file && tab.savedSql !== tab.sql;

export const fileName = (path: string): string => path.split(/[\\/]/).pop() || path;

/** Misma ruta; en Windows no se distinguen mayúsculas ni el tipo de barra. */
export const samePath = (a: string, b: string): boolean => {
  const windows = /^([a-z]:|\\\\)/i.test(a);
  const key = (p: string) => (windows ? p.replace(/\//g, '\\').toLowerCase() : p);
  return key(a) === key(b);
};

export const toWorkspace = (tabs: QueryTab[], active: string): Workspace => ({
  active,
  tabs: tabs.map((t) => ({
    id: t.id,
    title: t.title,
    sql: t.sql,
    connection_id: t.connectionId,
    generated: t.generatedSql !== undefined && t.generatedSql === t.sql,
    file: t.file ?? null,
    dirty: isDirty(t),
  })),
});

/** Texto de una pestaña que no se guardó por llevar una contraseña. */
const omitted = (file: SavedTab['file']) =>
  '-- El texto de esta pestaña no se conservó porque llevaba una contraseña.\n' +
  (file ? `-- Archivo: ${file.path}\n` : '');

export const fromWorkspace = (saved: Workspace): { tabs: QueryTab[]; active: string } | null => {
  if (saved.tabs.length === 0) return null;
  const tabs = saved.tabs.map((t): QueryTab => {
    const sql = t.sql ?? omitted(t.file);
    return {
      id: t.id,
      title: t.title,
      sql,
      // La demo no se guarda: hay que volver a cargarla.
      connectionId: t.connection_id === 'demo-sqlite' ? null : t.connection_id,
      generatedSql: t.generated && t.sql !== null ? sql : undefined,
      // Sin su texto no se enlaza al archivo: guardar lo dejaría en blanco.
      file: t.file && t.sql !== null ? t.file : undefined,
      savedSql: t.dirty ? undefined : sql,
      result: null,
      isExecuting: false,
      error: null,
    };
  });
  return { tabs, active: tabs.some((t) => t.id === saved.active) ? saved.active : tabs[0].id };
};

/**
 * Pone al día una pestaña recuperada con lo que hay ahora en su archivo
 * (`null` si no se pudo leer). Lo que el usuario cambió no se toca.
 */
export const refreshFromFile = (
  tab: QueryTab,
  saved: SavedTab,
  disk: SqlFile | null
): QueryTab => {
  if (!saved.file) return tab;
  if (!disk) return tab.file && !isDirty(tab) ? { ...tab, savedSql: undefined } : tab;
  const file = { path: saved.file.path, stamp: disk.stamp, bom: disk.bom, crlf: disk.crlf };
  const untouched = tab.sql === (saved.sql ?? omitted(saved.file));
  if (untouched && (saved.sql === null || !saved.dirty)) {
    return { ...tab, file, sql: disk.sql, savedSql: disk.sql };
  }
  // Con la misma versión en disco se sabe qué cambió; si es otra, al guardar
  // se avisará.
  return tab.file && disk.stamp === tab.file.stamp ? { ...tab, savedSql: disk.sql } : tab;
};
