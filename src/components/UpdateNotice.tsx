import React from 'react';
import { openUrl } from '@tauri-apps/plugin-opener';
import { ArrowUpCircle, X } from 'lucide-react';
import type { Updates } from '../useUpdates';

const DOWNLOAD_PAGE = 'https://landing-nu-three-87.vercel.app/#descargar';

export const UpdateNotice: React.FC<{ updates: Updates }> = ({ updates }) => {
  const { available, message, progress, ready, version } = updates;
  if (!available && !message) return null;
  const downloading = progress !== null;

  return (
    <div
      role="status"
      className="flex items-center gap-3 px-4 py-2 bg-emerald-950/60 border-b border-emerald-800/60 text-xs text-emerald-100 shrink-0"
    >
      <ArrowUpCircle className="w-4 h-4 text-emerald-400 shrink-0" />
      <div className="flex-1 min-w-0 break-words">
        {available && (
          <div>
            {ready ? (
              <>DataSybil {available.version} está descargado y se instalará al cerrar.</>
            ) : (
              <>
                <strong>DataSybil {available.version}</strong> está disponible (tienes la {version}).
              </>
            )}
            {available.notes && <span className="block text-emerald-200/70 line-clamp-2">{available.notes}</span>}
          </div>
        )}
        {message && <div>{message}</div>}
      </div>
      {available && (
        <button
          onClick={available.installable ? updates.install : () => void openUrl(DOWNLOAD_PAGE)}
          disabled={downloading}
          className="shrink-0 px-3 py-1 bg-emerald-600 hover:bg-emerald-500 text-white font-medium rounded transition disabled:opacity-60"
        >
          {downloading
            ? `Descargando… ${progress}%`
            : available.installable
              ? 'Actualizar y reiniciar'
              : 'Ir a la descarga'}
        </button>
      )}
      {!downloading && !ready && (
        <button onClick={updates.dismiss} aria-label="Cerrar aviso" title="Ahora no" className="shrink-0 text-emerald-300 hover:text-white">
          <X className="w-4 h-4" />
        </button>
      )}
    </div>
  );
};
