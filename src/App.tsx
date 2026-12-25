import { useState, useEffect, useRef } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  ConnectionConfig,
  DatabaseMetadata,
  EditChange,
  EditColumn,
  EditSource,
  HistoryEntry,
  QueryResult,
  QueryTab,
  RoutineMetadata,
  SqlFile,
  SshHostKey,
  TabFile,
  TableMetadata,
} from './types';
import { extractStatements } from './utils/sqlParser';
import { countEdits, noEdits, toChanges } from './utils/edits';
import { fileName, isDirty, samePath } from './utils/workspace';
import { useWorkspace } from './useWorkspace';
import { useUpdates } from './useUpdates';
import { Sidebar, FormulaType } from './components/Sidebar';
import { NewConnectionModal } from './components/NewConnectionModal';
import { SqlEditor } from './components/SqlEditor';
import { ResultsGrid } from './components/ResultsGrid';
import { HistoryPanel } from './components/HistoryPanel';
import { EditReview } from './components/EditReview';
import { BackupDialog } from './components/BackupDialog';
import { StructureView } from './components/StructureView';
import { TableDesigner } from './components/TableDesigner';
import { UpdateNotice } from './components/UpdateNotice';
import {
  Play,
  Plus,
  X,
  AlertTriangle,
  CheckCircle2,
  Database,
  Terminal,
  Table as TableIcon,
  Sparkles,
  Calculator,
  ChevronDown,
  Square,
  History as HistoryIcon,
  FolderOpen,
  Save,
  SaveAll,
} from 'lucide-react';
import './App.css';

export function App() {
  const [connections, setConnections] = useState<ConnectionConfig[]>([]);
  const [metadataMap, setMetadataMap] = useState<Record<string, DatabaseMetadata>>({});
  const [isNewConnModalOpen, setIsNewConnModalOpen] = useState(false);
  const [designing, setDesigning] = useState<{ table?: string; schema: string; connectionId: string } | null>(null);
  const [editingConnection, setEditingConnection] = useState<ConnectionConfig | null>(null);
  const [isDemoLoading, setIsDemoLoading] = useState(false);
  const [isFormulasDropdownOpen, setIsFormulasDropdownOpen] = useState(false);
  const [activeCursorQuery, setActiveCursorQuery] = useState<string>('');
  const [isRunMenuOpen, setIsRunMenuOpen] = useState(false);

  // Tabs state
  const [tabs, setTabs] = useState<QueryTab[]>([
    {
      id: 'tab-1',
      title: 'Consola 1',
      sql: `-- Bienvenido a DataSybil - Gestor de Bases de Datos en Rust\n-- Puedes ejecutar consultas SQL con Ctrl + Enter o haciendo clic en 'Ejecutar'.\n\nSELECT * FROM users;\n`,
      connectionId: null,
      result: null,
      isExecuting: false,
      error: null,
    },
  ]);
  const [activeTabId, setActiveTabId] = useState<string>('tab-1');
  const [bottomTab, setBottomTab] = useState<'results' | 'messages' | 'history'>('results');
  const [history, setHistory] = useState<HistoryEntry[]>([]);
  const [review, setReview] = useState<{
    tabId: string;
    source: EditSource;
    changes: EditChange[];
    sql: string[];
    error: string | null;
    isApplying: boolean;
  } | null>(null);

  const [backup, setBackup] = useState<{ mode: 'export' | 'import'; schema: string; connectionId: string } | null>(null);
  const [structure, setStructure] = useState<{ schema: string; table: string; connectionId: string } | null>(null);
  const designingConnection = connections.find((c) => c.id === designing?.connectionId);
  const backupConnection = connections.find((c) => c.id === backup?.connectionId);

  const activeTab = tabs.find((t) => t.id === activeTabId) || tabs[0];
  // La conexión pertenece a la pestaña: lo que muestra la cabecera es siempre
  // donde se ejecuta.
  const activeConnectionId = activeTab.connectionId;
  // Pestañas ejecutando ahora y en qué conexión (bloqueo inmediato, antes del
  // siguiente render).
  const runningTabs = useRef(new Map<string, string>());
  const cancelRequested = useRef(new Set<string>());
  const tabsRef = useRef(tabs);
  tabsRef.current = tabs;
  const connectionsRef = useRef(connections);
  connectionsRef.current = connections;

  const workspaceReady = useWorkspace(tabs, activeTabId, setTabs, setActiveTabId);
  const savingFiles = useRef(new Set<string>());

  const updateTab = (tabId: string, changes: Partial<QueryTab>) =>
    setTabs((prev) => prev.map((t) => (t.id === tabId ? { ...t, ...changes } : t)));

  const showTabError = (tabId: string, error: string) => {
    updateTab(tabId, { error, messages: [], isExecuting: false });
    setBottomTab('messages');
  };

  const [connectingIds, setConnectingIds] = useState<Record<string, boolean>>({});

  // Al abrir solo se listan las conexiones guardadas: ni se conecta ni se elige
  // ninguna, y la demo se carga únicamente si se pide.
  useEffect(() => {
    loadInitialConnections();
    invoke<HistoryEntry[]>('get_history')
      .then((saved) => setHistory((prev) => [...prev, ...saved]))
      .catch((err) => console.error('No se pudo leer el historial:', err));
  }, []);

  const addToHistory = async (connectionId: string, sql: string, ok: boolean, summary: string) => {
    const entry: HistoryEntry = {
      at: Date.now(),
      connection_id: connectionId,
      connection_name: connectionsRef.current.find((c) => c.id === connectionId)?.name ?? connectionId,
      sql: sql.trim(),
      ok,
      summary: summary.split('\n')[0].slice(0, 200),
    };
    try {
      // `false`: lleva una contraseña o es enorme; no se conserva.
      if (await invoke<boolean>('add_history', { entry })) {
        setHistory((prev) => [entry, ...prev].slice(0, 1000));
      }
    } catch (err) {
      console.error('No se pudo guardar el historial:', err);
    }
  };

  /** Avisa y devuelve `true` si la pestaña tiene cambios que se perderían. */
  const blockedByEdits = (tab: QueryTab | undefined): boolean => {
    const count = countEdits(tab?.edits);
    if (!tab || count === 0) return false;
    updateTab(tab.id, {
      editNotice: `Aplica o descarta antes ${count === 1 ? 'el cambio pendiente' : `los ${count} cambios pendientes`}.`,
    });
    setActiveTabId(tab.id);
    setBottomTab('results');
    return true;
  };

  /** Cancela lo que ejecuta la pestaña y no deja empezar la sentencia siguiente. */
  const handleCancel = async (tabId: string) => {
    cancelRequested.current.add(tabId);
    // Entre dos sentencias no hay nada que cancelar: se reintenta por si la
    // siguiente ya había salido.
    while (runningTabs.current.has(tabId)) {
      const id = runningTabs.current.get(tabId);
      const sent = await invoke<boolean>('cancel_query', { id, sessionId: tabId }).catch(() => false);
      if (sent) return;
      await new Promise((resolve) => setTimeout(resolve, 200));
    }
  };

  const loadInitialConnections = async () => {
    try {
      const saved: ConnectionConfig[] = await invoke('get_saved_connections');
      setConnections(saved);
    } catch (err) {
      console.error('Failed to load saved connections:', err);
      showTabError(activeTabId, `No se pudieron cargar las conexiones guardadas: ${err}`);
    }
  };

  /** Conecta; si el servidor SSH es nuevo, pide antes confirmar su identidad. */
  const connectDb = async (config: ConnectionConfig): Promise<string> => {
    const unknownHost = 'ssh-host-desconocido:';
    try {
      return await invoke<string>('connect_db', { config });
    } catch (err) {
      if (typeof err !== 'string' || !err.startsWith(unknownHost)) throw err;
      const key: SshHostKey = JSON.parse(err.slice(unknownHost.length));
      const accepted = window.confirm(
        `Es la primera vez que te conectas al servidor SSH ${key.host}:${key.port}.\n\n` +
          `Su identidad es:\n${key.fingerprint}\n\n` +
          'Compárala con la que te dé el administrador del servidor. ¿Confías en él y quieres conectar?'
      );
      if (!accepted) throw 'No se aceptó la identidad del servidor SSH; no se envió ninguna contraseña.';
      await invoke('trust_ssh_host', { key });
      return await invoke<string>('connect_db', { config });
    }
  };

  const activateAndConnect = async (config: ConnectionConfig) => {
    const id = config.id;
    setConnectingIds((prev) => ({ ...prev, [id]: true }));
    try {
      const isActive: boolean = await invoke('is_connection_active', { id });
      if (!isActive) {
        await connectDb(config);
      }
      const meta: DatabaseMetadata = await invoke('get_schema_metadata', { id });
      setMetadataMap((prev) => ({ ...prev, [id]: meta }));
    } catch (err) {
      console.error(`Error conectando a ${config.name}:`, err);
      // Se muestra en las pestañas que usan esta conexión.
      setTabs((prev) =>
        prev.map((t) =>
          t.connectionId === id ? { ...t, error: `No se pudo conectar a ${config.name}: ${err}`, messages: [] } : t
        )
      );
      setBottomTab('messages');
    } finally {
      setConnectingIds((prev) => ({ ...prev, [id]: false }));
    }
  };

  const handleSelectConnection = (id: string) => {
    setTabs((prev) =>
      prev.map((t) => (t.id === activeTabId ? { ...t, connectionId: id } : t))
    );
    const conn = connections.find((c) => c.id === id);
    if (conn) {
      activateAndConnect(conn);
    }
  };

  const handleLoadDemo = async () => {
    setIsDemoLoading(true);
    try {
      const demoId: string = await invoke('create_demo_sqlite');
      const demoConfig: ConnectionConfig = {
        id: demoId,
        name: 'Demo Store (SQLite)',
        driver: 'sqlite',
        file_path: ':memory:',
      };

      setConnections((prev) => {
        if (prev.some((c) => c.id === demoId)) return prev;
        return [demoConfig, ...prev];
      });

      // Fetch metadata
      const meta: DatabaseMetadata = await invoke('get_schema_metadata', { id: demoId });
      setMetadataMap((prev) => ({ ...prev, [demoId]: meta }));

      // Update active tab to point to demo connection
      setTabs((prev) =>
        prev.map((t) =>
          t.id === activeTabId
            ? {
                ...t,
                connectionId: demoId,
              }
            : t
        )
      );

      // Execute initial sample query
      handleExecuteQuery(demoId, 'SELECT * FROM users LIMIT 50;', activeTabId, false);
    } catch (err) {
      console.error('Failed to load demo SQLite database:', err);
    } finally {
      setIsDemoLoading(false);
    }
  };

  /** Las contraseñas ya están en el almacén seguro: no se guardan en la interfaz. */
  const rememberConnection = (config: ConnectionConfig) => {
    const clean: ConnectionConfig = {
      ...config,
      password: undefined,
      ssh: config.ssh && { ...config.ssh, password: undefined },
    };
    setConnections((prev) =>
      prev.some((c) => c.id === clean.id) ? prev.map((c) => (c.id === clean.id ? clean : c)) : [...prev, clean]
    );
  };

  const forgetMetadata = (id: string) =>
    setMetadataMap((prev) => {
      const copy = { ...prev };
      delete copy[id];
      return copy;
    });

  /** Si la conexión nueva falla, la guardada y sus sesiones siguen como estaban. */
  const handleSaveEdited = async (config: ConnectionConfig, connect: boolean) => {
    if (connect) await connectDb(config);
    try {
      await invoke('save_connection', { config });
    } catch (err) {
      if (connect) {
        await invoke('disconnect_db', { id: config.id }).catch(() => undefined);
        forgetMetadata(config.id);
      }
      throw err;
    }
    rememberConnection(config);
    if (connect) {
      const meta: DatabaseMetadata = await invoke('get_schema_metadata', { id: config.id });
      setMetadataMap((prev) => ({ ...prev, [config.id]: meta }));
    } else {
      // Falla si no estaba conectada, y da igual.
      await invoke('disconnect_db', { id: config.id }).catch(() => undefined);
      forgetMetadata(config.id);
    }
  };

  const handleConnect = async (config: ConnectionConfig) => {
    const connId = await connectDb(config);
    const finalConfig = { ...config, id: connId };

    // Persist to native storage
    try {
      await invoke('save_connection', { config: finalConfig });
    } catch (err) {
      await invoke('disconnect_db', { id: connId }).catch(() => undefined);
      throw err;
    }

    rememberConnection(finalConfig);

    // Fetch schema metadata
    const meta: DatabaseMetadata = await invoke('get_schema_metadata', { id: connId });
    setMetadataMap((prev) => ({ ...prev, [connId]: meta }));

    // Link active tab to new connection
    setTabs((prev) =>
      prev.map((t) => (t.id === activeTabId ? { ...t, connectionId: connId } : t))
    );
  };

  const handleDeleteConnection = async (id: string) => {
    try {
      if (id !== 'demo-sqlite') {
        await invoke('delete_saved_connection', { id });
      } else {
        await invoke('disconnect_db', { id });
      }

      setConnections((prev) => prev.filter((c) => c.id !== id));
      forgetMetadata(id);

      // Las pestañas que la usaban quedan sin conexión: cambiarlas a otra en
      // silencio podría ejecutar en una base que no es la esperada.
      setTabs((prev) => prev.map((t) => (t.connectionId === id ? { ...t, connectionId: null } : t)));
    } catch (err) {
      console.error('Error al eliminar la conexión:', err);
    }
  };

  const handleRefreshMetadata = async (id: string) => {
    const conn = connections.find((c) => c.id === id);
    if (conn) {
      await activateAndConnect(conn);
    }
  };

  /** Un resultado nuevo descarta la edición del anterior. */
  const shownFields = (result: QueryResult, id: string, sessionId: string, sql: string): Partial<QueryTab> => ({
    result,
    resultKey: Date.now() + Math.random(),
    resultSource: {
      id,
      session_id: sessionId,
      epoch: result.epoch,
      sql,
      columns: result.columns.map((c) => c.name),
    },
    editColumns: undefined,
    edits: undefined,
    editNotice: null,
  });

  const prepareEdit = async (tab: QueryTab): Promise<EditColumn[] | null> => {
    try {
      const editColumns = await invoke<EditColumn[]>('prepare_edit', { source: tab.resultSource });
      updateTab(tab.id, { editColumns });
      return editColumns;
    } catch (err) {
      updateTab(tab.id, { editNotice: String(err) });
      return null;
    }
  };

  const handleReviewEdits = async (tab: QueryTab) => {
    if (!tab.resultSource || !tab.edits || !tab.result) return;
    const source = tab.resultSource;
    const changes = toChanges(tab.edits, tab.result.rows);
    try {
      const sql = await invoke<string[]>('preview_edits', { source, changes });
      updateTab(tab.id, { editNotice: null });
      setReview({ tabId: tab.id, source, changes, sql, error: null, isApplying: false });
    } catch (err) {
      updateTab(tab.id, { editNotice: String(err) });
    }
  };

  const handleApplyEdits = async () => {
    if (!review || runningTabs.current.has(review.tabId)) return;
    const { tabId, source, changes, sql } = review;
    runningTabs.current.set(tabId, source.id);
    cancelRequested.current.delete(tabId);
    updateTab(tabId, { isExecuting: true });
    setReview({ ...review, isApplying: true, error: null });
    try {
      const done = await invoke<{ applied: number; pending_commit: boolean }>('apply_edits', {
        source,
        changes,
        reviewed: sql,
      });
      const summary =
        `${done.applied} ${done.applied === 1 ? 'cambio aplicado' : 'cambios aplicados'}` +
        (done.pending_commit ? ' en tu transacción abierta: falta COMMIT.' : '.');
      updateTab(tabId, { edits: undefined, editNotice: summary, messages: [summary], error: null });
      setReview(null);
      addToHistory(source.id, sql.join('\n'), true, summary);
      // Se relee para mostrar lo que quedó guardado de verdad.
      try {
        const result = await invoke<QueryResult>('execute_query', {
          id: source.id,
          sessionId: tabId,
          sql: source.sql,
        });
        updateTab(tabId, { result, resultSource: { ...source, epoch: result.epoch } });
      } catch (err) {
        updateTab(tabId, { editNotice: `${summary} No se pudo refrescar el resultado: ${err}` });
      }
    } catch (err) {
      setReview({ ...review, isApplying: false, error: String(err) });
      addToHistory(source.id, sql.join('\n'), false, String(err));
    } finally {
      runningTabs.current.delete(tabId);
      cancelRequested.current.delete(tabId);
      updateTab(tabId, { isExecuting: false });
    }
  };

  const openFromHistory = (entry: HistoryEntry) => {
    const id = `tab-${Date.now()}`;
    const exists = connections.some((c) => c.id === entry.connection_id);
    setTabs((prev) => [
      ...prev,
      {
        id,
        title: 'Historial',
        sql: entry.sql,
        // Si esa conexión ya no existe, se elige a mano: no se supone otra.
        connectionId: exists ? entry.connection_id : null,
        result: null,
        isExecuting: false,
        error: null,
      },
    ]);
    setActiveTabId(id);
  };

  /**
   * Ejecuta `overrideSql` (o todo el script) en la sesión propia de la pestaña.
   * Un texto vacío significa que el cursor no está sobre ninguna consulta.
   * Varias sentencias se ejecutan en orden y se detienen en el primer error.
   */
  const handleExecuteQuery = async (
    targetConnId?: string,
    overrideSql?: string,
    tabId: string = activeTabId,
    record = true
  ) => {
    const tab = tabsRef.current.find((t) => t.id === tabId);
    const connId = targetConnId ?? tab?.connectionId ?? null;
    if (!connId) {
      showTabError(tabId, 'Por favor selecciona o crea una conexión antes de ejecutar.');
      return;
    }
    if (runningTabs.current.has(tabId) || blockedByEdits(tab)) return;

    const conn = connectionsRef.current.find((c) => c.id === connId);
    const querySql = overrideSql ?? tab?.sql ?? '';
    const statements = extractStatements(querySql, conn?.driver ?? null);
    if (statements.length === 0) {
      showTabError(
        tabId,
        overrideSql === ''
          ? 'El cursor no está sobre ninguna consulta. Colócalo dentro de la consulta o selecciona el texto a ejecutar.'
          : 'No hay ninguna consulta para ejecutar.'
      );
      return;
    }

    runningTabs.current.set(tabId, connId);
    cancelRequested.current.delete(tabId);
    updateTab(tabId, { isExecuting: true, error: null, messages: [] });

    const messages: string[] = [];
    let shown: QueryResult | null = null;
    let shownSql = '';
    let summary = '';
    let error: string | null = null;
    try {
      const isActive: boolean = await invoke('is_connection_active', { id: connId });
      if (!isActive) {
        if (!conn) throw 'La conexión no existe.';
        await activateAndConnect(conn);
        if (!(await invoke<boolean>('is_connection_active', { id: connId }))) {
          throw `No se pudo conectar a ${conn.name}.`;
        }
      }

      for (const [index, statement] of statements.entries()) {
        const label = statements.length > 1 ? `[${index + 1}/${statements.length}] ` : '';
        const preview = statement.sql.replace(/\s+/g, ' ').slice(0, 80);
        try {
          if (cancelRequested.current.has(tabId)) throw 'Consulta cancelada.';
          const result = await invoke<QueryResult>('execute_query', {
            id: connId,
            sessionId: tabId,
            sql: statement.sql,
          });
          summary = `${
            result.columns.length > 0
              ? `${result.rows.length} filas`
              : `${result.rows_affected} filas afectadas`
          } (${result.execution_time_ms} ms)`;
          messages.push(`${label}${preview} → ${summary}`);
          if (result.notice) messages.push(`   ${result.notice}`);
          // Se muestra el último resultado con filas; si no hay, el último.
          if (result.columns.length > 0 || !shown || shown.columns.length === 0) {
            shown = result;
            shownSql = statement.sql;
          }
        } catch (err) {
          error =
            statements.length > 1
              ? `Error en la sentencia ${index + 1} de ${statements.length} (${preview}):\n${err}`
              : String(err);
          if (index + 1 < statements.length) {
            messages.push(`Se detuvo la ejecución: ${statements.length - index - 1} sentencias no se ejecutaron.`);
          }
          break;
        }
      }
    } catch (err) {
      error = typeof err === 'string' ? err : (err as Error)?.message || 'Error desconocido al ejecutar la consulta';
    }

    runningTabs.current.delete(tabId);
    if (cancelRequested.current.delete(tabId) && !error) {
      messages.push('La consulta terminó antes de poder cancelarla.');
    }
    updateTab(tabId, {
      isExecuting: false,
      error,
      messages,
      ...(shown ? shownFields(shown, connId, tabId, shownSql) : {}),
    });
    if (record) {
      addToHistory(connId, querySql, !error, error ?? summary);
    }
    if (tabId === activeTabId || !tabsRef.current.some((t) => t.id === activeTabId)) {
      setBottomTab(error || !shown || shown.columns.length === 0 ? 'messages' : 'results');
    }
  };

  /** Abre una pestaña para una tabla; reutiliza la activa si es de otra tabla y no se editó. */
  const openQueryTab = (connId: string, title: string, sql: string): string => {
    const current = tabsRef.current.find((t) => t.id === activeTabId);
    const reusable =
      current &&
      !current.isExecuting &&
      countEdits(current.edits) === 0 &&
      !current.file &&
      current.generatedSql !== undefined &&
      current.generatedSql === current.sql &&
      current.connectionId === connId;
    const tabId = reusable ? current.id : `tab-${Date.now()}`;
    const fields = { title, sql, generatedSql: sql, connectionId: connId };
    if (reusable) {
      updateTab(tabId, fields);
    } else {
      setTabs((prev) => [
        ...prev,
        { id: tabId, ...fields, result: null, isExecuting: false, error: null },
      ]);
    }
    setActiveTabId(tabId);
    return tabId;
  };

  const getQuotedIdentifier = (driver: string, tableName: string, schemaName?: string) => {
    if (driver === 'mysql') {
      return schemaName ? `\`${schemaName}\`.\`${tableName}\`` : `\`${tableName}\``;
    } else if (driver === 'postgres') {
      return schemaName ? `"${schemaName}"."${tableName}"` : `"${tableName}"`;
    } else {
      return `"${tableName}"`;
    }
  };

  const handleSelectTableForQuery = (
    table: TableMetadata,
    schemaName: string | undefined,
    connId: string
  ) => {
    if (!table || !table.name) return;
    const currentConn = connections.find((c) => c.id === connId);
    const driver = currentConn?.driver || 'sqlite';
    const tableId = getQuotedIdentifier(driver, table.name, schemaName);
    const sql = `SELECT * FROM ${tableId} LIMIT 100;`;

    const tabId = openQueryTab(connId, table.name, sql);
    handleExecuteQuery(connId, sql, tabId);
  };

  const handleSelectFormula = (
    formula: FormulaType,
    table: TableMetadata,
    schemaName: string | undefined,
    connId: string
  ) => {
    if (!table || !table.name) return;
    const currentConn = connections.find((c) => c.id === connId);
    const driver = currentConn?.driver || 'sqlite';
    const tableId = getQuotedIdentifier(driver, table.name, schemaName);

    let sql = '';
    if (formula === 'count') {
      sql = `SELECT COUNT(*) AS total_lineas FROM ${tableId};`;
    } else if (formula === 'select') {
      sql = `SELECT * FROM ${tableId} LIMIT 100;`;
    } else if (formula === 'latest') {
      sql = `SELECT * FROM ${tableId} ORDER BY 1 DESC LIMIT 100;`;
    } else if (formula === 'describe') {
      if (driver === 'mysql') {
        sql = `DESCRIBE ${tableId};`;
      } else if (driver === 'postgres') {
        sql = `SELECT column_name, data_type, is_nullable FROM information_schema.columns WHERE table_name = '${table.name}';`;
      } else {
        sql = `PRAGMA table_info("${table.name}");`;
      }
    } else if (formula === 'insert') {
      const cols = table.columns
        .filter((c) => !c.is_primary_key)
        .map((c) => (driver === 'mysql' ? `\`${c.name}\`` : `"${c.name}"`));
      const placeholders = cols.map(() => `'valor'`);
      sql = `INSERT INTO ${tableId} (${cols.join(', ')})\nVALUES (${placeholders.join(', ')});`;
    }

    const tabId = openQueryTab(connId, `${table.name} (${formula})`, sql);
    if (formula !== 'insert') {
      handleExecuteQuery(connId, sql, tabId);
    }
  };

  /** Abre en una pestaña el código o la llamada; nunca la ejecuta por su cuenta. */
  const handleRoutine = async (what: 'code' | 'call', routine: RoutineMetadata, schema: string, connId: string) => {
    try {
      const sql = await invoke<string>('routine_script', {
        id: connId,
        sessionId: `rutina-${Date.now()}-${Math.random()}`,
        routine: { schema, name: routine.name, kind: routine.kind, id: routine.id },
        script: what,
      });
      openQueryTab(connId, what === 'code' ? routine.name : `${routine.name} (llamada)`, sql);
    } catch (err) {
      window.alert(String(err));
    }
  };

  const insertGeneralFormula = (snippet: string) => {
    setTabs((prev) =>
      prev.map((t) =>
        t.id === activeTabId
          ? { ...t, sql: `${t.sql.trimEnd()}\n\n${snippet}\n` }
          : t
      )
    );
    setIsFormulasDropdownOpen(false);
  };

  const handleAddTab = () => {
    const newId = `tab-${Date.now()}`;
    const newTab: QueryTab = {
      id: newId,
      title: `Consola ${tabs.length + 1}`,
      sql: `-- Nueva consulta\nSELECT `,
      connectionId: activeConnectionId,
      result: null,
      isExecuting: false,
      error: null,
    };
    setTabs([...tabs, newTab]);
    setActiveTabId(newId);
  };

  const handleCloseTab = (id: string, e: React.MouseEvent) => {
    e.stopPropagation();
    if (tabs.length === 1) return;
    const closing = tabs.find((t) => t.id === id);
    if (blockedByEdits(closing)) return;
    if (closing && isDirty(closing) && !window.confirm(`«${closing.title}» tiene cambios sin guardar. ¿Cerrar y perderlos?`)) {
      return;
    }
    // Cierra su sesión: el servidor revierte lo que no se confirmó.
    invoke('close_session', { sessionId: id }).catch(() => undefined);
    const remaining = tabs.filter((t) => t.id !== id);
    setTabs(remaining);
    if (activeTabId === id) {
      setActiveTabId(remaining[remaining.length - 1].id);
    }
  };

  const handleOpenFile = async () => {
    try {
      const path = await invoke<string | null>('pick_sql_file');
      if (!path) return;
      const isOpen = (t: QueryTab) => !!t.file && samePath(t.file.path, path);
      const opened = tabsRef.current.find(isOpen);
      if (opened) {
        setActiveTabId(opened.id);
        return;
      }
      const { sql, ...version } = await invoke<SqlFile>('open_sql_file', { path });
      const id = `tab-${Date.now()}`;
      setTabs((prev) => [
        ...prev,
        {
          id,
          title: fileName(path),
          sql,
          file: { path, ...version },
          savedSql: sql,
          connectionId: activeConnectionId,
          result: null,
          isExecuting: false,
          error: null,
        },
      ]);
      setActiveTabId(id);
    } catch (err) {
      window.alert(String(err));
    }
  };

  /** Guarda la pestaña en su archivo; si no tiene o es «guardar como», lo pide. */
  const handleSaveFile = async (tabId: string, saveAs = false) => {
    const tab = tabsRef.current.find((t) => t.id === tabId);
    if (!tab || savingFiles.current.has(tabId)) return;
    savingFiles.current.add(tabId);
    try {
      let file: TabFile | undefined = tab.file;
      let expected = file?.stamp ?? null;
      if (saveAs || !file) {
        const defaultFilename = /\.sql$/i.test(tab.title) ? tab.title : `${tab.title.replace(/[\\/:*?"<>|]/g, '_')}.sql`;
        const path = await invoke<string | null>('pick_save_path', { defaultFilename });
        if (!path) return;
        if (tabsRef.current.some((t) => t.id !== tabId && t.file && samePath(t.file.path, path))) {
          throw `${path} está abierto en otra pestaña. Ciérrala antes o elige otro nombre.`;
        }
        file = { path, stamp: '', bom: file?.bom ?? false, crlf: file?.crlf ?? false };
        // El diálogo ya preguntó si se reemplaza.
        expected = null;
      }
      const { path, bom, crlf } = file;
      const sql = tabsRef.current.find((t) => t.id === tabId)?.sql;
      if (sql === undefined) return;
      const write = (version: string | null) =>
        invoke<string | null>('save_sql_file', { path, sql, bom, crlf, expected: version });
      let stamp = await write(expected);
      if (stamp === null) {
        const overwrite = window.confirm(
          `Otro programa cambió ${path} desde que lo abriste.\n\n¿Reemplazarlo con el texto de esta pestaña?`
        );
        if (!overwrite) return;
        stamp = await write(null);
      }
      updateTab(tabId, {
        file: { path, stamp: stamp ?? '', bom, crlf },
        savedSql: sql,
        title: fileName(path),
        generatedSql: undefined,
      });
    } catch (err) {
      window.alert(String(err));
    } finally {
      savingFiles.current.delete(tabId);
    }
  };

  const dialogOpen = isNewConnModalOpen || !!(editingConnection || designing || review || backup || structure);
  const shortcut = (e: KeyboardEvent) => {
    if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
    const key = e.key.toLowerCase();
    if (key !== 's' && (key !== 'o' || e.shiftKey)) return;
    // También evita el «guardar página» del navegador.
    e.preventDefault();
    if (dialogOpen || !workspaceReady || e.repeat) return;
    if (key === 'o') void handleOpenFile();
    else void handleSaveFile(activeTabId, e.shiftKey);
  };
  const shortcutRef = useRef(shortcut);
  shortcutRef.current = shortcut;
  useEffect(() => {
    const listener = (e: KeyboardEvent) => shortcutRef.current(e);
    window.addEventListener('keydown', listener, true);
    return () => window.removeEventListener('keydown', listener, true);
  }, []);

  const updates = useUpdates();

  const updateActiveTabSql = (sql: string) => {
    setTabs((prev) =>
      prev.map((t) => (t.id === activeTabId ? { ...t, sql } : t))
    );
  };

  return (
    <div
      className="flex h-screen w-screen overflow-hidden bg-zinc-950 font-sans text-zinc-100"
      onClick={() => {
        setIsFormulasDropdownOpen(false);
        setIsRunMenuOpen(false);
      }}
    >
      {/* Left Database Explorer Sidebar */}
      <Sidebar
        connections={connections}
        activeConnectionId={activeConnectionId}
        metadataMap={metadataMap}
        onSelectConnection={handleSelectConnection}
        onOpenNewConnectionModal={() => setIsNewConnModalOpen(true)}
        onLoadDemo={handleLoadDemo}
        onRefreshMetadata={handleRefreshMetadata}
        onEditConnection={setEditingConnection}
        onDeleteConnection={handleDeleteConnection}
        onSelectTableForQuery={handleSelectTableForQuery}
        onSelectFormula={handleSelectFormula}
        onShowStructure={(table, schema, connectionId) => setStructure({ schema, table: table.name, connectionId })}
        onDesign={(table, schema, connectionId) => setDesigning({ table, schema, connectionId })}
        onBackup={(mode, schema, connectionId) => setBackup({ mode, schema, connectionId })}
        onRoutine={handleRoutine}
        isDemoLoading={isDemoLoading}
        connectingIds={connectingIds}
        version={updates.version}
        onCheckUpdates={updates.check}
      />

      {/* Main Workspace Area */}
      <div className="flex-1 flex flex-col min-w-0 h-full overflow-hidden">
        <UpdateNotice updates={updates} />
        {/* Top Header / App Bar */}
        <header className="h-12 bg-zinc-900 border-b border-zinc-800 flex items-center justify-between px-4 shrink-0 select-none">
          {/* Logo & Brand */}
          <div className="flex items-center gap-2">
            <div className="w-7 h-7 rounded-lg bg-gradient-to-tr from-emerald-600 to-teal-400 flex items-center justify-center shadow-md shadow-emerald-950">
              <Database className="w-4 h-4 text-zinc-950 stroke-[2.5]" />
            </div>
            <div className="flex items-baseline gap-1.5">
              <span className="font-bold text-sm tracking-tight text-zinc-100">DataSybil</span>
              <span className="text-[10px] text-emerald-400 font-mono font-semibold uppercase bg-emerald-950/60 px-1.5 py-0.5 rounded border border-emerald-800/60">
                Rust Core
              </span>
            </div>
          </div>

          {/* Active Connection & Quick Actions */}
          <div className="flex items-center gap-3">
            {/* Connection Selector */}
            <div className="flex items-center gap-2 bg-zinc-950 border border-zinc-800 rounded-lg px-2.5 py-1 text-xs">
              <span className="text-zinc-500">Conexión:</span>
              <select
                value={activeConnectionId || ''}
                onChange={(e) => {
                  const id = e.target.value;
                  handleSelectConnection(id);
                }}
                className="bg-transparent text-zinc-200 outline-none cursor-pointer font-medium"
              >
                {(connections.length === 0 || !activeConnectionId) && (
                  <option value="" disabled>
                    {connections.length === 0 ? 'Sin conexiones' : 'Elige una conexión'}
                  </option>
                )}
                {connections.length > 0 && (
                  connections.map((c) => (
                    <option key={c.id} value={c.id} className="bg-zinc-900 text-zinc-200">
                      {c.name} ({c.driver.toUpperCase()})
                    </option>
                  ))
                )}
              </select>
            </div>

            {/* Quick Formulas Dropdown Button */}
            <div className="relative">
              <button
                type="button"
                onClick={(e) => {
                  e.stopPropagation();
                  setIsFormulasDropdownOpen(!isFormulasDropdownOpen);
                }}
                className="flex items-center gap-1.5 px-3 py-1.5 bg-zinc-800 hover:bg-zinc-700/90 text-zinc-200 text-xs font-medium rounded-lg border border-zinc-700 transition"
                title="Fórmulas y consultas SQL comunes"
              >
                <Calculator className="w-3.5 h-3.5 text-amber-400" />
                <span>Fórmulas Rápidas</span>
                <ChevronDown className="w-3 h-3 text-zinc-400" />
              </button>

              {isFormulasDropdownOpen && (
                <div
                  onClick={(e) => e.stopPropagation()}
                  className="absolute right-0 top-full mt-1.5 w-64 bg-zinc-900 border border-zinc-700 rounded-lg shadow-2xl py-1.5 z-50 text-xs"
                >
                  <div className="px-3 py-1 text-[10px] font-semibold text-zinc-500 uppercase tracking-wider border-b border-zinc-800 mb-1">
                    Insertar Plantilla SQL
                  </div>
                  <button
                    onClick={() => insertGeneralFormula('SELECT COUNT(*) AS total_filas FROM tabla;')}
                    className="w-full flex flex-col px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-200"
                  >
                    <span className="font-semibold text-emerald-300">Contar líneas / filas</span>
                    <span className="text-[10px] text-zinc-400 font-mono">SELECT COUNT(*) FROM ...</span>
                  </button>
                  <button
                    onClick={() => insertGeneralFormula('SELECT * FROM tabla LIMIT 100;')}
                    className="w-full flex flex-col px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-200"
                  >
                    <span className="font-semibold text-blue-300">Primeras 100 líneas</span>
                    <span className="text-[10px] text-zinc-400 font-mono">SELECT * FROM ... LIMIT 100</span>
                  </button>
                  <button
                    onClick={() =>
                      insertGeneralFormula('SELECT * FROM tabla ORDER BY 1 DESC LIMIT 100;')
                    }
                    className="w-full flex flex-col px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-200"
                  >
                    <span className="font-semibold text-amber-300">Últimas 100 líneas</span>
                    <span className="text-[10px] text-zinc-400 font-mono">ORDER BY 1 DESC LIMIT 100</span>
                  </button>
                  <button
                    onClick={() =>
                      insertGeneralFormula(
                        'SELECT columna, COUNT(*) AS cantidad\nFROM tabla\nGROUP BY columna\nORDER BY cantidad DESC;'
                      )
                    }
                    className="w-full flex flex-col px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-200"
                  >
                    <span className="font-semibold text-purple-300">Agrupar y contar líneas</span>
                    <span className="text-[10px] text-zinc-400 font-mono">GROUP BY columna</span>
                  </button>
                  <button
                    onClick={() =>
                      insertGeneralFormula('SELECT * FROM tabla WHERE columna = \'valor\';')
                    }
                    className="w-full flex flex-col px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-200"
                  >
                    <span className="font-semibold text-rose-300">Filtrar por condición</span>
                    <span className="text-[10px] text-zinc-400 font-mono">WHERE columna = ...</span>
                  </button>
                </div>
              )}
            </div>

            {/* Run Query Split Button (DataGrip style) */}
            {activeTab.isExecuting && (
              <button
                onClick={() => handleCancel(activeTab.id)}
                className="flex items-center gap-2 px-3.5 py-1.5 bg-rose-700 hover:bg-rose-600 text-white font-medium text-xs rounded-lg transition"
                title="Cancelar la consulta en curso"
              >
                <Square className="w-3 h-3 fill-current" />
                <span>Cancelar</span>
              </button>
            )}
            <div className="flex items-center rounded-lg shadow-sm shadow-emerald-950">
              <button
                onClick={() => handleExecuteQuery(undefined, activeCursorQuery)}
                disabled={activeTab.isExecuting || !activeConnectionId}
                className="flex items-center gap-2 px-3.5 py-1.5 bg-emerald-600 hover:bg-emerald-500 active:bg-emerald-700 text-white font-medium text-xs rounded-l-lg transition disabled:opacity-40"
                title={activeCursorQuery ? 'Ejecutar consulta activa en cursor (Ctrl + Enter)' : 'Ejecutar consulta (Ctrl + Enter)'}
              >
                <Play className="w-3.5 h-3.5 fill-current" />
                <span>Ejecutar</span>
                <kbd className="hidden sm:inline-block px-1 py-0.5 text-[10px] bg-emerald-700/80 rounded text-emerald-100">
                  Ctrl ↵
                </kbd>
              </button>

              <div className="relative">
                <button
                  type="button"
                  onClick={(e) => {
                    e.stopPropagation();
                    setIsRunMenuOpen(!isRunMenuOpen);
                  }}
                  disabled={activeTab.isExecuting || !activeConnectionId}
                  className="px-1.5 py-1.5 bg-emerald-700 hover:bg-emerald-600 active:bg-emerald-800 text-white border-l border-emerald-500/40 rounded-r-lg transition disabled:opacity-40"
                  title="Opciones de ejecución"
                >
                  <ChevronDown className="w-3.5 h-3.5" />
                </button>

                {isRunMenuOpen && (
                  <div
                    onClick={(e) => e.stopPropagation()}
                    className="absolute right-0 top-full mt-1.5 w-64 bg-zinc-900 border border-zinc-700 rounded-lg shadow-2xl py-1.5 z-50 text-xs"
                  >
                    <button
                      onClick={() => {
                        handleExecuteQuery(undefined, activeCursorQuery);
                        setIsRunMenuOpen(false);
                      }}
                      className="w-full flex flex-col px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-200"
                    >
                      <span className="font-semibold text-emerald-300">Ejecutar consulta activa</span>
                      <span className="text-[10px] text-zinc-400 font-mono">En cursor o selección (Ctrl + Enter)</span>
                    </button>
                    <button
                      onClick={() => {
                        handleExecuteQuery(undefined, activeTab.sql);
                        setIsRunMenuOpen(false);
                      }}
                      className="w-full flex flex-col px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-200 border-t border-zinc-800"
                    >
                      <span className="font-semibold text-blue-300">Ejecutar todo el script</span>
                      <span className="text-[10px] text-zinc-400">Todas las consultas del editor</span>
                    </button>
                  </div>
                )}
              </div>
            </div>
          </div>
        </header>

        {/* Query Editor Tabs */}
        <div className="h-9 bg-zinc-950 border-b border-zinc-800 flex items-center px-2 gap-1 overflow-x-auto shrink-0 select-none">
          {tabs.map((tab) => {
            const isActive = tab.id === activeTabId;
            return (
              <div
                key={tab.id}
                title={tab.file?.path}
                onClick={() => setActiveTabId(tab.id)}
                className={`group flex items-center gap-2 px-3 py-1.5 text-xs rounded-t-md cursor-pointer border-t-2 transition ${
                  isActive
                    ? 'bg-[#1e1e1e] border-emerald-500 text-zinc-100 font-medium'
                    : 'bg-zinc-900/40 border-transparent text-zinc-400 hover:bg-zinc-900 hover:text-zinc-200'
                }`}
              >
                <TableIcon className="w-3.5 h-3.5 text-zinc-500 group-hover:text-zinc-400" />
                <span className="truncate max-w-[130px]">{tab.title}</span>
                {isDirty(tab) && (
                  <span
                    role="img"
                    aria-label="Cambios sin guardar"
                    title="Cambios sin guardar en el archivo"
                    className="w-2 h-2 rounded-full bg-amber-400 shrink-0"
                  />
                )}
                {tabs.length > 1 && (
                  <button
                    onClick={(e) => handleCloseTab(tab.id, e)}
                    className="p-0.5 rounded hover:bg-zinc-700 text-zinc-500 hover:text-zinc-200 opacity-60 group-hover:opacity-100"
                  >
                    <X className="w-3 h-3" />
                  </button>
                )}
              </div>
            );
          })}

          <button
            onClick={handleAddTab}
            title="Nueva pestaña de consulta"
            className="p-1 text-zinc-400 hover:text-zinc-100 hover:bg-zinc-800 rounded transition ml-1"
          >
            <Plus className="w-4 h-4" />
          </button>

          <div className="ml-auto sticky -right-2 flex gap-1 bg-zinc-950 pl-2 pr-2">
            {[
              { label: 'Abrir archivo .sql (Ctrl + O)', Icon: FolderOpen, run: () => handleOpenFile() },
              { label: 'Guardar en archivo .sql (Ctrl + S)', Icon: Save, run: () => handleSaveFile(activeTab.id) },
              {
                label: 'Guardar como… (Ctrl + Mayús + S)',
                Icon: SaveAll,
                run: () => handleSaveFile(activeTab.id, true),
              },
            ].map(({ label, Icon, run }) => (
              <button
                key={label}
                onClick={run}
                disabled={!workspaceReady}
                title={label}
                aria-label={label}
                className="p-1 text-zinc-400 hover:text-zinc-100 hover:bg-zinc-800 rounded transition"
              >
                <Icon className="w-4 h-4" />
              </button>
            ))}
          </div>
        </div>

        {/* Split Container: Upper Monaco Editor / Lower Results Grid */}
        <div className="flex-1 flex flex-col min-h-0">
          {/* Upper Section: Monaco SQL Editor */}
          <div className="h-1/2 min-h-[160px] border-b border-zinc-800 flex flex-col">
            {workspaceReady && <SqlEditor
              tabId={activeTab.id}
              tabIds={tabs.map((t) => t.id)}
              value={activeTab.sql}
              onChange={updateActiveTabSql}
              onExecute={(queryToRun) => handleExecuteQuery(undefined, queryToRun)}
              onActiveQueryChange={setActiveCursorQuery}
              isExecuting={activeTab.isExecuting}
              metadata={(activeConnectionId && metadataMap[activeConnectionId]) || null}
              driver={connections.find((c) => c.id === activeConnectionId)?.driver ?? null}
            />}
          </div>

          {/* Lower Section: Tabs for Results & Messages */}
          <div className="h-1/2 min-h-[180px] flex flex-col bg-zinc-950">
            {/* Lower Header Tabs */}
            <div className="h-8 bg-zinc-900/90 border-b border-zinc-800 flex items-center justify-between px-3 shrink-0 text-xs select-none">
              <div className="flex items-center gap-2">
                <button
                  onClick={() => setBottomTab('results')}
                  className={`flex items-center gap-1.5 px-3 py-1 rounded font-medium transition ${
                    bottomTab === 'results'
                      ? 'bg-zinc-800 text-zinc-100'
                      : 'text-zinc-400 hover:text-zinc-200'
                  }`}
                >
                  <TableIcon className="w-3.5 h-3.5 text-emerald-400" />
                  <span>Resultados</span>
                  {activeTab.result && (
                    <span className="text-[10px] text-zinc-400 font-mono">
                      ({activeTab.result.rows.length})
                    </span>
                  )}
                </button>

                <button
                  onClick={() => setBottomTab('messages')}
                  className={`flex items-center gap-1.5 px-3 py-1 rounded font-medium transition ${
                    bottomTab === 'messages'
                      ? 'bg-zinc-800 text-zinc-100'
                      : 'text-zinc-400 hover:text-zinc-200'
                  }`}
                >
                  <Terminal className="w-3.5 h-3.5 text-amber-400" />
                  <span>Mensajes</span>
                  {activeTab.error && (
                    <span className="w-2 h-2 rounded-full bg-rose-500 animate-pulse" />
                  )}
                </button>

                <button
                  onClick={() => setBottomTab('history')}
                  className={`flex items-center gap-1.5 px-3 py-1 rounded font-medium transition ${
                    bottomTab === 'history'
                      ? 'bg-zinc-800 text-zinc-100'
                      : 'text-zinc-400 hover:text-zinc-200'
                  }`}
                >
                  <HistoryIcon className="w-3.5 h-3.5 text-blue-400" />
                  <span>Historial</span>
                </button>
              </div>

              {activeTab.result && (
                <div className="flex items-center gap-2 text-zinc-400 text-[11px]">
                  <Sparkles className="w-3.5 h-3.5 text-emerald-400" />
                  <span>
                    Completado en <strong className="text-zinc-200">{activeTab.result.execution_time_ms} ms</strong>
                  </span>
                </div>
              )}
            </div>

            {/* Lower Tab Content */}
            <div className="flex-1 min-h-0 overflow-hidden">
              {bottomTab === 'results' ? (
                <ResultsGrid
                  result={activeTab.result}
                  tableName={activeTab.title.replace(/\.sql$/i, '')}
                  resultKey={activeTab.resultKey}
                  editing={
                    activeTab.resultSource && {
                      columns: activeTab.editColumns,
                      pending: activeTab.edits ?? noEdits,
                      notice: activeTab.editNotice,
                      disabled: activeTab.isExecuting,
                      prepare: () => prepareEdit(activeTab),
                      onChange: (edits) => updateTab(activeTab.id, { edits }),
                      onNotice: (editNotice) => updateTab(activeTab.id, { editNotice }),
                      onReview: () => handleReviewEdits(activeTab),
                    }
                  }
                />
              ) : bottomTab === 'history' ? (
                <HistoryPanel
                  entries={history}
                  connectionId={activeConnectionId}
                  onOpen={openFromHistory}
                  onClear={() =>
                    invoke('clear_history')
                      .then(() => setHistory([]))
                      .catch((err) => showTabError(activeTabId, String(err)))
                  }
                />
              ) : (
                <div className="p-4 h-full overflow-auto font-mono text-xs select-text">
                  {activeTab.messages && activeTab.messages.length > 0 && (
                    <div className="mb-3 space-y-1 text-zinc-300">
                      {activeTab.messages.map((m, i) => (
                        <div key={i} className="whitespace-pre-wrap">{m}</div>
                      ))}
                    </div>
                  )}
                  {activeTab.error ? (
                    <div className="flex items-start gap-2.5 p-3 bg-rose-950/40 border border-rose-800 rounded-lg text-rose-200">
                      <AlertTriangle className="w-4 h-4 text-rose-400 shrink-0 mt-0.5" />
                      <div className="space-y-1">
                        <div className="font-semibold text-rose-300">Error en la ejecución:</div>
                        <div className="whitespace-pre-wrap">{activeTab.error}</div>
                      </div>
                    </div>
                  ) : activeTab.result ? (
                    <div className="flex items-center gap-2 text-emerald-400 p-2">
                      <CheckCircle2 className="w-4 h-4" />
                      <span>
                        Consulta completada con éxito. Filas afectadas: {activeTab.result.rows_affected}.
                        Duración: {activeTab.result.execution_time_ms} ms.
                      </span>
                    </div>
                  ) : (
                    <p className="text-zinc-500 italic">No hay mensajes de ejecución aún.</p>
                  )}
                </div>
              )}
            </div>
          </div>
        </div>
      </div>

      {review && (
        <EditReview
          sql={review.sql}
          connectionName={connections.find((c) => c.id === review.source.id)?.name ?? review.source.id}
          error={review.error}
          isApplying={review.isApplying}
          onApply={handleApplyEdits}
          onCancelApply={() => handleCancel(review.tabId)}
          onClose={() => setReview(null)}
        />
      )}

      {backup && backupConnection && (
        <BackupDialog
          mode={backup.mode}
          connection={backupConnection}
          schema={backup.schema}
          onImported={() => handleRefreshMetadata(backup.connectionId)}
          onClose={() => setBackup(null)}
        />
      )}

      {structure && <StructureView {...structure} onClose={() => setStructure(null)} />}

      {designing && designingConnection && (
        <TableDesigner
          connection={designingConnection}
          schema={designing.schema}
          table={designing.table}
          schemas={metadataMap[designing.connectionId]?.schemas ?? []}
          onApplied={() => handleRefreshMetadata(designing.connectionId)}
          onClose={() => setDesigning(null)}
        />
      )}

      {/* New Connection Modal */}
      <NewConnectionModal
        isOpen={isNewConnModalOpen}
        onClose={() => setIsNewConnModalOpen(false)}
        onConnect={handleConnect}
      />

      {editingConnection && (
        <NewConnectionModal
          isOpen
          initial={editingConnection}
          isConnected={!!metadataMap[editingConnection.id]}
          onClose={() => setEditingConnection(null)}
          onConnect={(config) => handleSaveEdited(config, true)}
          onSaveOnly={(config) => handleSaveEdited(config, false)}
        />
      )}
    </div>
  );
}

export default App;
