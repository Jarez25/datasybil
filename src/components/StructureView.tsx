import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { AlertTriangle, Copy, X } from 'lucide-react';

interface Props {
  connectionId: string;
  schema: string;
  table: string;
  onClose: () => void;
}

interface Structure {
  sections: { title: string; columns: string[]; rows: unknown[][] }[];
  ddl: string | null;
}

/** Columnas, índices, llaves, triggers y SQL de una tabla. */
export const StructureView: React.FC<Props> = ({ connectionId, schema, table, onClose }) => {
  const [structure, setStructure] = useState<Structure | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [copied, setCopied] = useState(false);

  useEffect(() => {
    let current = true;
    const sessionId = `estructura-${Date.now()}-${Math.random()}`;
    invoke<Structure>('table_structure', { id: connectionId, sessionId, schema, table })
      .then((s) => current && setStructure(s))
      .catch((err) => current && setError(String(err)));
    return () => {
      current = false;
    };
  }, [connectionId, schema, table]);

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && onClose();
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [onClose]);

  const copy = () =>
    navigator.clipboard
      .writeText(structure?.ddl ?? '')
      .then(() => setCopied(true))
      .catch((err) => setError(`No se pudo copiar: ${err}`));

  return (
    <div className="fixed inset-0 bg-black/60 flex items-center justify-center z-50 p-6">
      <div
        role="dialog"
        aria-modal="true"
        aria-label={`Estructura de ${table}`}
        className="w-full max-w-5xl max-h-full bg-zinc-900 border border-zinc-700 rounded-xl shadow-2xl flex flex-col text-xs text-zinc-200"
      >
        <div className="flex items-center justify-between px-4 py-3 border-b border-zinc-800">
          <span className="text-sm font-semibold text-zinc-100">
            Estructura de {schema}.{table}
          </span>
          <button onClick={onClose} aria-label="Cerrar" className="text-zinc-400 hover:text-zinc-200">
            <X className="w-4 h-4" />
          </button>
        </div>
        <div className="flex-1 min-h-0 overflow-auto p-4 space-y-5 select-text">
          {error && (
            <div className="flex items-start gap-2 p-3 bg-rose-950/40 border border-rose-800 rounded-lg text-rose-200">
              <AlertTriangle className="w-4 h-4 text-rose-400 shrink-0" />
              <span>{error}</span>
            </div>
          )}
          {!structure && !error && <p className="text-zinc-400">Leyendo la estructura…</p>}
          {structure?.sections.map((section) => (
            <section key={section.title}>
              <h3 className="mb-1.5 font-semibold text-emerald-300">
                {section.title} ({section.rows.length})
              </h3>
              {section.rows.length === 0 ? (
                <p className="text-zinc-500">Ninguno</p>
              ) : (
                <div className="overflow-x-auto border border-zinc-800 rounded-lg">
                  <table className="w-full text-left">
                    <thead className="bg-zinc-950 text-zinc-400">
                      <tr>
                        {section.columns.map((c) => (
                          <th key={c} className="px-2.5 py-1.5 font-medium whitespace-nowrap">
                            {c}
                          </th>
                        ))}
                      </tr>
                    </thead>
                    <tbody className="font-mono">
                      {section.rows.map((row, i) => (
                        <tr key={i} className="border-t border-zinc-800 align-top">
                          {row.map((value, j) => (
                            <td key={j} className="px-2.5 py-1.5 whitespace-pre-wrap">
                              {value === null ? <span className="text-zinc-600">NULL</span> : String(value)}
                            </td>
                          ))}
                        </tr>
                      ))}
                    </tbody>
                  </table>
                </div>
              )}
            </section>
          ))}
          {structure?.ddl && (
            <section>
              <div className="mb-1.5 flex items-center justify-between">
                <h3 className="font-semibold text-emerald-300">SQL</h3>
                <button onClick={copy} className="flex items-center gap-1 text-zinc-400 hover:text-zinc-200">
                  <Copy className="w-3.5 h-3.5" />
                  {copied ? 'Copiado' : 'Copiar'}
                </button>
              </div>
              <pre className="p-3 bg-zinc-950 border border-zinc-800 rounded-lg font-mono whitespace-pre-wrap break-words">
                {structure.ddl}
              </pre>
            </section>
          )}
        </div>
      </div>
    </div>
  );
};
