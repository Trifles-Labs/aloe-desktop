/* One open graph: what is on disk, what the user is still typing, and what a run is printing. */

import { useCallback, useEffect, useRef, useState } from "react";

import { useNativeEvent } from "../bridge";
import { editGraph, GRAPH_EVENT, openGraph, runGraph, stopGraph, type CellOutput, type CellStatus, type Graph, type GraphEvent, type Operation } from "./bridge";

const SAVE_AFTER_MS = 400;

/** A cell in the current or last run. `outputs` is null until the cell starts. */
export type LiveCell = { status: CellStatus | "waiting"; outputs: CellOutput[] | null; ms?: number };

function appendOutput(outputs: CellOutput[], output: CellOutput): CellOutput[] {
  const last = outputs[outputs.length - 1];
  if (output.output_type === "stream" && last?.output_type === "stream" && last.name === output.name) {
    return [...outputs.slice(0, -1), { ...last, text: `${last.text ?? ""}${output.text ?? ""}` }];
  }
  return [...outputs, output];
}

export function useGraph(path: string | null) {
  const [graph, setGraph] = useState<Graph | null>(null);
  const [live, setLive] = useState<Record<string, LiveCell>>({});
  const [running, setRunning] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const current = useRef(path);
  current.current = path;

  /* Requests go one at a time, so an older answer never lands on top of a newer one. */
  const queue = useRef<Promise<unknown>>(Promise.resolve());
  const request = useCallback((from: string, ask: () => Promise<Graph>) => {
    const next = queue.current.then(ask).then(
      (result) => {
        if (current.current === from) setGraph(result);
        return true;
      },
      (reason) => {
        if (current.current === from) setError(String(reason));
        return false;
      },
    );
    queue.current = next;
    return next;
  }, []);

  /* Code typed but not saved yet, by cell. It stays here until the disk has it, so a reload in the
     middle of typing doesn't put the old code back. */
  const drafts = useRef(new Map<string, string>());
  const timer = useRef<number | null>(null);

  const saveDrafts = useCallback(async (): Promise<boolean> => {
    if (timer.current !== null) window.clearTimeout(timer.current);
    timer.current = null;
    if (!path || drafts.current.size === 0) return true;
    const sent = [...drafts.current];
    const saved = await request(path, async () => {
      const result = await editGraph(path, sent.map(([cell, source]) => ({ op: "update", cell, source })));
      for (const [cell, source] of sent) if (drafts.current.get(cell) === source) drafts.current.delete(cell);
      return result;
    });
    return saved;
  }, [path, request]);

  const type = useCallback((cell: string, source: string) => {
    drafts.current.set(cell, source);
    if (timer.current !== null) window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => void saveDrafts(), SAVE_AFTER_MS);
  }, [saveDrafts]);

  const reload = useCallback(() => {
    if (path) void request(path, () => openGraph(path));
  }, [path, request]);

  useEffect(() => {
    setGraph(null);
    setLive({});
    setRunning(false);
    setError(null);
    if (!path) return;
    void request(path, async () => {
      const opened = await openGraph(path);
      if (current.current === path) setRunning(opened.runId !== null);
      return opened;
    });
    window.addEventListener("focus", reload);
    return () => {
      window.removeEventListener("focus", reload);
      // Leaving mid-sentence still saves the sentence.
      void saveDrafts();
      drafts.current = new Map();
    };
  }, [path, reload, request, saveDrafts]);

  useNativeEvent<GraphEvent>(GRAPH_EVENT, (event) => {
    if (event.path !== path) return;
    switch (event.type) {
      case "changed":
        reload();
        break;
      case "run-started":
        setRunning(true);
        setLive(Object.fromEntries(event.cells.map((cell) => [cell, { status: "waiting", outputs: null }])));
        break;
      case "cell":
        setLive((all) => ({
          ...all,
          [event.cell]: { status: event.status, ms: event.ms, outputs: event.status === "running" ? [] : (all[event.cell]?.outputs ?? null) },
        }));
        break;
      case "output":
        setLive((all) => {
          const cell = all[event.cell] ?? { status: "running" as const, outputs: [] };
          return { ...all, [event.cell]: { ...cell, outputs: appendOutput(cell.outputs ?? [], event.output) } };
        });
        break;
      case "run-finished":
        setRunning(false);
        // The file has the outputs now. Keep only how each cell ended.
        void request(event.path, () => openGraph(event.path)).then(() =>
          setLive((all) => Object.fromEntries(Object.entries(all).map(([id, cell]) => [id, { ...cell, outputs: null }]))),
        );
        break;
    }
  });

  const edit = useCallback(async (operations: Operation[]) => {
    if (!path) return false;
    setError(null);
    await saveDrafts();
    return request(path, () => editGraph(path, operations));
  }, [path, request, saveDrafts]);

  const run = useCallback(async (cells?: string[]) => {
    if (!path) return;
    setError(null);
    if (!(await saveDrafts())) return;
    try {
      await runGraph(path, cells);
    } catch (reason) {
      setError(String(reason));
    }
  }, [path, saveDrafts]);

  const stop = useCallback(async () => {
    if (!path) return;
    try {
      await stopGraph(path);
      setLive({});
    } catch (reason) {
      setError(String(reason));
    }
  }, [path]);

  const sourceOf = useCallback((cell: { id: string; source: string }) => drafts.current.get(cell.id) ?? cell.source, []);

  return { graph, live, running, error, clearError: () => setError(null), edit, run, stop, type, saveDrafts, sourceOf, reload };
}
