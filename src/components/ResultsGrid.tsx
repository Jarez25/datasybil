import React, { useState, useMemo, useRef, useEffect } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { EditColumn, PendingEdits, QueryResult } from '../types';
import { countEdits, editedText, setCell, toggleDelete } from '../utils/edits';
import {
  Download,
  Copy,
  Search,
  Clock,
  Rows,
  Check,
  FileSpreadsheet,
  FileCode,
  FileText,
  Database,
  Maximize2,
  X,
  FolderDown,
  ChevronDown,
  ArrowUp,
  ArrowDown,
  ArrowUpDown,
  Plus,
  Trash2,
  Undo2,
  ListChecks,
} from 'lucide-react';

interface Props {
  result: QueryResult | null;
  tableName?: string;
  /** Identifica la ejecución: al refrescar tras aplicar cambios no varía. */
  resultKey?: number;
  editing?: GridEditing;
}

export interface GridEditing {
  columns?: EditColumn[];
  pending: PendingEdits;
  notice?: string | null;
  disabled: boolean;
  /** Averigua si se puede editar; si no, deja el motivo en `notice`. */
  prepare: () => Promise<EditColumn[] | null>;
  onChange: (pending: PendingEdits) => void;
  onNotice: (notice: string | null) => void;
  onReview: () => void;
}

interface EditingCell {
  isNew: boolean;
  row: number;
  col: number;
  text: string;
  original: string | null;
  touched: boolean;
}

interface SortConfig {
  colIndex: number;
  direction: 'asc' | 'desc';
}

const ROW_HEIGHT = 28;

const isJsonType = (type?: string) => /^jsonb?$/i.test(type ?? '');

/** Texto de una celda tal como llegó del servidor (los objetos, en JSON). */
export const cellText = (cell: unknown): string =>
  cell === null || cell === undefined ? 'NULL' : typeof cell === 'object' ? JSON.stringify(cell) : String(cell);

/**
 * JSON de una columna JSON para mostrar indentado o exportar anidado. Si tiene
 * números que JavaScript no puede representar exactos, se deja como texto.
 */
const parseJsonCell = (cell: unknown, type?: string): unknown => {
  if (typeof cell !== 'string' || !isJsonType(type) || /\d{16,}/.test(cell)) return cell;
  try {
    return JSON.parse(cell);
  } catch {
    return cell;
  }
};
const OVERSCAN = 12;

export const ResultsGrid: React.FC<Props> = ({ result, tableName = 'result_set', resultKey, editing }) => {
  const [filterText, setFilterText] = useState('');
  const [selectedCell, setSelectedCell] = useState<{ row: number; col: number; val: unknown } | null>(null);
  const [sortConfig, setSortConfig] = useState<SortConfig | null>(null);
  const [copiedFormat, setCopiedFormat] = useState<string | null>(null);
  const [savedNotice, setSavedNotice] = useState<string | null>(null);
  const [showExportMenu, setShowExportMenu] = useState(false);
  const [inspectorOpen, setInspectorOpen] = useState(false);
  const [editingCell, setEditingCell] = useState<EditingCell | null>(null);
  // Fila elegida para eliminar: índice original o de fila nueva.
  const [selectedRow, setSelectedRow] = useState<{ isNew: boolean; row: number } | null>(null);
  const inspectorTimer = useRef<number | undefined>(undefined);

  // Virtualization state
  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const [scrollTop, setScrollTop] = useState(0);
  const [viewportHeight, setViewportHeight] = useState(500);

  // Measure viewport height dynamically
  useEffect(() => {
    if (!scrollContainerRef.current) return;
    const updateSize = () => {
      if (scrollContainerRef.current) {
        setViewportHeight(scrollContainerRef.current.clientHeight);
      }
    };
    updateSize();

    const resizeObserver = new ResizeObserver(updateSize);
    resizeObserver.observe(scrollContainerRef.current);
    return () => resizeObserver.disconnect();
  }, []);

  // Reset scroll to top when result or filter text changes
  useEffect(() => {
    if (scrollContainerRef.current) {
      scrollContainerRef.current.scrollTop = 0;
      setScrollTop(0);
    }
  }, [resultKey, filterText]);

  // La celda y la fila elegidas son de un resultado concreto.
  useEffect(() => {
    window.clearTimeout(inspectorTimer.current);
    setSelectedCell(null);
    setSelectedRow(null);
    setEditingCell(null);
  }, [result]);

  /** Posición original de cada fila, que no cambia al ordenar o filtrar. */
  const originalIndex = useMemo(() => new Map(result?.rows.map((row, i) => [row, i])), [result]);

  const handleScroll = (e: React.UIEvent<HTMLDivElement>) => {
    setScrollTop(e.currentTarget.scrollTop);
  };

  const toggleSort = (colIndex: number) => {
    setSortConfig((prev) => {
      if (!prev || prev.colIndex !== colIndex) {
        return { colIndex, direction: 'asc' };
      }
      if (prev.direction === 'asc') {
        return { colIndex, direction: 'desc' };
      }
      return null; // Return to original order
    });
  };

  // Filter rows based on search input
  const filteredRows = useMemo(() => {
    if (!result) return [];
    if (!filterText.trim()) return result.rows;
    const query = filterText.toLowerCase();

    return result.rows.filter((row) =>
      row.some((cell) => (cell !== null && cell !== undefined ? cellText(cell).toLowerCase().includes(query) : false))
    );
  }, [result, filterText]);

  // Sort rows based on active column and direction (smart typing: numbers, strings, booleans, dates)
  const sortedAndFilteredRows = useMemo(() => {
    if (!sortConfig) return filteredRows;
    const { colIndex, direction } = sortConfig;

    return [...filteredRows].sort((rowA, rowB) => {
      const a = rowA[colIndex];
      const b = rowB[colIndex];

      // Nulls always placed at the bottom regardless of asc/desc
      if ((a === null || a === undefined) && (b === null || b === undefined)) return 0;
      if (a === null || a === undefined) return 1;
      if (b === null || b === undefined) return -1;

      let comp = 0;
      if (typeof a === 'number' && typeof b === 'number') {
        comp = a - b;
      } else if (typeof a === 'boolean' && typeof b === 'boolean') {
        comp = (a ? 1 : 0) - (b ? 1 : 0);
      } else {
        // Natural alphanumeric comparison
        comp = String(a).localeCompare(String(b), undefined, {
          numeric: true,
          sensitivity: 'base',
        });
      }

      return direction === 'asc' ? comp : -comp;
    });
  }, [filteredRows, sortConfig]);

  // Virtual window calculation
  const totalRows = sortedAndFilteredRows.length;
  const startIndex = Math.max(0, Math.floor(scrollTop / ROW_HEIGHT) - OVERSCAN);
  const endIndex = Math.min(totalRows, Math.ceil((scrollTop + viewportHeight) / ROW_HEIGHT) + OVERSCAN);

  const visibleRows = useMemo(() => {
    return sortedAndFilteredRows.slice(startIndex, endIndex);
  }, [sortedAndFilteredRows, startIndex, endIndex]);

  const topPadding = startIndex * ROW_HEIGHT;
  const bottomPadding = Math.max(0, (totalRows - endIndex) * ROW_HEIGHT);

  if (!result) {
    return (
      <div className="h-full flex flex-col items-center justify-center text-zinc-500 bg-zinc-950 p-6 select-none">
        <Database className="w-12 h-12 text-zinc-800 mb-3" />
        <p className="text-sm font-medium">Ejecuta una consulta SQL para visualizar los resultados</p>
        <p className="text-xs text-zinc-600 mt-1">Presiona Ctrl + Enter o haz clic en el botón Ejecutar</p>
      </div>
    );
  }

  const pending = editing?.pending;
  const changesCount = countEdits(pending);

  const startEditing = async (isNew: boolean, row: number, col: number) => {
    window.clearTimeout(inspectorTimer.current);
    setInspectorOpen(false);
    if (!editing || !pending || editing.disabled) return;
    if (!isNew && pending.deletes.includes(row)) return;
    const columns = editing.columns ?? (await editing.prepare());
    if (!columns) return;
    if (!columns[col]?.editable) {
      editing.onNotice(`La columna «${result.columns[col].name}» no se puede editar aquí.`);
      return;
    }
    editing.onNotice(null);
    const cell = isNew ? null : result.rows[row][col];
    const original = cell === null || cell === undefined ? null : cellText(cell);
    const edited = isNew ? pending.inserts[row]?.[col] : pending.updates[row]?.[col];
    setEditingCell({ isNew, row, col, original, text: (edited === undefined ? original : edited) ?? '', touched: false });
  };

  const finishEditing = (value?: string | null) => {
    if (!editingCell || !editing || !pending) return;
    const { original, text, touched, isNew } = editingCell;
    // Abrir y cerrar sin escribir no cambia nada (un NULL no pasa a vacío).
    if (value === null || touched) {
      const next = value === null ? null : editedText(original, text);
      editing.onChange(setCell(pending, editingCell, !isNew && next === original ? undefined : next));
    }
    setEditingCell(null);
  };

  const addRow = async () => {
    if (!editing || !pending) return;
    if (!(editing.columns ?? (await editing.prepare()))) return;
    editing.onNotice(null);
    editing.onChange({ ...pending, inserts: [...pending.inserts, {}] });
    // Tras pintarse la fila nueva, que va al final.
    window.setTimeout(() => {
      const box = scrollContainerRef.current;
      if (box) box.scrollTop = box.scrollHeight;
    }, 50);
  };

  const deleteRow = async () => {
    if (!editing || !pending || !selectedRow) return;
    if (!(editing.columns ?? (await editing.prepare()))) return;
    editing.onNotice(null);
    editing.onChange(toggleDelete(pending, selectedRow.isNew, selectedRow.row));
    if (selectedRow.isNew) setSelectedRow(null);
  };

  const cellEditor = () => {
    if (!editingCell) return null;
    const long = editingCell.text.length > 60 || editingCell.text.includes('\n');
    return (
      <div className="absolute left-0 top-0 z-20 flex items-start shadow-2xl">
        <textarea
          autoFocus
          aria-label={`Editar ${result.columns[editingCell.col]?.name}`}
          value={editingCell.text}
          rows={long ? 6 : 1}
          spellCheck={false}
          onFocus={(e) => e.currentTarget.select()}
          onChange={(e) => setEditingCell({ ...editingCell, text: e.target.value, touched: true })}
          onBlur={() => finishEditing()}
          onKeyDown={(e) => {
            if (e.key === 'Escape') setEditingCell(null);
            else if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
              e.preventDefault();
              finishEditing();
            }
          }}
          title="Enter: aceptar · Mayús+Enter: nueva línea · Esc: cancelar"
          className={`${long ? 'w-96' : 'w-56'} px-2.5 py-1 bg-zinc-950 text-zinc-100 border border-emerald-500 outline-none resize font-mono text-xs`}
        />
        {editing?.columns?.[editingCell.col]?.nullable && (
          <button
            // mousedown: antes de que el campo pierda el foco.
            onMouseDown={(e) => {
              e.preventDefault();
              finishEditing(null);
            }}
            className="px-2 py-1 bg-zinc-800 hover:bg-zinc-700 border border-l-0 border-emerald-500 text-zinc-300 text-[11px]"
          >
            NULL
          </button>
        )}
      </div>
    );
  };

  const handleDownload = async (format: 'csv' | 'excel') => {
    if (!result) return;
    setShowExportMenu(false);
    try {
      const cleanName = tableName.replace(/[^a-zA-Z0-9_-]/g, '_') || 'consulta';
      const defaultFilename = `${cleanName}.${format === 'excel' ? 'xls' : 'csv'}`;

      const savedPath = await invoke<string | null>('export_query_result', {
        defaultFilename,
        format,
        columns: result.columns,
        rows: result.rows,
      });

      if (savedPath) {
        setSavedNotice(`Guardado en: ${savedPath}`);
        setTimeout(() => setSavedNotice(null), 5000);
      }
    } catch (err) {
      console.error('Error al exportar archivo:', err);
    }
  };

  const copyToClipboard = (format: 'csv' | 'json' | 'markdown' | 'sql') => {
    if (!result) return;
    let output = '';

    if (format === 'csv') {
      const headers = result.columns.map((c) => `"${c.name}"`).join(',');
      const rows = result.rows
        .map((r) => r.map((cell) => (cell === null ? '' : `"${cellText(cell).replace(/"/g, '""')}"`)).join(','))
        .join('\n');
      output = `\uFEFF${headers}\n${rows}`;
    } else if (format === 'json') {
      const records = result.rows.map((r) => {
        const obj: Record<string, unknown> = {};
        result.columns.forEach((c, i) => {
          obj[c.name] = parseJsonCell(r[i], c.data_type);
        });
        return obj;
      });
      output = JSON.stringify(records, null, 2);
    } else if (format === 'markdown') {
      const headers = `| ${result.columns.map((c) => c.name).join(' | ')} |`;
      const separator = `| ${result.columns.map(() => '---').join(' | ')} |`;
      const rows = result.rows.map((r) => `| ${r.map((c) => cellText(c)).join(' | ')} |`).join('\n');
      output = `${headers}\n${separator}\n${rows}`;
    } else if (format === 'sql') {
      const colNames = result.columns.map((c) => c.name).join(', ');
      const rows = result.rows
        .map((r) => {
          const vals = r
            .map((c) => {
              if (c === null) return 'NULL';
              if (typeof c === 'number') return c;
              if (typeof c === 'boolean') return c ? 1 : 0;
              return `'${cellText(c).replace(/'/g, "''")}'`;
            })
            .join(', ');
          return `INSERT INTO ${tableName} (${colNames}) VALUES (${vals});`;
        })
        .join('\n');
      output = rows;
    }

    navigator.clipboard.writeText(output);
    setCopiedFormat(format);
    setTimeout(() => setCopiedFormat(null), 2500);
    setShowExportMenu(false);
  };

  return (
    <div
      className="h-full flex flex-col bg-zinc-950 text-zinc-200 select-none overflow-hidden relative"
      onClick={() => setShowExportMenu(false)}
    >
      {/* Grid Toolbar */}
      <div className="h-10 px-3 bg-zinc-900/70 border-b border-zinc-800 flex items-center justify-between gap-3 text-xs shrink-0">
        {/* Search Filter */}
        <div className="flex items-center gap-2 bg-zinc-950 border border-zinc-800 rounded-md px-2.5 py-1 w-64 focus-within:border-emerald-500">
          <Search className="w-3.5 h-3.5 text-zinc-500 shrink-0" />
          <input
            type="text"
            value={filterText}
            onChange={(e) => setFilterText(e.target.value)}
            placeholder="Filtrar datos en memoria..."
            className="bg-transparent border-none outline-none text-zinc-100 placeholder-zinc-500 w-full text-xs"
          />
          {filterText && (
            <button onClick={() => setFilterText('')} className="text-zinc-500 hover:text-zinc-300">
              <X className="w-3 h-3" />
            </button>
          )}
        </div>

        {/* Performance & Row Counter Stats */}
        <div className="flex items-center gap-4 text-zinc-400">
          {sortConfig && (
            <button
              onClick={() => setSortConfig(null)}
              className="flex items-center gap-1 text-[11px] px-2 py-0.5 bg-zinc-800 hover:bg-zinc-700 text-emerald-300 rounded border border-zinc-700 transition"
              title="Restablecer orden original"
            >
              <span>
                Orden: <strong>{result.columns[sortConfig.colIndex]?.name}</strong> ({sortConfig.direction === 'asc' ? 'A-Z' : 'Z-A'})
              </span>
              <X className="w-3 h-3" />
            </button>
          )}

          <div className="flex items-center gap-1.5" title="Tiempo de ejecución de la consulta en el motor">
            <Clock className="w-3.5 h-3.5 text-emerald-400" />
            <span className="font-mono text-emerald-300 font-medium">
              {result.execution_time_ms} ms
            </span>
          </div>

          <div className="flex items-center gap-1.5" title="Filas retornadas">
            <Rows className="w-3.5 h-3.5 text-zinc-400" />
            <span>
              <strong className="text-zinc-200 font-mono">{sortedAndFilteredRows.length}</strong>
              {sortedAndFilteredRows.length !== result.rows.length && ` de ${result.rows.length}`} filas
            </span>
          </div>

          {/* Export Dropdown Button */}
          <div className="relative">
            <button
              onClick={(e) => {
                e.stopPropagation();
                setShowExportMenu(!showExportMenu);
              }}
              className="flex items-center gap-1.5 px-3 py-1 bg-emerald-600/20 hover:bg-emerald-600/30 text-emerald-300 rounded border border-emerald-500/40 font-medium transition shadow-sm"
              title="Descargar o copiar resultados"
            >
              <Download className="w-3.5 h-3.5" />
              <span>Exportar</span>
              <ChevronDown className="w-3 h-3 text-emerald-400" />
            </button>

            {showExportMenu && (
              <div
                onClick={(e) => e.stopPropagation()}
                className="absolute right-0 top-full mt-1.5 w-60 bg-zinc-900 border border-zinc-700 rounded-lg shadow-2xl py-1.5 z-40 text-xs"
              >
                {/* Download section */}
                <div className="px-3 py-1 text-[10px] font-semibold text-zinc-500 uppercase tracking-wider border-b border-zinc-800 mb-1">
                  Descargar a tu Equipo
                </div>
                <button
                  onClick={() => handleDownload('excel')}
                  className="w-full flex items-center gap-2.5 px-3 py-2 hover:bg-zinc-800 text-left text-zinc-200 group transition"
                >
                  <FileSpreadsheet className="w-4 h-4 text-emerald-400 group-hover:scale-110 transition shrink-0" />
                  <div className="flex flex-col">
                    <span className="font-medium text-emerald-300">Descargar como Excel (.xls)</span>
                    <span className="text-[10px] text-zinc-400">Seleccionar carpeta de destino</span>
                  </div>
                </button>
                <button
                  onClick={() => handleDownload('csv')}
                  className="w-full flex items-center gap-2.5 px-3 py-2 hover:bg-zinc-800 text-left text-zinc-200 group transition border-b border-zinc-800/80 mb-1"
                >
                  <FolderDown className="w-4 h-4 text-blue-400 group-hover:scale-110 transition shrink-0" />
                  <div className="flex flex-col">
                    <span className="font-medium text-blue-300">Descargar como CSV (.csv)</span>
                    <span className="text-[10px] text-zinc-400">Compatible con Excel UTF-8</span>
                  </div>
                </button>

                {/* Copy section */}
                <div className="px-3 py-1 text-[10px] font-semibold text-zinc-500 uppercase tracking-wider mb-1">
                  Copiar al Portapapeles
                </div>
                <button
                  onClick={() => copyToClipboard('csv')}
                  className="w-full flex items-center gap-2 px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-300"
                >
                  <Copy className="w-3.5 h-3.5 text-zinc-400" />
                  <span>Copiar como CSV</span>
                </button>
                <button
                  onClick={() => copyToClipboard('json')}
                  className="w-full flex items-center gap-2 px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-300"
                >
                  <FileCode className="w-3.5 h-3.5 text-amber-400" />
                  <span>Copiar como JSON</span>
                </button>
                <button
                  onClick={() => copyToClipboard('markdown')}
                  className="w-full flex items-center gap-2 px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-300"
                >
                  <FileText className="w-3.5 h-3.5 text-blue-400" />
                  <span>Copiar como Markdown</span>
                </button>
                <button
                  onClick={() => copyToClipboard('sql')}
                  className="w-full flex items-center gap-2 px-3 py-1.5 hover:bg-zinc-800 text-left text-zinc-300"
                >
                  <Database className="w-3.5 h-3.5 text-purple-400" />
                  <span>Copiar como SQL INSERT</span>
                </button>
              </div>
            )}
          </div>

          {copiedFormat && (
            <div className="flex items-center gap-1 text-emerald-400 animate-fade-in font-medium">
              <Check className="w-3.5 h-3.5" />
              <span className="capitalize">{copiedFormat} copiado!</span>
            </div>
          )}

          {savedNotice && (
            <div
              className="flex items-center gap-1.5 text-emerald-300 bg-emerald-950/80 border border-emerald-600/50 px-2.5 py-0.5 rounded-md animate-fade-in font-medium max-w-xs truncate"
              title={savedNotice}
            >
              <Check className="w-3.5 h-3.5 text-emerald-400 shrink-0" />
              <span className="truncate">{savedNotice}</span>
            </div>
          )}
        </div>
      </div>

      {/* Edición de filas */}
      {editing && result.columns.length > 0 && (
        <div className="min-h-8 px-3 py-1 bg-zinc-900/40 border-b border-zinc-800 flex items-center gap-2 text-xs shrink-0">
          <button
            onClick={addRow}
            disabled={editing.disabled}
            className="flex items-center gap-1 px-2 py-0.5 rounded text-zinc-300 hover:bg-zinc-800 disabled:opacity-40"
          >
            <Plus className="w-3.5 h-3.5 text-emerald-400" /> Fila
          </button>
          <button
            onClick={deleteRow}
            disabled={editing.disabled || !selectedRow}
            className="flex items-center gap-1 px-2 py-0.5 rounded text-zinc-300 hover:bg-zinc-800 disabled:opacity-40"
          >
            <Trash2 className="w-3.5 h-3.5 text-rose-400" />
            {selectedRow && !selectedRow.isNew && pending?.deletes.includes(selectedRow.row)
              ? 'No eliminar'
              : 'Eliminar fila'}
          </button>
          {editing.notice ? (
            <span className="flex items-center gap-1.5 text-amber-300 min-w-0">
              <span>{editing.notice}</span>
              <button onClick={() => editing.onNotice(null)} aria-label="Cerrar aviso" className="hover:text-amber-100">
                <X className="w-3 h-3" />
              </button>
            </span>
          ) : (
            changesCount === 0 && <span className="text-zinc-500">Doble clic en una celda para editarla</span>
          )}
          {changesCount > 0 && (
            <div className="ml-auto flex items-center gap-2 shrink-0">
              <span className="text-amber-300">
                {changesCount} {changesCount === 1 ? 'cambio' : 'cambios'} sin aplicar
              </span>
              <button
                onClick={() => {
                  setEditingCell(null);
                  setSelectedRow(null);
                  editing.onChange({ updates: {}, deletes: [], inserts: [] });
                }}
                disabled={editing.disabled}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-zinc-800 hover:bg-zinc-700 text-zinc-200 disabled:opacity-40"
              >
                <Undo2 className="w-3.5 h-3.5" /> Descartar
              </button>
              <button
                onClick={editing.onReview}
                disabled={editing.disabled}
                className="flex items-center gap-1 px-2 py-0.5 rounded bg-emerald-600 hover:bg-emerald-500 text-white font-medium disabled:opacity-40"
              >
                <ListChecks className="w-3.5 h-3.5" /> Revisar y aplicar
              </button>
            </div>
          )}
        </div>
      )}

      {/* Main Grid Viewport with Virtual Scrolling */}
      <div
        ref={scrollContainerRef}
        onScroll={handleScroll}
        className="flex-1 overflow-auto"
      >
        <table className="w-full border-collapse text-left font-mono text-xs select-text">
          {/* Header */}
          <thead className="bg-zinc-900 sticky top-0 z-10 border-b border-zinc-800 select-none">
            <tr>
              <th className="px-3 py-2 w-12 text-center text-zinc-600 border-r border-zinc-800/80 font-normal">
                #
              </th>
              {result.columns.map((col, idx) => {
                const isSorted = sortConfig?.colIndex === idx;

                return (
                  <th
                    key={idx}
                    onClick={() => toggleSort(idx)}
                    className={`px-3 py-2 border-r border-zinc-800/80 font-medium group cursor-pointer transition select-none ${
                      isSorted ? 'bg-zinc-800 text-emerald-300' : 'text-zinc-300 hover:bg-zinc-800/60'
                    }`}
                    title="Clic para ordenar (Ascendente / Descendente / Quitar orden)"
                  >
                    <div className="flex items-center justify-between gap-2">
                      <div className="flex items-center gap-1.5 min-w-0 truncate">
                        <span className="font-semibold text-zinc-100 truncate">{col.name}</span>
                        {isSorted ? (
                          sortConfig.direction === 'asc' ? (
                            <ArrowUp className="w-3.5 h-3.5 text-emerald-400 shrink-0" />
                          ) : (
                            <ArrowDown className="w-3.5 h-3.5 text-emerald-400 shrink-0" />
                          )
                        ) : (
                          <ArrowUpDown className="w-3 h-3 text-zinc-600 opacity-0 group-hover:opacity-100 transition shrink-0" />
                        )}
                      </div>
                      <span className="text-[10px] text-zinc-500 font-normal uppercase bg-zinc-950/60 px-1 rounded border border-zinc-800 shrink-0">
                        {col.data_type}
                      </span>
                    </div>
                  </th>
                );
              })}
            </tr>
          </thead>

          {/* Virtualized Body */}
          <tbody className="divide-y divide-zinc-900">
            {totalRows === 0 ? (
              <tr>
                <td
                  colSpan={result.columns.length + 1}
                  className="px-6 py-12 text-center text-zinc-500 italic select-none"
                >
                  {filterText
                    ? `No se encontraron filas que coincidan con "${filterText}".`
                    : 'La consulta no retornó datos.'}
                </td>
              </tr>
            ) : (
              <>
                {topPadding > 0 && (
                  <tr style={{ height: `${topPadding}px` }} aria-hidden="true">
                    <td colSpan={result.columns.length + 1} />
                  </tr>
                )}

                {visibleRows.map((row, vIdx) => {
                  const rIdx = startIndex + vIdx;
                  const isEven = rIdx % 2 === 0;
                  const oIdx = originalIndex.get(row) ?? -1;
                  const edits = pending?.updates[oIdx];
                  const isDeleted = pending?.deletes.includes(oIdx);

                  return (
                    <tr
                      key={rIdx}
                      style={{ height: `${ROW_HEIGHT}px` }}
                      className={`hover:bg-zinc-900/60 transition group ${
                        isEven ? 'bg-zinc-950' : 'bg-zinc-950/40'
                      } ${isDeleted ? 'line-through opacity-50 !bg-rose-950/50' : ''}`}
                    >
                      {/* Row Number */}
                      <td className="px-3 text-center text-zinc-600 bg-zinc-950/80 border-r border-zinc-800/80 text-[11px] select-none whitespace-nowrap">
                        {rIdx + 1}
                      </td>

                      {/* Cells */}
                      {row.map((original, cIdx) => {
                        const isEdited = edits !== undefined && cIdx in edits;
                        const cell = isEdited ? edits[cIdx] : original;
                        const isEditing =
                          editingCell && !editingCell.isNew && editingCell.row === oIdx && editingCell.col === cIdx;
                        const isNull = cell === null || cell === undefined;
                        const isSelected = selectedCell?.row === rIdx && selectedCell?.col === cIdx;
                        const isSortedColumn = sortConfig?.colIndex === cIdx;

                        return (
                          <td
                            key={cIdx}
                            onClick={() => {
                              setSelectedCell({ row: rIdx, col: cIdx, val: cell });
                              setSelectedRow({ isNew: false, row: oIdx });
                              // Con espera: el panel taparía la celda antes del doble clic.
                              window.clearTimeout(inspectorTimer.current);
                              if (!isEditing) inspectorTimer.current = window.setTimeout(() => setInspectorOpen(true), 300);
                            }}
                            onDoubleClick={() => !isEditing && startEditing(false, oIdx, cIdx)}
                            className={`px-3 border-r border-zinc-800/50 max-w-xs transition cursor-pointer select-text ${
                              isEditing ? 'relative' : 'truncate'
                            } ${
                              isEdited
                                ? 'bg-amber-900/40'
                                : isSelected
                                ? 'bg-emerald-950/60 outline outline-1 outline-emerald-500'
                                : isSortedColumn
                                ? 'bg-zinc-900/40 hover:bg-zinc-800/40'
                                : 'hover:bg-zinc-800/40'
                            }`}
                          >
                            {isEditing && cellEditor()}
                            {isNull ? (
                              <span className="text-zinc-600 italic font-sans text-[11px]">NULL</span>
                            ) : typeof cell === 'boolean' ? (
                              <span className={cell ? 'text-emerald-400 font-semibold' : 'text-rose-400 font-semibold'}>
                                {cell ? 'TRUE' : 'FALSE'}
                              </span>
                            ) : typeof cell === 'number' ? (
                              <span className="text-cyan-400">{cell}</span>
                            ) : (
                              <span className="text-zinc-200">{cellText(cell)}</span>
                            )}
                          </td>
                        );
                      })}
                    </tr>
                  );
                })}

                {bottomPadding > 0 && (
                  <tr style={{ height: `${bottomPadding}px` }} aria-hidden="true">
                    <td colSpan={result.columns.length + 1} />
                  </tr>
                )}
              </>
            )}

            {pending?.inserts.map((values, nIdx) => (
              <tr key={`nueva-${nIdx}`} style={{ height: `${ROW_HEIGHT}px` }} className="bg-emerald-950/40">
                <td
                  onClick={() => setSelectedRow({ isNew: true, row: nIdx })}
                  className="px-3 text-center text-emerald-400 border-r border-zinc-800/80 select-none cursor-pointer"
                >
                  +
                </td>
                {result.columns.map((_, cIdx) => {
                  const isEditing =
                    editingCell?.isNew && editingCell.row === nIdx && editingCell.col === cIdx;
                  const value = values[cIdx];
                  return (
                    <td
                      key={cIdx}
                      onClick={() => setSelectedRow({ isNew: true, row: nIdx })}
                      onDoubleClick={() => !isEditing && startEditing(true, nIdx, cIdx)}
                      className={`px-3 border-r border-zinc-800/50 max-w-xs cursor-pointer ${
                        isEditing ? 'relative' : 'truncate'
                      }`}
                    >
                      {isEditing && cellEditor()}
                      {value === undefined || value === null ? (
                        <span className="text-zinc-600 italic font-sans text-[11px]">
                          {value === null ? 'NULL' : 'por defecto'}
                        </span>
                      ) : (
                        <span className="text-zinc-200">{value}</span>
                      )}
                    </td>
                  );
                })}
              </tr>
            ))}
          </tbody>
        </table>
      </div>

      {/* Cell Value Inspector Drawer (DataGrip style value viewer) */}
      {selectedCell && inspectorOpen && (
        <div className="absolute right-0 bottom-0 top-10 w-96 bg-zinc-900/95 backdrop-blur-md border-l border-zinc-700 shadow-2xl flex flex-col z-20 animate-in slide-in-from-right duration-200">
          <div className="flex items-center justify-between px-4 py-2.5 border-b border-zinc-800">
            <div className="flex items-center gap-2 text-xs font-semibold text-zinc-300">
              <Maximize2 className="w-3.5 h-3.5 text-emerald-400" />
              <span>Inspector de Celda ({result.columns[selectedCell.col]?.name})</span>
            </div>
            <button
              onClick={() => setInspectorOpen(false)}
              className="text-zinc-400 hover:text-zinc-200 p-0.5 rounded hover:bg-zinc-800"
            >
              <X className="w-4 h-4" />
            </button>
          </div>

          <div className="p-4 flex-1 overflow-auto">
            <div className="text-xs text-zinc-500 mb-2">
              Tipo: <span className="font-mono text-zinc-300">{result.columns[selectedCell.col]?.data_type}</span>
            </div>
            <textarea
              readOnly
              value={(() => {
                const parsed = parseJsonCell(selectedCell.val, result.columns[selectedCell.col]?.data_type);
                return typeof parsed === 'object' && parsed !== null
                  ? JSON.stringify(parsed, null, 2)
                  : cellText(parsed);
              })()}
              className="w-full h-64 bg-zinc-950 border border-zinc-800 rounded-lg p-3 text-xs font-mono text-zinc-200 resize-none outline-none focus:border-zinc-700 select-all"
            />
          </div>

          <div className="p-3 border-t border-zinc-800 flex justify-end">
            <button
              onClick={() => {
                navigator.clipboard.writeText(cellText(selectedCell.val));
              }}
              className="flex items-center gap-1.5 px-3 py-1.5 bg-zinc-800 hover:bg-zinc-700 text-zinc-200 text-xs rounded transition"
            >
              <Copy className="w-3.5 h-3.5" />
              <span>Copiar Valor</span>
            </button>
          </div>
        </div>
      )}
    </div>
  );
};
