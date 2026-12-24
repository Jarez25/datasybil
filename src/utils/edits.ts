import type { EditChange, PendingEdits, QueryResult } from '../types';

export const noEdits: PendingEdits = { updates: {}, deletes: [], inserts: [] };

export const countEdits = (edits?: PendingEdits): number =>
  edits
    ? Object.keys(edits.updates).filter((row) => !edits.deletes.includes(Number(row))).length +
      edits.deletes.length +
      edits.inserts.length
    : 0;

/** Cambia una celda; `undefined` la devuelve a su valor original. */
export function setCell(
  edits: PendingEdits,
  target: { isNew: boolean; row: number; col: number },
  value: string | null | undefined,
): PendingEdits {
  const { isNew, row, col } = target;
  const cells = { ...(isNew ? edits.inserts[row] : edits.updates[row]) };
  if (value === undefined) delete cells[col];
  else cells[col] = value;

  if (isNew) return { ...edits, inserts: edits.inserts.map((r, i) => (i === row ? cells : r)) };
  const updates = { ...edits.updates, [row]: cells };
  if (Object.keys(cells).length === 0) delete updates[row];
  return { ...edits, updates };
}

/** Marca o desmarca una fila para eliminar; una fila nueva simplemente se quita. */
export function toggleDelete(edits: PendingEdits, isNew: boolean, row: number): PendingEdits {
  if (isNew) return { ...edits, inserts: edits.inserts.filter((_, i) => i !== row) };
  return {
    ...edits,
    deletes: edits.deletes.includes(row) ? edits.deletes.filter((r) => r !== row) : [...edits.deletes, row],
  };
}

/** Texto final de una celda editada. El campo de texto normaliza los saltos a \n. */
export function editedText(original: string | null, typed: string): string {
  return original?.includes('\r\n') ? typed.replace(/\r?\n/g, '\r\n') : typed;
}

/** Primero se elimina, luego se modifica y al final se inserta. */
export function toChanges(edits: PendingEdits, rows: QueryResult['rows']): EditChange[] {
  const cells = (set: Record<number, string | null>) =>
    Object.entries(set).map(([col, value]): [number, string | null] => [Number(col), value]);
  return [
    ...edits.deletes.map((row): EditChange => ({ kind: 'delete', row: rows[row] })),
    ...Object.entries(edits.updates)
      .filter(([row]) => !edits.deletes.includes(Number(row)))
      .map(([row, set]): EditChange => ({ kind: 'update', row: rows[Number(row)], set: cells(set) })),
    ...edits.inserts.map((set): EditChange => ({ kind: 'insert', set: cells(set) })),
  ];
}
