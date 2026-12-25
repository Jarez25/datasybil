import { useEffect, useRef, useState } from 'react';
import { Channel, invoke } from '@tauri-apps/api/core';
import { getVersion } from '@tauri-apps/api/app';
import { getCurrentWindow } from '@tauri-apps/api/window';

interface Available {
  version: string;
  notes: string | null;
  installable: boolean;
}

export interface Updates {
  version: string;
  available: Available | null;
  /** Resultado de buscar a mano, o error. */
  message: string | null;
  /** Porcentaje descargado; `null` si no se está descargando. */
  progress: number | null;
  /** Ya descargada: se instala al cerrar. */
  ready: boolean;
  check: () => void;
  install: () => void;
  dismiss: () => void;
}

const EVERY = 24 * 60 * 60 * 1000;

export function useUpdates(): Updates {
  const [version, setVersion] = useState('');
  const [available, setAvailable] = useState<Available | null>(null);
  const [message, setMessage] = useState<string | null>(null);
  const [progress, setProgress] = useState<number | null>(null);
  const [ready, setReady] = useState(false);
  /** Descargando o lista: buscar otra vez no debe estorbar. */
  const busy = useRef(false);
  const dismissed = useRef('');

  const search = async (byHand: boolean) => {
    if (busy.current) return;
    if (byHand) setMessage('Buscando actualizaciones…');
    try {
      const found = await invoke<Available | null>('check_update');
      if (busy.current) return;
      // Lo que se descartó no se vuelve a ofrecer solo hasta abrir de nuevo.
      setAvailable(found && (byHand || found.version !== dismissed.current) ? found : null);
      if (byHand) setMessage(found ? null : 'Ya tienes la última versión.');
    } catch (err) {
      // Sin red al abrir no hay nada que avisar.
      if (byHand) setMessage(String(err));
    }
  };

  useEffect(() => {
    getVersion().then(setVersion).catch(() => undefined);
    const first = window.setTimeout(() => void search(false), 3000);
    const timer = window.setInterval(() => void search(false), EVERY);
    return () => {
      window.clearTimeout(first);
      window.clearInterval(timer);
    };
  }, []);

  const install = async () => {
    if (!ready) {
      if (busy.current) return;
      busy.current = true;
      setMessage(null);
      setProgress(0);
      const onProgress = new Channel<{ done: number; total: number }>();
      onProgress.onmessage = (p) => p.total > 0 && setProgress(Math.min(100, Math.round((p.done / p.total) * 100)));
      try {
        await invoke('download_update', { onProgress });
        setReady(true);
      } catch (err) {
        busy.current = false;
        setMessage(String(err));
        return;
      } finally {
        setProgress(null);
      }
    }
    // El cierre normal: guarda las pestañas y pregunta si algo se perdería.
    await getCurrentWindow().close();
  };

  return {
    version,
    available,
    message,
    progress,
    ready,
    check: () => void search(true),
    install: () => void install(),
    dismiss: () => {
      if (available) dismissed.current = available.version;
      setAvailable(null);
      setMessage(null);
    },
  };
}
