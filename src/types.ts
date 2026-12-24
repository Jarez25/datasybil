export type DriverType = 'postgres' | 'mysql' | 'sqlite';

export interface ConnectionConfig {
  id: string;
  name: string;
  driver: DriverType;
  host?: string;
  port?: number;
  username?: string;
  password?: string;
  database?: string;
  file_path?: string;
  ssl_mode?: string;
  /** Solo SQLite, al crear la conexión. */
  create_if_missing?: boolean;
}

export interface ColumnMetadata {
  name: string;
  data_type: string;
  is_nullable: boolean;
  is_primary_key: boolean;
}

export interface TableMetadata {
  name: string;
  schema?: string;
  table_type: string;
  columns: ColumnMetadata[];
  row_count_estimate?: number;
}

export interface SchemaMetadata {
  name: string;
  tables: TableMetadata[];
}

export interface DatabaseMetadata {
  database_name: string;
  schemas: SchemaMetadata[];
}

export interface ColumnInfo {
  name: string;
  data_type: string;
}

export interface QueryResult {
  columns: ColumnInfo[];
  rows: (string | number | boolean | null | object)[][];
  execution_time_ms: number;
  rows_affected: number;
  notice?: string;
  /** Estado de la sesión al terminar; se exige el mismo para editar. */
  epoch: number;
}

/** De dónde salió el resultado mostrado (mismos campos que en Rust). */
export interface EditSource {
  id: string;
  session_id: string;
  epoch: number;
  sql: string;
  columns: string[];
}

export interface EditColumn {
  editable: boolean;
  nullable: boolean;
  primary_key: boolean;
}

/** Cambios sin aplicar: índice de fila original → columna → texto o NULL. */
export interface PendingEdits {
  updates: Record<number, Record<number, string | null>>;
  deletes: number[];
  inserts: Record<number, string | null>[];
}

export type EditChange =
  | { kind: 'update'; row: QueryResult['rows'][number]; set: [number, string | null][] }
  | { kind: 'delete'; row: QueryResult['rows'][number] }
  | { kind: 'insert'; set: [number, string | null][] };

export interface HistoryEntry {
  at: number;
  connection_id: string;
  connection_name: string;
  sql: string;
  ok: boolean;
  summary: string;
}

export interface QueryTab {
  id: string;
  title: string;
  sql: string;
  connectionId: string | null;
  result: QueryResult | null;
  isExecuting: boolean;
  error: string | null;
  /** Registro de la última ejecución, una línea por sentencia. */
  messages?: string[];
  /** SQL generado al abrir una tabla: si no se edita, la pestaña se reutiliza. */
  generatedSql?: string;
  /** Cambia en cada ejecución, no al refrescar tras aplicar cambios. */
  resultKey?: number;
  resultSource?: EditSource;
  /** Columnas editables; se consultan al empezar a editar. */
  editColumns?: EditColumn[];
  edits?: PendingEdits;
  editNotice?: string | null;
}
