import React, { useMemo, useState } from 'react';
import { AlertTriangle, Check, Copy, Search, SquareArrowOutUpRight, Trash2 } from 'lucide-react';
import { HistoryEntry } from '../types';

interface Props {
  entries: HistoryEntry[];
  connectionId: string | null;
  onOpen: (entry: HistoryEntry) => void;
  onClear: () => void;
}

const VISIBLE = 200;

export const HistoryPanel: React.FC<Props> = ({ entries, connectionId, onOpen, onClear }) => {
  const [search, setSearch] = useState('');
  const [onlyCurrent, setOnlyCurrent] = useState(false);
  const [confirming, setConfirming] = useState(false);

  const found = useMemo(() => {
    const query = search.trim().toLowerCase();
    return entries.filter(
      (e) =>
        (!onlyCurrent || e.connection_id === connectionId) &&
        (!query || e.sql.toLowerCase().includes(query) || e.connection_name.toLowerCase().includes(query)),
    );
  }, [entries, search, onlyCurrent, connectionId]);

  return (
    <div className="h-full flex flex-col text-xs">
      <div className="h-10 px-3 bg-zinc-900/70 border-b border-zinc-800 flex items-center gap-4 shrink-0">
        <div className="flex items-center gap-2 bg-zinc-950 border border-zinc-800 rounded-md px-2.5 py-1 w-64 focus-within:border-emerald-500">
          <Search className="w-3.5 h-3.5 text-zinc-500 shrink-0" />
          <input
            value={search}
            onChange={(e) => setSearch(e.target.value)}
            placeholder="Buscar en el historial..."
            className="bg-transparent outline-none text-zinc-100 placeholder-zinc-500 w-full"
          />
        </div>
        <label className="flex items-center gap-1.5 text-zinc-400 cursor-pointer">
          <input type="checkbox" checked={onlyCurrent} onChange={(e) => setOnlyCurrent(e.target.checked)} />
          Solo esta conexión
        </label>
        <span className="text-zinc-500">
          {found.length > VISIBLE ? `${VISIBLE} de ${found.length}` : found.length} consultas
        </span>
        <div className="ml-auto flex items-center gap-2">
          {confirming ? (
            <>
              <span className="text-zinc-300">¿Borrar todo el historial?</span>
              <button
                onClick={() => {
                  onClear();
                  setConfirming(false);
                }}
                className="px-2 py-1 bg-rose-700 hover:bg-rose-600 text-white rounded"
              >
                Borrar
              </button>
              <button
                onClick={() => setConfirming(false)}
                className="px-2 py-1 bg-zinc-800 hover:bg-zinc-700 text-zinc-200 rounded"
              >
                No
              </button>
            </>
          ) : (
            <button
              onClick={() => setConfirming(true)}
              disabled={entries.length === 0}
              className="flex items-center gap-1.5 px-2 py-1 text-zinc-400 hover:text-zinc-200 disabled:opacity-40"
            >
              <Trash2 className="w-3.5 h-3.5" /> Borrar historial
            </button>
          )}
        </div>
      </div>
      <div className="flex-1 overflow-auto">
        {found.length === 0 && (
          <p className="p-4 text-zinc-500 italic">
            {entries.length === 0 ? 'Aún no hay consultas en el historial.' : 'Ninguna consulta coincide.'}
          </p>
        )}
        {found.slice(0, VISIBLE).map((entry, i) => (
          <div
            key={`${entry.at}-${i}`}
            onDoubleClick={() => onOpen(entry)}
            title="Doble clic para abrir en una pestaña nueva (no se ejecuta)"
            className="group flex items-center gap-3 px-3 py-1.5 border-b border-zinc-900 hover:bg-zinc-900/60 cursor-pointer"
          >
            {entry.ok ? (
              <Check className="w-3.5 h-3.5 text-emerald-400 shrink-0" aria-label="Correcta" />
            ) : (
              <AlertTriangle className="w-3.5 h-3.5 text-rose-400 shrink-0" aria-label="Con error" />
            )}
            <span className="text-zinc-500 font-mono shrink-0 w-44 whitespace-nowrap">
              {new Date(entry.at).toLocaleString(undefined, { dateStyle: 'short', timeStyle: 'short' })}
            </span>
            <span className="text-zinc-400 truncate shrink-0 w-32">{entry.connection_name}</span>
            <span className="font-mono text-zinc-200 truncate flex-1 min-w-0">
              {entry.sql.slice(0, 300).replace(/\s+/g, ' ')}
            </span>
            <span className="text-zinc-500 truncate max-w-48 shrink-0" title={entry.summary}>
              {entry.summary}
            </span>
            <button
              onClick={() => navigator.clipboard.writeText(entry.sql)}
              title="Copiar SQL"
              className="text-zinc-500 hover:text-zinc-200"
            >
              <Copy className="w-3.5 h-3.5" />
            </button>
            <button
              onClick={() => onOpen(entry)}
              title="Abrir en una pestaña nueva"
              className="text-zinc-500 hover:text-zinc-200"
            >
              <SquareArrowOutUpRight className="w-3.5 h-3.5" />
            </button>
          </div>
        ))}
      </div>
    </div>
  );
};
