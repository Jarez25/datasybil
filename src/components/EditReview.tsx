import React from 'react';
import { AlertTriangle, Check, X } from 'lucide-react';

interface Props {
  sql: string[];
  connectionName: string;
  error: string | null;
  isApplying: boolean;
  onApply: () => void;
  onCancelApply: () => void;
  onClose: () => void;
}

/** Muestra el SQL exacto antes de aplicar los cambios de la cuadrícula. */
export const EditReview: React.FC<Props> = ({
  sql,
  connectionName,
  error,
  isApplying,
  onApply,
  onCancelApply,
  onClose,
}) => (
  <div className="fixed inset-0 bg-black/60 flex items-center justify-center z-50 p-6">
    <div
      role="dialog"
      aria-modal="true"
      aria-label="Revisar cambios"
      className="w-full max-w-3xl max-h-full bg-zinc-900 border border-zinc-700 rounded-xl shadow-2xl flex flex-col text-xs"
    >
      <div className="flex items-center justify-between px-4 py-3 border-b border-zinc-800">
        <span className="text-sm font-semibold text-zinc-100">
          Revisar cambios ({sql.length}) en {connectionName}
        </span>
        <button
          onClick={onClose}
          disabled={isApplying}
          aria-label="Cerrar"
          className="text-zinc-400 hover:text-zinc-200 disabled:opacity-40"
        >
          <X className="w-4 h-4" />
        </button>
      </div>
      <pre className="flex-1 min-h-0 overflow-auto p-4 font-mono text-zinc-200 whitespace-pre-wrap break-words select-text">
        {sql.join('\n')}
      </pre>
      {error && (
        <div className="mx-4 mb-3 flex items-start gap-2 p-3 max-h-40 overflow-auto bg-rose-950/40 border border-rose-800 rounded-lg text-rose-200 whitespace-pre-wrap select-text">
          <AlertTriangle className="w-4 h-4 text-rose-400 shrink-0" />
          <span>{error}</span>
        </div>
      )}
      <div className="flex items-center justify-between gap-3 px-4 py-3 border-t border-zinc-800">
        <span className="text-zinc-400">Se aplican todos o ninguno.</span>
        <div className="flex gap-2">
          <button
            onClick={isApplying ? onCancelApply : onClose}
            className="px-3 py-1.5 bg-zinc-800 hover:bg-zinc-700 text-zinc-200 rounded transition"
          >
            {isApplying ? 'Cancelar' : 'Volver'}
          </button>
          <button
            autoFocus
            onClick={onApply}
            disabled={isApplying}
            className="flex items-center gap-1.5 px-3 py-1.5 bg-emerald-600 hover:bg-emerald-500 text-white font-medium rounded transition disabled:opacity-40"
          >
            <Check className="w-3.5 h-3.5" />
            {isApplying ? 'Aplicando…' : 'Aplicar'}
          </button>
        </div>
      </div>
    </div>
  </div>
);
