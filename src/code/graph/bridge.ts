/* The Graph pane's side of the native graph commands (src-tauri/src/graph). A graph is a notebook
 * file; the native side owns it, applies every edit to what is on disk, and runs the cells. */

import { invoke } from "@tauri-apps/api/core";

export type Language = "python" | "javascript" | "shell" | "ai" | "note";

/** One notebook output, as in the .ipynb format. */
export type CellOutput = {
  output_type: "stream" | "display_data" | "execute_result" | "error" | string;
  name?: string;
  text?: string | string[];
  data?: Record<string, unknown>;
  ename?: string;
  evalue?: string;
  traceback?: string[];
};

export type Cell = {
  id: string;
  name: string;
  language: Language;
  source: string;
  outputs: CellOutput[];
  /** Variable name → id of the cell its value comes from. */
  inputs: Record<string, string>;
  /** Variable name → what it is while nothing is wired to it. */
  values: Record<string, unknown>;
  /** Cells it runs after, or only when that cell's value was `when`. */
  after: Array<{ from: string; when?: boolean }>;
  options: Record<string, unknown>;
  /** Shown as its pins only. */
  collapsed: boolean;
  /** What sort of value it last gave. */
  kind: string | null;
  /** Set on a frame: a note drawn behind other cells. */
  width: number | null;
  height: number | null;
  x: number;
  y: number;
  /** The kernel holds this cell's value, computed from its code as it is now. */
  fresh: boolean;
};

export type Graph = { path: string; cells: Cell[]; runId: string | null };

export type Operation =
  | { op: "add"; name?: string; language?: Language; source?: string; inputs?: Record<string, string>; values?: Record<string, unknown>; options?: Record<string, unknown>; collapsed?: boolean; x?: number; y?: number; width?: number; height?: number }
  | { op: "update"; cell: string; name?: string; language?: Language; source?: string; collapsed?: boolean; options?: Record<string, unknown> }
  | { op: "remove"; cell: string }
  | { op: "connect"; from: string; to: string; as?: string }
  | { op: "disconnect"; to: string; as: string }
  | { op: "set_value"; cell: string; as: string; value: unknown }
  | { op: "remove_input"; cell: string; as: string }
  | { op: "then"; from: string; to: string; when?: boolean }
  | { op: "remove_then"; from: string; to: string }
  | { op: "resize"; cell: string; width: number; height: number }
  | { op: "move"; cell: string; x: number; y: number }
  | { op: "clear_outputs"; cell?: string };

export type CellStatus = "running" | "ok" | "error" | "blocked" | "skipped" | "stopped";

export type GraphEvent = { path: string } & (
  | { type: "changed" }
  | { type: "run-started"; runId: string; cells: string[] }
  | { type: "cell"; runId: string; cell: string; status: CellStatus; ms?: number }
  | { type: "output"; runId: string; cell: string; output: CellOutput }
  | { type: "run-finished"; runId: string; stopped: boolean }
);

export const GRAPH_EVENT = "agent://graph";

export const listGraphs = (project: string) => invoke<Array<{ path: string; name: string }>>("graph_list", { project });
export const createGraph = (project: string, name: string) => invoke<Graph>("graph_create", { project, name });
export const openGraph = (path: string) => invoke<Graph>("graph_open", { path });
export const editGraph = (path: string, operations: Operation[]) => invoke<Graph>("graph_edit", { path, operations });
export const runGraph = (path: string, cells?: string[]) => invoke<string>("graph_run", { path, cells: cells ?? null });
export const stopGraph = (path: string) => invoke<void>("graph_stop", { path });

export const isNotebook = (path: string) => path.toLowerCase().endsWith(".ipynb");

const isFrame = (cell: Cell) => cell.width !== null;
export { isFrame };

function addCopy(cell: Cell, name: string, by: { x: number; y: number }): Operation {
  return {
    op: "add",
    name,
    language: cell.language,
    source: cell.source,
    values: cell.values,
    options: cell.options,
    collapsed: cell.collapsed,
    x: cell.x + by.x,
    y: cell.y + by.y,
    ...(isFrame(cell) ? { width: cell.width ?? 0, height: cell.height ?? 0 } : {}),
  };
}

/** The operations that bring removed cells back, with every wire that touched them. */
export function restoreOperations(cells: Cell[], removed: Set<string>): Operation[] {
  const name = new Map(cells.map((cell) => [cell.id, cell.name]));
  return [
    ...cells.filter((cell) => removed.has(cell.id)).map((cell) => addCopy(cell, cell.name, { x: 0, y: 0 })),
    ...cells.flatMap((cell) => [
      ...Object.entries(cell.inputs)
        .filter(([, from]) => removed.has(cell.id) || removed.has(from))
        .map(([variable, from]): Operation => ({ op: "connect", from: name.get(from) ?? from, to: cell.name, as: variable })),
      ...cell.after
        .filter(({ from }) => removed.has(cell.id) || removed.has(from))
        .map(({ from, when }): Operation => ({ op: "then", from: name.get(from) ?? from, to: cell.name, when })),
    ]),
  ];
}

/** The operations that add copies of some cells, wired to each other as the originals were. */
export function copyOperations(copied: Cell[], rename: (name: string) => string, by: { x: number; y: number }): Operation[] {
  const name = new Map(copied.map((cell) => [cell.id, rename(cell.name)]));
  const named = (id: string) => name.get(id) as string;
  return [
    ...copied.map((cell) => addCopy(cell, named(cell.id), by)),
    ...copied.flatMap((cell) => [
      ...Object.entries(cell.inputs).filter(([, from]) => name.has(from)).map(([variable, from]): Operation => ({ op: "connect", from: named(from), to: named(cell.id), as: variable })),
      ...cell.after.filter(({ from }) => name.has(from)).map(({ from, when }): Operation => ({ op: "then", from: named(from), to: named(cell.id), when })),
    ]),
  ];
}
