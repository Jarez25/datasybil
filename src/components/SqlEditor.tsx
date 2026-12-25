import React, { useRef, useState, useEffect } from 'react';
import Editor, { OnMount } from '@monaco-editor/react';
import { getStatementAt } from '../utils/sqlParser';
import { createSqlCompletionProvider } from '../utils/sqlIntelliSense';
import { DatabaseMetadata, DriverType } from '../types';
import { Play } from 'lucide-react';

interface Props {
  tabId: string;
  /** Pestañas abiertas: cada una tiene su propio deshacer y cursor. */
  tabIds: string[];
  value: string;
  onChange: (value: string) => void;
  onExecute: (queryToRun?: string) => void;
  onActiveQueryChange?: (query: string) => void;
  isExecuting: boolean;
  metadata?: DatabaseMetadata | null;
  driver?: DriverType | null;
}

export const SqlEditor: React.FC<Props> = ({
  tabId,
  tabIds,
  value,
  onChange,
  onExecute,
  onActiveQueryChange,
  isExecuting,
  metadata,
  driver = null,
}) => {
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const editorRef = useRef<any>(null);
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const monacoRef = useRef<any>(null);
  // eslint-disable-next-line @typescript-eslint/no-explicit-any
  const decorationsRef = useRef<any>([]);
  const metadataRef = useRef(metadata);
  metadataRef.current = metadata;
  // Los comandos de Monaco se registran una sola vez: leen estas referencias
  // para usar siempre la pestaña y la conexión actuales.
  const onExecuteRef = useRef(onExecute);
  onExecuteRef.current = onExecute;
  const driverRef = useRef(driver);
  driverRef.current = driver;
  const [activeStatementInfo, setActiveStatementInfo] = useState<{
    startLine: number;
    endLine: number;
    isSelection: boolean;
    preview: string;
  } | null>(null);

  const getQueryToRun = (): string => {
    if (!editorRef.current) return value;
    const editor = editorRef.current;
    const selection = editor.getSelection();

    // 1. If text is selected, execute only selection
    if (selection && !selection.isEmpty()) {
      const selectedText = editor.getModel()?.getValueInRange(selection)?.trim();
      if (selectedText) return selectedText;
    }

    // 2. Otherwise execute statement at cursor (nothing if the cursor is not on one)
    const position = editor.getPosition();
    if (!position) return '';
    const stmt = getStatementAt(editor.getValue(), position.lineNumber, position.column, driverRef.current);
    return stmt?.sql ?? '';
  };

  const updateStatementDecoration = () => {
    if (!editorRef.current || !monacoRef.current) return;
    const editor = editorRef.current;
    const monaco = monacoRef.current;
    const selection = editor.getSelection();
    const currentSql = editor.getValue();

    if (selection && !selection.isEmpty()) {
      const startLine = selection.startLineNumber;
      const endLine = selection.endLineNumber;
      const preview = editor.getModel()?.getValueInRange(selection)?.trim() || '';

      setActiveStatementInfo({
        startLine,
        endLine,
        isSelection: true,
        preview: preview.slice(0, 60),
      });

      // Clear decorations since selection is already visible
      decorationsRef.current = editor.deltaDecorations(decorationsRef.current, []);
      onActiveQueryChange?.(preview);
      return;
    }

    const position = editor.getPosition();
    if (!position) return;

    const stmt = getStatementAt(currentSql, position.lineNumber, position.column, driverRef.current);
    if (!stmt) {
      setActiveStatementInfo(null);
      decorationsRef.current = editor.deltaDecorations(decorationsRef.current, []);
      onActiveQueryChange?.('');
      return;
    }

    setActiveStatementInfo({
      startLine: stmt.startLine,
      endLine: stmt.endLine,
      isSelection: false,
      preview: stmt.sql.slice(0, 60),
    });

    onActiveQueryChange?.(stmt.sql);

    // Highlight statement lines in Monaco (subtle DataGrip-style statement highlight)
    const newDecorations = [
      {
        range: new monaco.Range(stmt.startLine, 1, stmt.endLine, 1),
        options: {
          isWholeLine: true,
          className: 'active-statement-line-highlight',
          linesDecorationsClassName: 'active-statement-gutter-icon',
        },
      },
    ];

    decorationsRef.current = editor.deltaDecorations(decorationsRef.current, newDecorations);
  };

  const handleEditorDidMount: OnMount = (editor, monaco) => {
    editorRef.current = editor;
    monacoRef.current = monaco;

    // Register SQL IntelliSense completion provider (tables, columns, functions, snippets)
    const provider = createSqlCompletionProvider(monaco, () => metadataRef.current);
    monaco.languages.registerCompletionItemProvider('sql', provider);

    // El texto de las pestañas usa siempre `\n`; Monaco, vacío, elige el de Windows.
    const useLf = () => editor.getModel()?.setEOL(monaco.editor.EndOfLineSequence.LF);
    useLf();
    editor.onDidChangeModel(() => {
      useLf();
      // Las marcas se fueron con el texto anterior.
      decorationsRef.current = [];
    });

    // Command: Ctrl+Enter / Cmd+Enter runs selected or current statement
    editor.addCommand(monaco.KeyMod.CtrlCmd | monaco.KeyCode.Enter, () => {
      onExecuteRef.current(getQueryToRun());
    });

    // Listen to cursor movement to highlight statement under cursor
    editor.onDidChangeCursorPosition(() => {
      updateStatementDecoration();
    });

    editor.onDidChangeCursorSelection(() => {
      updateStatementDecoration();
    });

    // Configure SQL format options
    editor.updateOptions({
      fontSize: 13,
      lineHeight: 20,
      minimap: { enabled: false },
      scrollBeyondLastLine: false,
      wordWrap: 'on',
      automaticLayout: true,
      suggestOnTriggerCharacters: true,
      // Si la lista sale sola tras un espacio, nada queda elegido y Enter salta
      // de línea; al escribir una palabra o usar las flechas, Enter acepta.
      suggest: { selectionMode: 'whenQuickSuggestion' },
      // Con la palabra ya completa, Enter también salta de línea.
      acceptSuggestionOnEnter: 'smart',
      tabSize: 2,
      // Sin palabras sueltas de las otras pestañas.
      wordBasedSuggestions: 'currentDocument',
    });

    // Initial decoration
    setTimeout(updateStatementDecoration, 100);
  };

  useEffect(() => {
    updateStatementDecoration();
  }, [tabId, value, driver]);

  const openTabs = tabIds.join(' ');
  useEffect(() => {
    const open = new Set(openTabs.split(' ').map((id) => `/${id}`));
    // eslint-disable-next-line @typescript-eslint/no-explicit-any
    monacoRef.current?.editor.getModels().forEach((model: any) => {
      if (!open.has(model.uri.path) && model !== editorRef.current?.getModel()) model.dispose();
    });
  }, [openTabs]);

  return (
    <div className="w-full h-full relative overflow-hidden bg-[#1e1e1e] flex flex-col">
      <div className="flex-1 relative overflow-hidden">
        <Editor
          height="100%"
          defaultLanguage="sql"
          path={tabId}
          theme="vs-dark"
          value={value}
          onChange={(val) => onChange(val || '')}
          onMount={handleEditorDidMount}
          options={{
            fontSize: 13,
            lineHeight: 20,
            fontFamily: "'Fira Code', 'Cascadia Code', Consolas, monospace",
            fontLigatures: true,
            minimap: { enabled: false },
            scrollBeyondLastLine: false,
            renderLineHighlight: 'all',
            cursorBlinking: 'smooth',
            cursorSmoothCaretAnimation: 'on',
            smoothScrolling: true,
            padding: { top: 8, bottom: 8 },
          }}
        />
      </div>

      {/* Active Statement Status Bar (DataGrip style) */}
      {activeStatementInfo && (
        <div className="h-6 px-3 bg-zinc-900 border-t border-zinc-800/80 flex items-center justify-between text-[11px] text-zinc-400 select-none shrink-0">
          <div className="flex items-center gap-2 truncate">
            <span className="w-1.5 h-1.5 rounded-full bg-emerald-400 shrink-0" />
            <span className="font-semibold text-zinc-300">
              {activeStatementInfo.isSelection
                ? 'Selección activa'
                : `Consulta activa (líneas ${activeStatementInfo.startLine}-${activeStatementInfo.endLine}):`}
            </span>
            <span className="font-mono text-zinc-400 truncate max-w-md">
              {activeStatementInfo.preview}...
            </span>
          </div>

          <button
            onClick={() => {
              const query = getQueryToRun();
              onExecute(query);
            }}
            disabled={isExecuting}
            className="flex items-center gap-1 text-emerald-400 hover:text-emerald-300 transition shrink-0 ml-2"
            title="Ejecutar esta consulta específica"
          >
            <Play className="w-3 h-3 fill-current" />
            <span>Ejecutar (Ctrl ↵)</span>
          </button>
        </div>
      )}

      {isExecuting && (
        <div className="absolute top-2 right-4 flex items-center gap-2 px-3 py-1 bg-emerald-950/80 border border-emerald-600/50 rounded-full text-xs text-emerald-300 backdrop-blur shadow-md z-10 animate-pulse">
          <div className="w-2 h-2 rounded-full bg-emerald-400 animate-ping" />
          <span>Ejecutando consulta...</span>
        </div>
      )}
    </div>
  );
};
