import { Dispatch, SetStateAction, useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { getCurrentWindow } from '@tauri-apps/api/window';
import type { ConnectionConfig, QueryTab, SqlFile, Workspace } from './types';
import { countEdits } from './utils/edits';
import { fromWorkspace, refreshFromFile, toWorkspace } from './utils/workspace';

interface Loaded {
  workspace: Workspace | null;
  owner: boolean;
  warning: string | null;
}

/**
 * Recupera las pestañas al abrir y las va guardando. Devuelve `false` hasta
 * tenerlas: antes no se debe mostrar el editor.
 */
export function useWorkspace(
  tabs: QueryTab[],
  activeTabId: string,
  setTabs: Dispatch<SetStateAction<QueryTab[]>>,
  setActiveTabId: (id: string) => void
): boolean {
  const [ready, setReady] = useState(false);
  const current = useRef({ tabs, activeTabId });
  current.current = { tabs, activeTabId };
  const started = useRef(false);
  /** Solo la primera ventana guarda; tampoco si no se pudieron leer. */
  const canSave = useRef(false);
  const timer = useRef<number>(undefined);
  const lastSaved = useRef('');
  /** Pestañas que no se conservarán, según el último guardado. */
  const lost = useRef<string[]>([]);
  const queue = useRef<Promise<void>>(Promise.resolve());

  /** En fila: un guardado viejo no puede acabar después de uno nuevo. */
  const save = (): Promise<void> => {
    const next = queue.current.then(async () => {
      const workspace = toWorkspace(current.current.tabs, current.current.activeTabId);
      const text = JSON.stringify(workspace);
      if (text === lastSaved.current) return;
      lost.current = await invoke<string[]>('save_workspace', { workspace });
      lastSaved.current = text;
    });
    queue.current = next.catch(() => undefined);
    return next;
  };

  const restore = async () => {
    let connections: Promise<ConnectionConfig[]> | null = null;
    try {
      const loaded = await invoke<Loaded>('load_workspace');
      canSave.current = loaded.owner;
      if (loaded.warning) window.alert(loaded.warning);
      const restored = loaded.workspace && fromWorkspace(loaded.workspace);
      if (restored) {
        setTabs(restored.tabs);
        setActiveTabId(restored.active);
        connections = invoke<ConnectionConfig[]>('get_saved_connections');
        for (const saved of loaded.workspace!.tabs) {
          if (!saved.file) continue;
          // Sin esperar: puede estar en una unidad de red que no responde.
          invoke<SqlFile>('open_sql_file', { path: saved.file.path })
            .catch(() => null)
            .then((disk) =>
              setTabs((prev) => prev.map((t) => (t.id === saved.id ? refreshFromFile(t, saved, disk) : t)))
            );
        }
        // Una conexión que ya no existe se elige a mano: no se supone otra.
        const ids = new Set(restored.tabs.map((t) => t.connectionId));
        connections
          .then((known) => {
            known.forEach((c) => ids.delete(c.id));
            setTabs((prev) =>
              prev.map((t) =>
                ids.has(t.connectionId) && t.connectionId === restored.tabs.find((r) => r.id === t.id)?.connectionId
                  ? { ...t, connectionId: null }
                  : t
              )
            );
          })
          .catch(() => undefined);
      }
    } catch (err) {
      window.alert(`${err}\n\nEn esta sesión las pestañas no se conservarán.`);
    }
    setReady(true);
  };

  useEffect(() => {
    if (started.current) return;
    started.current = true;
    void restore();
  }, []);

  useEffect(() => {
    if (!ready || !canSave.current || timer.current !== undefined) return;
    timer.current = window.setTimeout(() => {
      timer.current = undefined;
      save().catch((err) => console.error(err));
    }, 700);
  }, [ready, tabs, activeTabId]);

  useEffect(() => {
    const unlisten = getCurrentWindow().onCloseRequested(async (event) => {
      const problems: string[] = [];
      const { tabs } = current.current;
      const titles = (list: QueryTab[]) => list.map((t) => `«${t.title}»`).join(', ');
      if (canSave.current) {
        try {
          // Un disco que no responde no debe impedir cerrar.
          await Promise.race([
            save(),
            new Promise((_, reject) => setTimeout(() => reject('El disco no responde.'), 5000)),
          ]);
          const secret = tabs.filter((t) => lost.current.includes(t.id));
          if (secret.length > 0) {
            problems.push(`El texto de ${titles(secret)}: lleva una contraseña y no se guarda en este equipo.`);
          }
        } catch (err) {
          problems.push(`Los últimos cambios de las pestañas. ${err}`);
        }
      } else if (tabs.some((t) => t.sql.trim() !== '' && t.file === undefined) || tabs.some((t) => t.file && t.savedSql !== t.sql)) {
        problems.push('Las pestañas de esta ventana: solo se conservan las de la primera que se abrió.');
      }
      const edited = tabs.filter((t) => countEdits(t.edits) > 0);
      if (edited.length > 0) problems.push(`Cambios sin aplicar en los datos de ${titles(edited)}.`);
      if (problems.length > 0 && !window.confirm(`Al cerrar se perderá:\n\n• ${problems.join('\n• ')}\n\n¿Cerrar?`)) {
        event.preventDefault();
      }
    });
    return () => void unlisten.then((stop) => stop());
  }, []);

  return ready;
}
