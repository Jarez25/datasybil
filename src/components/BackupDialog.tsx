import React, { useEffect, useRef, useState } from 'react';
import { Channel, invoke } from '@tauri-apps/api/core';
import { AlertTriangle, CheckCircle2, X } from 'lucide-react';
import { ConnectionConfig } from '../types';

interface Props {
  mode: 'export' | 'import';
  connection: ConnectionConfig;
  schema: string;
  onImported: () => void;
  onClose: () => void;
}

interface Progress {
  done: number;
  total: number;
  detail: string;
}

interface ExportSummary {
  tables: number;
  rows: number;
  views: number;
  routines: number;
  triggers: number;
  notes: string[];
}

interface SqlFileInfo {
  path: string;
  size: number;
  statements: number;
  databases: string[];
  drops: number;
}

const formatSize = (bytes: number) =>
  bytes < 1024 * 1024 ? `${Math.max(1, Math.round(bytes / 1024))} KB` : `${(bytes / 1024 / 1024).toFixed(1)} MB`;

/** Exporta una base a `.sql` o importa un `.sql` en ella. */
export const BackupDialog: React.FC<Props> = ({ mode, connection, schema, onImported, onClose }) => {
  const [data, setData] = useState(true);
  const [replace, setReplace] = useState(false);
  const [file, setFile] = useState<SqlFileInfo | null>(null);
  const [allowOther, setAllowOther] = useState(false);
  const [phase, setPhase] = useState<'idle' | 'reading' | 'working'>('idle');
  const [isCancelling, setIsCancelling] = useState(false);
  const [progress, setProgress] = useState<Progress | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [done, setDone] = useState<string[] | null>(null);
  const sessionId = useRef(`respaldo-${Date.now()}`);

  const isExport = mode === 'export';
  const busy = phase !== 'idle';
  const otherDatabases = (file?.databases ?? []).filter((d) => d.toLowerCase() !== schema.toLowerCase());

  const start = async (work: (onProgress: Channel<Progress>) => Promise<string[]>) => {
    const onProgress = new Channel<Progress>();
    onProgress.onmessage = setProgress;
    setError(null);
    setDone(null);
    setProgress(null);
    setIsCancelling(false);
    setPhase('working');
    try {
      setDone(await work(onProgress));
    } catch (err) {
      setError(String(err));
    } finally {
      setPhase('idle');
      if (!isExport) onImported();
    }
  };

  const handleExport = async () => {
    const now = new Date();
    const stamp = [now.getFullYear(), now.getMonth() + 1, now.getDate()]
      .map((n) => String(n).padStart(2, '0'))
      .join('-');
    const base = connection.driver === 'sqlite' ? connection.name : schema;
    const path = await invoke<string | null>('pick_backup_path', {
      defaultFilename: `${base.replace(/[\\/:*?"<>|]/g, '_')}-${stamp}.sql`,
    });
    if (!path) return;
    await start(async (onProgress) => {
      const s = await invoke<ExportSummary>('export_backup', {
        id: connection.id,
        sessionId: sessionId.current,
        schema,
        path,
        options: { data, replace },
        onProgress,
      });
      return [
        `Respaldo guardado en ${path}`,
        `${s.tables} tablas, ${s.rows} filas, ${s.views} vistas, ${s.routines} rutinas y ${s.triggers} triggers.`,
        ...s.notes,
      ];
    });
  };

  const handlePick = async () => {
    const path = await invoke<string | null>('pick_sql_file');
    if (!path) return;
    setError(null);
    setDone(null);
    setFile(null);
    setAllowOther(false);
    setPhase('reading');
    try {
      setFile(await invoke<SqlFileInfo>('inspect_sql', { path, driver: connection.driver }));
    } catch (err) {
      setError(String(err));
    } finally {
      setPhase('idle');
    }
  };

  const handleImport = () =>
    start(async (onProgress) => {
      const s = await invoke<{ statements: number; notes: string[] }>('import_sql', {
        id: connection.id,
        sessionId: sessionId.current,
        schema,
        path: file?.path,
        allowOtherDatabases: allowOther,
        onProgress,
      });
      setFile(null);
      return [`Importación terminada: ${s.statements} sentencias ejecutadas.`, ...s.notes];
    });

  const handleCancel = async () => {
    setIsCancelling(true);
    await invoke('cancel_query', { id: connection.id, sessionId: sessionId.current }).catch(() => undefined);
  };

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => e.key === 'Escape' && !busy && onClose();
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  const percent = progress && progress.total > 0 ? Math.min(100, (progress.done / progress.total) * 100) : 0;
  const title = isExport ? 'Exportar respaldo' : 'Importar archivo .sql';

  return (
    <div className="fixed inset-0 bg-black/60 flex items-center justify-center z-50 p-6">
      <div
        role="dialog"
        aria-modal="true"
        aria-label={title}
        className="w-full max-w-xl max-h-full bg-zinc-900 border border-zinc-700 rounded-xl shadow-2xl flex flex-col text-xs text-zinc-200"
      >
        <div className="flex items-center justify-between px-4 py-3 border-b border-zinc-800">
          <span className="text-sm font-semibold text-zinc-100">{title}</span>
          <button
            onClick={onClose}
            disabled={busy}
            aria-label="Cerrar"
            className="text-zinc-400 hover:text-zinc-200 disabled:opacity-40"
          >
            <X className="w-4 h-4" />
          </button>
        </div>

        <div className="flex-1 min-h-0 overflow-auto p-4 space-y-3 select-text">
          <div>
            {!isExport ? 'Se importará en: ' : connection.driver === 'postgres' ? 'Esquema: ' : 'Base: '}
            <strong className="text-emerald-300">{schema}</strong> · conexión{' '}
            <strong className="text-emerald-300">{connection.name}</strong>
          </div>

          {isExport && (
            <>
              <label className="flex items-center gap-2">
                <input type="checkbox" checked={data} disabled={busy} onChange={(e) => setData(e.target.checked)} />
                Incluir los datos (si no, solo la estructura)
              </label>
              <label className="flex items-start gap-2">
                <input
                  type="checkbox"
                  className="mt-0.5"
                  checked={replace}
                  disabled={busy}
                  onChange={(e) => setReplace(e.target.checked)}
                />
                <span>
                  Al restaurar, borrar y reemplazar lo que ya exista
                  <span className="block text-zinc-500">Añade DROP antes de cada tabla, vista y rutina.</span>
                </span>
              </label>
            </>
          )}

          {file && (
            <div className="p-3 bg-zinc-950 border border-zinc-800 rounded-lg space-y-1">
              <div className="font-mono break-all">{file.path}</div>
              <div className="text-zinc-400">
                {formatSize(file.size)} · {file.statements} sentencias
              </div>
            </div>
          )}
          {file && file.drops > 0 && (
            <div className="flex items-start gap-2 p-3 bg-amber-950/40 border border-amber-800 rounded-lg text-amber-200">
              <AlertTriangle className="w-4 h-4 shrink-0" />
              <span>El archivo tiene {file.drops} órdenes DROP: borra objetos que ya existan con esos nombres.</span>
            </div>
          )}
          {otherDatabases.length > 0 && (
            <label className="flex items-start gap-2 p-3 bg-rose-950/40 border border-rose-800 rounded-lg text-rose-200">
              <input
                type="checkbox"
                className="mt-0.5"
                checked={allowOther}
                disabled={busy}
                onChange={(e) => setAllowOther(e.target.checked)}
              />
              <span>
                El archivo elige otra base por su cuenta y no escribirá solo en {schema}:{' '}
                <strong>{otherDatabases.join(', ')}</strong>. Marca esta casilla para permitirlo.
              </span>
            </label>
          )}
          {!isExport && connection.driver === 'mysql' && file && (
            <p className="text-zinc-400">
              MySQL no permite deshacer una importación: si falla a mitad, lo anterior queda aplicado.
            </p>
          )}

          {phase === 'reading' && <p className="text-zinc-400">Revisando el archivo…</p>}
          {phase === 'working' && (
            <div className="space-y-1.5">
              <div className="h-1.5 bg-zinc-800 rounded overflow-hidden">
                <div className="h-full bg-emerald-500 transition-all" style={{ width: `${percent}%` }} />
              </div>
              <div className="text-zinc-400 truncate">
                {isCancelling ? 'Cancelando…' : (progress?.detail ?? 'Empezando…')}
              </div>
            </div>
          )}

          {error && (
            <div className="flex items-start gap-2 p-3 bg-rose-950/40 border border-rose-800 rounded-lg text-rose-200 whitespace-pre-wrap break-words">
              <AlertTriangle className="w-4 h-4 text-rose-400 shrink-0" />
              <span className="min-w-0">{error}</span>
            </div>
          )}
          {done && (
            <div className="flex items-start gap-2 p-3 bg-emerald-950/40 border border-emerald-800 rounded-lg text-emerald-200">
              <CheckCircle2 className="w-4 h-4 shrink-0" />
              <div className="min-w-0 space-y-1 break-words">
                {done.map((line, i) => (
                  <div key={i}>{line}</div>
                ))}
              </div>
            </div>
          )}
        </div>

        <div className="flex justify-end gap-2 px-4 py-3 border-t border-zinc-800">
          {phase === 'working' ? (
            <button
              onClick={handleCancel}
              disabled={isCancelling}
              className="px-3 py-1.5 bg-zinc-800 hover:bg-zinc-700 rounded transition disabled:opacity-40"
            >
              Cancelar
            </button>
          ) : (
            <button
              onClick={onClose}
              disabled={busy}
              className="px-3 py-1.5 bg-zinc-800 hover:bg-zinc-700 rounded transition disabled:opacity-40"
            >
              Cerrar
            </button>
          )}
          {!isExport && (
            <button
              onClick={handlePick}
              disabled={busy}
              className="px-3 py-1.5 bg-zinc-800 hover:bg-zinc-700 rounded transition disabled:opacity-40"
            >
              {file ? 'Elegir otro' : 'Elegir archivo…'}
            </button>
          )}
          {(isExport || file) && (
            <button
              onClick={isExport ? handleExport : handleImport}
              disabled={busy || (otherDatabases.length > 0 && !allowOther)}
              className="px-3 py-1.5 bg-emerald-600 hover:bg-emerald-500 text-white font-medium rounded transition disabled:opacity-40"
            >
              {isExport ? 'Guardar como…' : `Importar en ${schema}`}
            </button>
          )}
        </div>
      </div>
    </div>
  );
};
