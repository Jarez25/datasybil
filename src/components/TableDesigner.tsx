import React, { useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { AlertTriangle, Plus, Trash2, X } from 'lucide-react';
import { ConnectionConfig, SchemaMetadata, TableDesign } from '../types';

interface Props {
  connection: ConnectionConfig;
  schema: string;
  /** Tabla que se modifica; sin ella se crea una nueva. */
  table?: string;
  /** Para elegir el destino de las llaves foráneas. */
  schemas: SchemaMetadata[];
  onApplied: () => void;
  onClose: () => void;
}

interface Plan {
  statements: string[];
  warnings: string[];
}

type Column = TableDesign['columns'][number] & { key: string };
type Index = TableDesign['indexes'][number] & { key: string };
type ForeignKey = TableDesign['foreign_keys'][number] & { key: string };

/** Índices, llaves y clave primaria apuntan a `key`, que no cambia al renombrar. */
interface Draft {
  name: string;
  primary_key: string[];
  columns: Column[];
  indexes: Index[];
  foreign_keys: ForeignKey[];
}

const TYPES: Record<ConnectionConfig['driver'], string[]> = {
  mysql: ['int', 'bigint', 'tinyint(1)', 'decimal(10,2)', 'double', 'varchar(255)', 'char(36)', 'text', 'longtext', 'date', 'datetime', 'timestamp', 'time', 'json', 'blob', "enum('a','b')"],
  postgres: ['integer', 'bigint', 'smallint', 'boolean', 'numeric(10,2)', 'double precision', 'character varying(255)', 'text', 'uuid', 'date', 'timestamp with time zone', 'timestamp without time zone', 'time without time zone', 'jsonb', 'bytea'],
  sqlite: ['INTEGER', 'TEXT', 'REAL', 'NUMERIC', 'BLOB'],
};
const ACTIONS = ['NO ACTION', 'RESTRICT', 'CASCADE', 'SET NULL', 'SET DEFAULT'];
/** Destino de una llave a la tabla que se está diseñando. */
const SELF = '::esta-tabla::';

let lastKey = 0;
const newKey = () => `nueva-${++lastKey}`;
const oldKey = (name: string) => `actual-${name}`;

const newColumn = (name: string, type: string): Column => ({
  key: newKey(),
  original: null,
  name,
  type,
  nullable: true,
  default: null,
  auto: false,
  comment: '',
  collation: null,
  on_update: null,
  locked: false,
});

const blankDraft = (driver: ConnectionConfig['driver']): Draft => {
  const id: Column = { ...newColumn('id', TYPES[driver][0]), nullable: false, auto: true };
  return { name: '', primary_key: [id.key], columns: [id], indexes: [], foreign_keys: [] };
};

const toDraft = (design: TableDesign): Draft => ({
  name: design.name,
  primary_key: design.primary_key.map(oldKey),
  columns: design.columns.map((c) => ({ ...c, key: oldKey(c.name) })),
  indexes: design.indexes.map((i) => ({ ...i, key: oldKey(i.name), columns: i.columns.map(oldKey) })),
  foreign_keys: design.foreign_keys.map((f) => ({
    ...f,
    key: oldKey(f.name),
    columns: f.columns.map(oldKey),
    ...(f.ref_table === design.name && !f.locked
      ? { ref_table: SELF, ref_columns: f.ref_columns.map(oldKey) }
      : {}),
  })),
});

const toDesign = (draft: Draft, schema: string, loaded: TableDesign | null): TableDesign => {
  const name = (key: string) => draft.columns.find((c) => c.key === key)?.name ?? key.replace(/^actual-/, '');
  return {
    name: draft.name,
    primary_key: draft.primary_key.map(name),
    primary_name: loaded?.primary_name ?? null,
    columns: draft.columns.map(({ key: _, ...c }) => c),
    indexes: draft.indexes.map(({ key: _, ...i }) => ({ ...i, columns: i.columns.map(name) })),
    foreign_keys: draft.foreign_keys.map(({ key: _, ...f }) => ({
      ...f,
      columns: f.columns.map(name),
      ...(f.ref_table === SELF
        ? { ref_schema: f.ref_schema || schema, ref_table: draft.name, ref_columns: f.ref_columns.map(name) }
        : {}),
    })),
  };
};

const input =
  'w-full min-w-0 px-2 py-1 bg-zinc-950 border border-zinc-800 rounded text-zinc-100 focus:outline-none focus:border-emerald-500 disabled:opacity-50';

/** Crea o modifica una tabla mostrando siempre el SQL antes de aplicarlo. */
export const TableDesigner: React.FC<Props> = ({ connection, schema, table, schemas, onApplied, onClose }) => {
  const { id: connectionId, driver } = connection;
  const [loaded, setLoaded] = useState<TableDesign | null>(null);
  const [draft, setDraft] = useState<Draft | null>(() => (table ? null : blankDraft(driver)));
  const [initial] = useState(() => (table ? null : JSON.stringify(draft)));
  const [plan, setPlan] = useState<Plan | null>(null);
  const [problem, setProblem] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [applying, setApplying] = useState(false);
  const sessionId = useRef(`disenador-${Date.now()}-${Math.random()}`);

  // SQLite solo sabe añadir, renombrar y borrar columnas de una tabla existente.
  const limited = driver === 'sqlite' && !!table;

  useEffect(() => {
    if (!table) return;
    let current = true;
    invoke<TableDesign>('load_design', {
      id: connectionId,
      sessionId: `disenador-${Date.now()}-${Math.random()}`,
      schema,
      table,
    })
      .then((design) => {
        if (!current) return;
        setLoaded(design);
        setDraft(toDraft(design));
      })
      .catch((err) => current && setError(String(err)));
    return () => {
      current = false;
    };
  }, [connectionId, schema, table]);

  const design = useMemo(() => draft && toDesign(draft, schema, loaded), [draft, schema, loaded]);

  useEffect(() => {
    if (!design) return;
    let current = true;
    // Mientras se recalcula no se puede aplicar un SQL que ya no se ve.
    setPlan(null);
    const timer = setTimeout(() => {
      invoke<Plan>('plan_design', { id: connectionId, schema, old: loaded, new: design })
        .then((p) => {
          if (!current) return;
          setPlan(p);
          setProblem(null);
        })
        .catch((err) => current && setProblem(String(err)));
    }, 150);
    return () => {
      current = false;
      clearTimeout(timer);
    };
  }, [design, loaded, connectionId, schema]);

  const dirty = loaded ? !plan || plan.statements.length > 0 : !!draft && JSON.stringify(draft) !== initial;

  const close = () => {
    if (applying) return;
    if (dirty && !error?.startsWith('No se encontró') && !window.confirm('¿Cerrar sin aplicar los cambios de la tabla?')) return;
    onClose();
  };

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && close();
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });

  const apply = async () => {
    if (!design || !plan) return;
    const dropped = loaded?.columns.filter((o) => !design.columns.some((c) => c.original === o.name)) ?? [];
    if (
      dropped.length > 0 &&
      !window.confirm(
        `Se borrarán ${dropped.map((c) => `«${c.name}»`).join(', ')} y todos sus datos. No se puede deshacer. ¿Continuar?`
      )
    )
      return;
    setApplying(true);
    setError(null);
    try {
      await invoke('apply_design', { id: connectionId, sessionId: sessionId.current, schema, old: loaded, new: design });
      onApplied();
      onClose();
    } catch (err) {
      setError(String(err));
      setApplying(false);
    }
  };

  const update = (change: (d: Draft) => Partial<Draft>) => setDraft((d) => d && { ...d, ...change(d) });
  const setColumn = (key: string, change: Partial<Column>) =>
    update((d) => ({ columns: d.columns.map((c) => (c.key === key ? { ...c, ...change } : c)) }));
  const setIndex = (key: string, change: Partial<Index>) =>
    update((d) => ({ indexes: d.indexes.map((i) => (i.key === key ? { ...i, ...change } : i)) }));
  const setForeignKey = (key: string, change: Partial<ForeignKey>) =>
    update((d) => ({ foreign_keys: d.foreign_keys.map((f) => (f.key === key ? { ...f, ...change } : f)) }));

  const removeColumn = (key: string) =>
    update((d) => ({
      columns: d.columns.filter((c) => c.key !== key),
      primary_key: d.primary_key.filter((k) => k !== key),
      indexes: d.indexes
        .map((i) => (i.locked ? i : { ...i, columns: i.columns.filter((k) => k !== key) }))
        .filter((i) => i.columns.length > 0),
      foreign_keys: d.foreign_keys.filter((f) => f.locked || !f.columns.includes(key)),
    }));

  const togglePrimary = (c: Column, on: boolean) =>
    update((d) => ({
      primary_key: on ? [...d.primary_key, c.key] : d.primary_key.filter((k) => k !== c.key),
      columns: on && !limited ? d.columns.map((x) => (x.key === c.key ? { ...x, nullable: false } : x)) : d.columns,
    }));

  const targets = schemas.flatMap((s) =>
    s.tables
      .filter((t) => !t.table_type.includes('VIEW'))
      // MySQL y PostgreSQL permiten apuntar a otra base o esquema.
      .map((t) => ({ schema: s.name, table: t }))
  );
  const targetValue = (s: string, t: string) => JSON.stringify([s, t]);

  const columnPicker = (selected: string[], onChange: (keys: string[]) => void, label: string, disabled: boolean) => (
    <div className="flex flex-wrap items-center gap-1">
      {selected.map((key, i) => (
        <span key={`${key}-${i}`} className="flex items-center gap-1 px-1.5 py-0.5 bg-zinc-800 rounded font-mono">
          {draft?.columns.find((c) => c.key === key)?.name ?? key.replace(/^actual-/, '')}
          {!disabled && (
            <button
              type="button"
              aria-label={`Quitar columna ${i + 1} de ${label}`}
              onClick={() => onChange(selected.filter((_, j) => j !== i))}
              className="text-zinc-500 hover:text-rose-400"
            >
              <X className="w-3 h-3" />
            </button>
          )}
        </span>
      ))}
      {!disabled && (
        <select
          aria-label={`Añadir columna a ${label}`}
          value=""
          onChange={(e) => onChange([...selected, e.target.value])}
          className="px-1 py-0.5 bg-zinc-950 border border-zinc-800 rounded text-zinc-400"
        >
          <option value="">+ columna</option>
          {draft?.columns
            .filter((c) => !selected.includes(c.key))
            .map((c) => (
              <option key={c.key} value={c.key}>
                {c.name || '(sin nombre)'}
              </option>
            ))}
        </select>
      )}
    </div>
  );

  const addButton = (text: string, onClick: () => void) => (
    <button
      type="button"
      onClick={onClick}
      className="flex items-center gap-1 px-2 py-1 text-emerald-300 hover:bg-emerald-500/10 rounded"
    >
      <Plus className="w-3.5 h-3.5" />
      {text}
    </button>
  );

  const removeButton = (label: string, onClick: () => void) => (
    <button type="button" aria-label={label} title={label} onClick={onClick} className="p-1 text-zinc-500 hover:text-rose-400">
      <Trash2 className="w-3.5 h-3.5" />
    </button>
  );

  const th = 'px-1.5 py-1 font-medium text-left whitespace-nowrap';
  const td = 'px-1.5 py-1 align-top';
  const LOCKED = 'Tiene opciones que el diseñador no sabe conservar: solo se puede renombrar o borrar.';

  return (
    <div className="fixed inset-0 bg-black/60 flex items-center justify-center z-50 p-4">
      <div
        role="dialog"
        aria-modal="true"
        aria-label={table ? `Modificar ${table}` : 'Nueva tabla'}
        className="w-full max-w-6xl max-h-full bg-zinc-900 border border-zinc-700 rounded-xl shadow-2xl flex flex-col text-xs text-zinc-200"
      >
        <div className="flex items-center justify-between px-4 py-3 border-b border-zinc-800">
          <span className="text-sm font-semibold text-zinc-100">
            {table ? `Modificar ${schema}.${table}` : `Nueva tabla en ${schema}`}
          </span>
          <button onClick={close} disabled={applying} aria-label="Cerrar" className="text-zinc-400 hover:text-zinc-200">
            <X className="w-4 h-4" />
          </button>
        </div>

        <fieldset disabled={applying} className="flex-1 min-h-0 overflow-auto p-4 space-y-5">
          {!draft && !error && <p className="text-zinc-400">Leyendo la tabla…</p>}
          {draft && (
            <>
              {limited && (
                <p className="text-amber-300/90">
                  En una tabla que ya existe, SQLite solo permite añadir, renombrar y borrar columnas e índices.
                </p>
              )}
              <label className="block max-w-sm">
                <span className="block mb-1 text-zinc-400">Nombre de la tabla</span>
                <input
                  autoFocus={!table}
                  className={`${input} font-mono`}
                  value={draft.name}
                  onChange={(e) => update(() => ({ name: e.target.value }))}
                />
              </label>

              <section>
                <h3 className="mb-1.5 font-semibold text-emerald-300">Columnas</h3>
                <datalist id="tipos-de-columna">
                  {TYPES[driver].map((t) => (
                    <option key={t} value={t} />
                  ))}
                </datalist>
                <table className="w-full">
                  <thead className="text-zinc-400">
                    <tr>
                      <th className={`${th} w-1/5`}>Nombre</th>
                      <th className={`${th} w-1/5`}>Tipo</th>
                      <th className={th} title="Clave primaria">Clave</th>
                      <th className={th} title="Admite valores vacíos (NULL)">NULL</th>
                      <th className={th} title="Número automático">Auto</th>
                      <th className={th}>Por defecto (SQL)</th>
                      {driver !== 'sqlite' && <th className={th}>Comentario</th>}
                      <th />
                    </tr>
                  </thead>
                  <tbody>
                    {draft.columns.map((c, i) => {
                      const fixed = c.locked || (limited && !!c.original);
                      const label = c.name || `columna ${i + 1}`;
                      return (
                        <tr key={c.key} title={c.locked ? LOCKED : undefined}>
                          <td className={td}>
                            <input
                              aria-label={`Nombre de ${label}`}
                              className={`${input} font-mono`}
                              value={c.name}
                              onChange={(e) => setColumn(c.key, { name: e.target.value })}
                            />
                          </td>
                          <td className={td}>
                            <input
                              aria-label={`Tipo de ${label}`}
                              list="tipos-de-columna"
                              className={`${input} font-mono`}
                              value={c.type}
                              disabled={fixed}
                              onChange={(e) => setColumn(c.key, { type: e.target.value })}
                            />
                          </td>
                          <td className={`${td} text-center`}>
                            <input
                              type="checkbox"
                              aria-label={`${label} es clave primaria`}
                              checked={draft.primary_key.includes(c.key)}
                              disabled={limited}
                              onChange={(e) => togglePrimary(c, e.target.checked)}
                            />
                          </td>
                          <td className={`${td} text-center`}>
                            <input
                              type="checkbox"
                              aria-label={`${label} admite NULL`}
                              checked={c.nullable}
                              disabled={fixed || (driver !== 'sqlite' && draft.primary_key.includes(c.key))}
                              onChange={(e) => setColumn(c.key, { nullable: e.target.checked })}
                            />
                          </td>
                          <td className={`${td} text-center`}>
                            <input
                              type="checkbox"
                              aria-label={`${label} es automática`}
                              checked={c.auto}
                              disabled={fixed || limited}
                              onChange={(e) =>
                                setColumn(c.key, e.target.checked ? { auto: true, nullable: false, default: null } : { auto: false })
                              }
                            />
                          </td>
                          <td className={td}>
                            <input
                              aria-label={`Valor por defecto de ${label}`}
                              className={`${input} font-mono`}
                              value={c.default ?? ''}
                              placeholder={c.auto ? '' : "0, 'texto', CURRENT_TIMESTAMP"}
                              disabled={fixed || c.auto}
                              onChange={(e) => setColumn(c.key, { default: e.target.value || null })}
                            />
                          </td>
                          {driver !== 'sqlite' && (
                            <td className={td}>
                              <input
                                aria-label={`Comentario de ${label}`}
                                className={input}
                                value={c.comment}
                                disabled={fixed}
                                onChange={(e) => setColumn(c.key, { comment: e.target.value })}
                              />
                            </td>
                          )}
                          <td className={td}>{removeButton(`Borrar ${label}`, () => removeColumn(c.key))}</td>
                        </tr>
                      );
                    })}
                  </tbody>
                </table>
                {addButton('Añadir columna', () => update((d) => ({ columns: [...d.columns, newColumn('', TYPES[driver][driver === 'sqlite' ? 1 : 5])] })))}
              </section>

              <section>
                <h3 className="mb-1.5 font-semibold text-emerald-300">Índices</h3>
                {draft.indexes.map((i) => {
                  const label = i.name || 'índice nuevo';
                  const fixed = limited && i.constraint;
                  return (
                    <div key={i.key} className="flex items-center gap-3 py-1" title={i.locked ? LOCKED : undefined}>
                      <input
                        aria-label={`Nombre de ${label}`}
                        className={`${input} font-mono max-w-56`}
                        value={i.name}
                        disabled={fixed || (limited && i.locked)}
                        onChange={(e) => setIndex(i.key, { name: e.target.value })}
                      />
                      <label className="flex items-center gap-1.5 shrink-0">
                        <input
                          type="checkbox"
                          checked={i.unique}
                          disabled={i.locked}
                          onChange={(e) => setIndex(i.key, { unique: e.target.checked })}
                        />
                        Único
                      </label>
                      <div className="flex-1">{columnPicker(i.columns, (columns) => setIndex(i.key, { columns }), label, i.locked)}</div>
                      {!fixed && removeButton(`Borrar índice ${label}`, () => update((d) => ({ indexes: d.indexes.filter((x) => x.key !== i.key) })))}
                    </div>
                  );
                })}
                {addButton('Añadir índice', () =>
                  update((d) => ({
                    indexes: [
                      ...d.indexes,
                      { key: newKey(), original: null, name: `idx_${d.name || 'tabla'}_${d.indexes.length + 1}`, columns: [], unique: false, constraint: false, locked: false },
                    ],
                  }))
                )}
              </section>

              <section>
                <h3 className="mb-1.5 font-semibold text-emerald-300">Llaves foráneas</h3>
                {draft.foreign_keys.map((f) => {
                  const label = f.name || 'llave nueva';
                  const fixed = f.locked || limited;
                  const target = targets.find((t) => t.schema === f.ref_schema && t.table.name === f.ref_table);
                  const options: { value: string; name: string }[] =
                    f.ref_table === SELF
                      ? draft.columns.map((c) => ({ value: c.key, name: c.name }))
                      : (target?.table.columns ?? []).map((c) => ({ value: c.name, name: c.name }));
                  const value = f.ref_table === SELF ? SELF : f.ref_table && targetValue(f.ref_schema, f.ref_table);
                  return (
                    <div key={f.key} className="flex flex-wrap items-center gap-2 py-1.5 border-b border-zinc-800/60">
                      <input
                        aria-label={`Nombre de ${label}`}
                        className={`${input} font-mono max-w-48`}
                        value={f.name}
                        disabled={fixed}
                        onChange={(e) => setForeignKey(f.key, { name: e.target.value })}
                      />
                      {columnPicker(
                        f.columns,
                        (columns) =>
                          setForeignKey(f.key, {
                            columns,
                            ref_columns: columns.map((k) => f.ref_columns[f.columns.indexOf(k)] ?? ''),
                          }),
                        label,
                        fixed
                      )}
                      <span className="text-zinc-500">→</span>
                      <select
                        aria-label={`Tabla destino de ${label}`}
                        value={value}
                        disabled={fixed}
                        onChange={(e) => {
                          const self = e.target.value === SELF;
                          const [ref_schema, ref_table] = self || !e.target.value ? [schema, e.target.value] : JSON.parse(e.target.value);
                          setForeignKey(f.key, { ref_schema, ref_table, ref_columns: f.columns.map(() => '') });
                        }}
                        className={`${input} max-w-56`}
                      >
                        <option value="">Tabla destino…</option>
                        <option value={SELF}>(esta misma tabla)</option>
                        {value && value !== SELF && !target && <option value={value}>{f.ref_table}</option>}
                        {targets
                          .filter((t) => !(t.schema === schema && t.table.name === loaded?.name))
                          .map((t) => (
                            <option key={targetValue(t.schema, t.table.name)} value={targetValue(t.schema, t.table.name)}>
                              {t.schema === schema ? t.table.name : `${t.schema}.${t.table.name}`}
                            </option>
                          ))}
                      </select>
                      {f.columns.map((_, i) => (
                        <select
                          key={i}
                          aria-label={`Columna destino ${i + 1} de ${label}`}
                          value={f.ref_columns[i] ?? ''}
                          disabled={fixed}
                          onChange={(e) =>
                            setForeignKey(f.key, { ref_columns: f.columns.map((__, j) => (j === i ? e.target.value : f.ref_columns[j] ?? '')) })
                          }
                          className={`${input} max-w-40`}
                        >
                          <option value="">Columna…</option>
                          {f.ref_columns[i] && !options.some((o) => o.value === f.ref_columns[i]) && (
                            <option value={f.ref_columns[i]}>{f.ref_columns[i]}</option>
                          )}
                          {options.map((o) => (
                            <option key={o.value} value={o.value}>
                              {o.name}
                            </option>
                          ))}
                        </select>
                      ))}
                      {(['on_delete', 'on_update'] as const).map((k) => (
                        <label key={k} className="flex items-center gap-1 text-zinc-400">
                          {k === 'on_delete' ? 'Al borrar' : 'Al actualizar'}
                          <select
                            value={f[k]}
                            disabled={fixed}
                            onChange={(e) => setForeignKey(f.key, { [k]: e.target.value })}
                            className="px-1 py-1 bg-zinc-950 border border-zinc-800 rounded text-zinc-100 disabled:opacity-50"
                          >
                            {ACTIONS.map((a) => (
                              <option key={a}>{a}</option>
                            ))}
                          </select>
                        </label>
                      ))}
                      {!limited && removeButton(`Borrar llave ${label}`, () => update((d) => ({ foreign_keys: d.foreign_keys.filter((x) => x.key !== f.key) })))}
                    </div>
                  );
                })}
                {!limited &&
                  addButton('Añadir llave foránea', () =>
                    update((d) => ({
                      foreign_keys: [
                        ...d.foreign_keys,
                        {
                          key: newKey(),
                          original: null,
                          name: `fk_${d.name || 'tabla'}_${d.foreign_keys.length + 1}`,
                          columns: [],
                          ref_schema: schema,
                          ref_table: '',
                          ref_columns: [],
                          on_update: 'NO ACTION',
                          on_delete: 'NO ACTION',
                          locked: false,
                        },
                      ],
                    }))
                  )}
              </section>
            </>
          )}
        </fieldset>

        <div className="border-t border-zinc-800 p-4 space-y-3">
          {draft && (
            <pre
              aria-label="SQL que se ejecutará"
              className="max-h-40 overflow-auto p-3 bg-zinc-950 border border-zinc-800 rounded-lg font-mono whitespace-pre-wrap break-words select-text"
            >
              {problem ? (
                <span className="text-amber-300">{problem}</span>
              ) : !plan ? (
                <span className="text-zinc-500">Preparando el SQL…</span>
              ) : plan.statements.length > 0 ? (
                plan.statements.map((s) => `${s};`).join('\n')
              ) : (
                <span className="text-zinc-500">Sin cambios</span>
              )}
            </pre>
          )}
          {!problem && plan?.warnings.map((w) => (
            <p key={w} className="flex items-start gap-2 text-amber-300">
              <AlertTriangle className="w-3.5 h-3.5 shrink-0 mt-px" />
              {w}
            </p>
          ))}
          {error && (
            <div role="alert" className="flex items-start gap-2 p-3 bg-rose-950/40 border border-rose-800 rounded-lg text-rose-200 select-text">
              <AlertTriangle className="w-4 h-4 text-rose-400 shrink-0" />
              <span>{error}</span>
            </div>
          )}
          <div className="flex justify-end gap-3">
            <button
              onClick={
                applying
                  ? () => void invoke('cancel_query', { id: connectionId, sessionId: sessionId.current }).catch(() => undefined)
                  : close
              }
              className="px-4 py-2 text-zinc-400 hover:text-zinc-200 rounded-lg hover:bg-zinc-800"
            >
              {applying ? 'Detener' : 'Cancelar'}
            </button>
            <button
              onClick={apply}
              disabled={applying || !!problem || !plan || plan.statements.length === 0}
              className="px-5 py-2 bg-emerald-600 hover:bg-emerald-500 text-white font-medium rounded-lg disabled:opacity-50"
            >
              {applying ? 'Aplicando…' : table ? 'Aplicar cambios' : 'Crear tabla'}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};
