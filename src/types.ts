export type DriverType = 'postgres' | 'mysql' | 'sqlite';

export interface SshConfig {
  host: string;
  port: number;
  username: string;
  /** Clave privada; sin ella se entra con contraseña. */
  key_path?: string;
  /** Contraseña o frase de la clave. */
  password?: string;
}

/** Identidad de un servidor SSH que aún no se ha aceptado. */
export interface SshHostKey {
  host: string;
  port: number;
  key: string;
  fingerprint: string;
}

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
  /** Si está, se llega a la base a través de este servidor SSH. */
  ssh?: SshConfig;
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

export interface RoutineMetadata {
  name: string;
  kind: 'FUNCTION' | 'PROCEDURE';
  /** Vacío en MySQL, donde no hay dos con el mismo nombre. */
  arguments: string;
  returns: string | null;
  id: string | null;
}

export interface SchemaMetadata {
  name: string;
  tables: TableMetadata[];
  routines: RoutineMetadata[];
}

export interface DatabaseMetadata {
  database_name: string;
  schemas: SchemaMetadata[];
}

/** Tabla tal como la lee y escribe el diseñador. */
export interface TableDesign {
  name: string;
  primary_key: string[];
  primary_name: string | null;
  columns: {
    original: string | null;
    name: string;
    type: string;
    nullable: boolean;
    default: string | null;
    auto: boolean;
    comment: string;
    collation: string | null;
    on_update: string | null;
    locked: boolean;
  }[];
  indexes: {
    original: string | null;
    name: string;
    columns: string[];
    unique: boolean;
    constraint: boolean;
    locked: boolean;
  }[];
  foreign_keys: {
    original: string | null;
    name: string;
    columns: string[];
    ref_schema: string;
    ref_table: string;
    ref_columns: string[];
    on_update: string;
    on_delete: string;
    locked: boolean;
  }[];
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

/** Archivo .sql de una pestaña (mismos campos que en Rust). */
export interface TabFile {
  path: string;
  stamp: string;
  bom: boolean;
  crlf: boolean;
}

/** Lo que devuelve `open_sql_file`. */
export interface SqlFile extends Omit<TabFile, 'path'> {
  sql: string;
}

export interface SavedTab {
  id: string;
  title: string;
  /** `null`: llevaba una contraseña y no se guardó. */
  sql: string | null;
  connection_id: string | null;
  generated: boolean;
  file: TabFile | null;
  dirty: boolean;
}

export interface Workspace {
  active: string;
  tabs: SavedTab[];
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
  file?: TabFile;
  /** Contenido de `file`; sin él, la pestaña cuenta como modificada. */
  savedSql?: string;
  /** Cambia en cada ejecución, no al refrescar tras aplicar cambios. */
  resultKey?: number;
  resultSource?: EditSource;
  /** Columnas editables; se consultan al empezar a editar. */
  editColumns?: EditColumn[];
  edits?: PendingEdits;
  editNotice?: string | null;
}
