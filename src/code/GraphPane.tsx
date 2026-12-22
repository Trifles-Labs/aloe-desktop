/* Graph: a notebook in the project, as cells on a canvas wired by the values they pass.
 *
 * The user and Aloe work on the same file. Every change here is sent as a small operation and the
 * native side answers with the file as it now is, so neither overwrites the other. */

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import {
  Background,
  Controls,
  EdgeChangeset,
  NodeChangeset,
  Panel,
  ReactFlow,
  ReactFlowProvider,
  SelectionMode,
  useReactFlow,
  type Connection,
  type Edge,
} from "@xyflow/react";
import { FilePlus2, LayoutGrid, Play, Plus, Sparkles, Square, SquareDashed, X } from "lucide-react";

import { cn } from "@aloe/ui/lib/utils";
import { PaneMessage } from "./ChangesPane";
import { useCodeChangeEvents, useNativeEvent } from "./bridge";
import { addBlock, conditionOf, freeName, type Block, type Loose } from "./graph/blocks";
import { copyOperations, createGraph, GRAPH_EVENT, isFrame, isNotebook, listGraphs, restoreOperations, type Cell, type GraphEvent, type Operation } from "./graph/bridge";
import CellNode, { CellActionsContext, FrameNode, inputHandle, NEW_INPUT, type CellActions, type CellFlowNode } from "./graph/CellNode";
import { colorOf } from "./graph/kinds";
import { definedNames, disposeModels } from "./graph/monaco";
import Palette from "./graph/Palette";
import { useGraph } from "./graph/useGraph";
import "./graph/graph.css";

const OPEN_KEY = "aloe_code_graph";
const nodeTypes = { cell: CellNode, frame: FrameNode };

/** What the user has open and selected, told to Aloe with their next message. */
export type GraphFocus = { path: string; selected: string[]; failed: string[] };

type Props = {
  projectPath: string | null;
  conversationId: string | null;
  /** A notebook another pane asked to show; `nonce` repeats a request for the same path. */
  openRequest: { path: string; nonce: number } | null;
  onFocus: (focus: GraphFocus | null) => void;
  /** Takes the user to the chat to type a request. */
  onAskAloe: () => void;
};

function lastOpened(project: string): string | null {
  try {
    return (JSON.parse(window.localStorage.getItem(OPEN_KEY) ?? "{}") as Record<string, string>)[project] ?? null;
  } catch {
    return null;
  }
}

function rememberOpened(project: string, path: string) {
  try {
    const all = JSON.parse(window.localStorage.getItem(OPEN_KEY) ?? "{}") as Record<string, string>;
    window.localStorage.setItem(OPEN_KEY, JSON.stringify({ ...all, [project]: path }));
  } catch {
    // Only a convenience.
  }
}

export default function GraphPane({ projectPath, conversationId, openRequest, onFocus, onAskAloe }: Props) {
  const [graphs, setGraphs] = useState<Array<{ path: string; name: string }> | null>(null);
  const [path, setPath] = useState<string | null>(null);
  const [listError, setListError] = useState<string | null>(null);

  const show = useCallback((next: string) => {
    setPath(next);
    if (projectPath) rememberOpened(projectPath, next);
  }, [projectPath]);

  const refresh = useCallback(async () => {
    if (!projectPath) return;
    try {
      const found = await listGraphs(projectPath);
      setGraphs(found);
      setListError(null);
      // The graph from last time, or the newest.
      setPath((current) => {
        if (current && found.some((graph) => graph.path === current)) return current;
        const last = lastOpened(projectPath);
        return found.find((graph) => graph.path === last)?.path ?? found[0]?.path ?? null;
      });
    } catch (reason) {
      setListError(String(reason));
    }
  }, [projectPath]);

  useEffect(() => {
    setGraphs(null);
    setPath(null);
    void refresh();
  }, [refresh]);
  useEffect(() => {
    if (openRequest) show(openRequest.path);
  }, [openRequest, show]);
  // Aloe made a new one, or wrote a notebook with its ordinary file tools.
  const known = (changed: string) => graphs?.some((graph) => graph.path === changed) ?? false;
  useNativeEvent<GraphEvent>(GRAPH_EVENT, (event) => {
    if (event.type === "changed" && !known(event.path)) void refresh();
  });
  useCodeChangeEvents(conversationId, (changed) => {
    if (isNotebook(changed) && !known(changed)) void refresh();
  });

  if (!projectPath) return <PaneMessage title="No project open">Open a project to see its graphs.</PaneMessage>;
  return (
    <ReactFlowProvider key={path ?? "none"}>
      <GraphView
        path={path}
        graphs={graphs}
        listError={listError}
        conversationId={conversationId}
        onOpen={show}
        onFocus={onFocus}
        onAskAloe={onAskAloe}
        onCreate={async (name) => {
          const created = await createGraph(projectPath, name);
          await refresh();
          show(created.path);
        }}
      />
    </ReactFlowProvider>
  );
}

type ViewProps = {
  path: string | null;
  graphs: Array<{ path: string; name: string }> | null;
  listError: string | null;
  conversationId: string | null;
  onOpen: (path: string) => void;
  onCreate: (name: string) => Promise<void>;
  onFocus: (focus: GraphFocus | null) => void;
  onAskAloe: () => void;
};

/** What Ctrl+C copied, kept across graphs. */
let clipboard: Cell[] = [];

type PaletteState = { at: { x: number; y: number }; spot: { x: number; y: number }; loose: Loose | null };

const EDITABLE = "input, textarea, select, [contenteditable=true], .monaco-editor";

function GraphView({ path, graphs, listError, conversationId, onOpen, onCreate, onFocus, onAskAloe }: ViewProps) {
  const { graph, live, running, error, clearError, edit, run, stop, type, saveDrafts, sourceOf, reload } = useGraph(path);
  const flow = useReactFlow<CellFlowNode, Edge>();
  const canvas = useRef<HTMLDivElement>(null);
  const [nodes, setNodes] = useState<CellFlowNode[]>([]);
  const [edges, setEdges] = useState<Edge[]>([]);
  const [removed, setRemoved] = useState<{ label: string; operations: Operation[] } | null>(null);
  const [palette, setPalette] = useState<PaletteState | null>(null);
  const [menu, setMenu] = useState<{ x: number; y: number; cell: string } | null>(null);
  const [editing, setEditing] = useState<string | null>(null);
  /** Cells to select once the file has them. */
  const selectNext = useRef<Set<string> | null>(null);
  const pointer = useRef({ x: 0, y: 0 });

  useCodeChangeEvents(conversationId, (changed) => {
    if (changed === path) reload();
  });
  useEffect(() => disposeModels, []);

  useEffect(() => {
    if (!graph) return;
    const byId = new Map(graph.cells.map((cell) => [cell.id, cell]));
    const branching = new Set(graph.cells.flatMap((cell) => cell.after.filter(({ when }) => typeof when === "boolean").map(({ from }) => from)));
    const defined = graph.cells.map((cell) => ({ id: cell.id, language: cell.language, names: definedNames(cell.language, cell.source) }));
    const select = selectNext.current;
    if (select && graph.cells.some((cell) => select.has(cell.name))) selectNext.current = null;
    else if (select) return;
    setNodes((before) => {
      const old = new Map(before.map((node) => [node.id, node]));
      return graph.cells.map((cell): CellFlowNode => {
        const node = old.get(cell.id);
        const frame = isFrame(cell);
        return {
          ...node,
          id: cell.id,
          type: frame ? "frame" : "cell",
          dragHandle: "header",
          position: node?.dragging ? node.position : { x: cell.x, y: cell.y },
          selected: select ? select.has(cell.name) : node?.selected,
          ...(frame ? { width: cell.width ?? 0, height: cell.height ?? 0, zIndex: -1 } : {}),
          data: {
            cell,
            source: sourceOf(cell),
            live: live[cell.id],
            kinds: Object.fromEntries(Object.entries(cell.inputs).map(([variable, from]) => [variable, byId.get(from)?.kind ?? null])),
            branches: branching.has(cell.id),
            shared: editing === cell.id ? [...new Set(defined.filter((other) => other.id !== cell.id && other.language === cell.language).flatMap((other) => other.names))] : [],
            editing: editing === cell.id,
          },
        };
      });
    });
  }, [editing, graph, live, sourceOf]);

  useEffect(() => {
    if (!graph) return;
    const byId = new Map(graph.cells.map((cell) => [cell.id, cell]));
    setEdges((before) => {
      const selected = new Set(before.filter((edge) => edge.selected).map((edge) => edge.id));
      return graph.cells.flatMap((cell) => {
        const animated = live[cell.id]?.status === "running";
        const data = Object.entries(cell.inputs).map(([variable, from]): Edge => {
          const id = `${cell.id}:${variable}`;
          return { id, source: from, sourceHandle: "out", target: cell.id, targetHandle: inputHandle(variable), selected: selected.has(id), animated, style: { stroke: selected.has(id) ? undefined : colorOf(byId.get(from)?.kind) } };
        });
        const exec = cell.after.map(({ from, when }): Edge => {
          const id = `then:${cell.id}:${from}`;
          return { id, source: from, sourceHandle: when === true ? "true" : when === false ? "false" : "then", target: cell.id, targetHandle: "exec", selected: selected.has(id), animated, className: "aloe-exec-wire" };
        });
        return [...data, ...exec];
      });
    });
  }, [graph, live]);

  /* What the user is looking at, for Aloe. */
  const chosen = nodes.filter((node) => node.selected).map((node) => node.data.cell.name);
  const chosenKey = chosen.join(" ");
  const failedKey = nodes.filter((node) => node.data.live?.status === "error").map((node) => node.data.cell.name).join(" ");
  useEffect(() => {
    onFocus(path ? { path, selected: chosenKey.split(" ").filter(Boolean), failed: failedKey.split(" ").filter(Boolean) } : null);
  }, [chosenKey, failedKey, onFocus, path]);
  useEffect(() => () => onFocus(null), [onFocus]);

  const select = useCallback((ids: Set<string>) => setNodes((all) => all.map((node) => (Boolean(node.selected) === ids.has(node.id) ? node : { ...node, selected: ids.has(node.id) }))), []);

  const removeCells = useCallback((ids: string[]) => {
    if (!graph || ids.length === 0) return;
    const gone = new Set(ids);
    const cells = graph.cells.map((cell) => ({ ...cell, source: sourceOf(cell) }));
    const names = cells.filter((cell) => gone.has(cell.id)).map((cell) => (isFrame(cell) ? "frame" : cell.name));
    setRemoved({ label: names.length === 1 ? `Deleted ${names[0]}` : `Deleted ${names.length} nodes`, operations: restoreOperations(cells, gone) });
    void edit(ids.map((cell) => ({ op: "remove", cell })));
  }, [edit, graph, sourceOf]);

  const askAbout = useCallback((cell: string) => {
    select(new Set([cell]));
    onAskAloe();
  }, [onAskAloe, select]);

  const focusCanvas = useCallback(() => canvas.current?.focus({ preventScroll: true }), []);
  const actions = useMemo<CellActions>(() => ({
    edit,
    type,
    save: () => void saveDrafts(),
    run: (cell) => void run([cell]),
    open: (cell) => {
      setEditing(cell);
      if (!cell) focusCanvas();
    },
    askAloe: askAbout,
    busy: running,
  }), [askAbout, edit, focusCanvas, run, running, saveDrafts, type]);

  const inside = (x: number, y: number) => {
    const box = canvas.current?.getBoundingClientRect();
    return { x: x - (box?.left ?? 0), y: y - (box?.top ?? 0) };
  };
  const openPalette = (x: number, y: number, loose: Loose | null = null) => {
    setMenu(null);
    setPalette({ at: inside(x, y), spot: flow.screenToFlowPosition({ x, y }), loose });
  };
  const middle = () => {
    const box = canvas.current?.getBoundingClientRect();
    return { x: (box?.left ?? 0) + (box?.width ?? 0) / 2, y: (box?.top ?? 0) + (box?.height ?? 0) / 3 };
  };

  const pick = async (block: Block) => {
    if (!graph || !palette) return;
    const { name, operations } = addBlock(block, palette.spot, new Set(graph.cells.map((cell) => cell.name)), palette.loose);
    setPalette(null);
    selectNext.current = new Set([name]);
    if (!(await edit(operations))) selectNext.current = null;
    focusCanvas();
  };

  const paste = async (cells: Cell[], by: { x: number; y: number }) => {
    if (!graph || cells.length === 0) return;
    const taken = new Set(graph.cells.map((cell) => cell.name));
    const names: string[] = [];
    const rename = (name: string) => {
      const free = freeName(name.replace(/_\d+$/, ""), taken);
      taken.add(free);
      names.push(free);
      return free;
    };
    const operations = copyOperations(cells, rename, by);
    selectNext.current = new Set(names);
    if (!(await edit(operations))) selectNext.current = null;
  };

  const selectedIds = () => nodes.filter((node) => node.selected).map((node) => node.id);
  const cellsOf = (ids: string[]) => (graph?.cells ?? []).filter((cell) => ids.includes(cell.id)).map((cell) => ({ ...cell, source: sourceOf(cell) }));

  const frame = (ids: string[]) => {
    const around = nodes.filter((node) => ids.includes(node.id));
    if (!graph) return;
    const box = around.length ? flow.getNodesBounds(around) : { ...flow.screenToFlowPosition(middle()), width: 320, height: 180 };
    const name = freeName("frame", new Set(graph.cells.map((cell) => cell.name)));
    void edit([{ op: "add", name, language: "note", source: "Comment", x: Math.round(box.x - 24), y: Math.round(box.y - 56), width: Math.round(box.width + 48), height: Math.round(box.height + 80) }]);
  };

  /** What sits wholly inside a frame. */
  const heldBy = (box: CellFlowNode) => nodes.filter((node) => {
    const size = flow.getInternalNode(node.id)?.measured ?? {};
    return node.id !== box.id && node.position.x >= box.position.x && node.position.y >= box.position.y && node.position.x + (size.width ?? 0) <= box.position.x + (box.width ?? 0) && node.position.y + (size.height ?? 0) <= box.position.y + (box.height ?? 0);
  });

  /** Columns along the wires, with the sizes the nodes really have. */
  const tidy = () => {
    if (!graph) return;
    const picked = selectedIds();
    const cells = graph.cells.filter((cell) => !isFrame(cell) && (picked.length < 2 || picked.includes(cell.id)));
    const sizeOf = (id: string) => flow.getInternalNode(id)?.measured ?? {};
    const moves = tidyMoves(cells, sizeOf);
    // Frames go along: each one is refitted around what it held.
    const at = new Map(graph.cells.map((cell) => [cell.id, { x: cell.x, y: cell.y }]));
    for (const move of moves) if (move.op === "move") at.set(move.cell, { x: move.x, y: move.y });
    const refit = nodes.filter((node) => node.type === "frame").flatMap((node): Operation[] => {
      const held = heldBy(node);
      if (!held.some(({ id }) => moves.some((move) => move.op === "move" && move.cell === id))) return [];
      const boxes = held.map(({ id }) => ({ ...(at.get(id) ?? { x: 0, y: 0 }), ...sizeOf(id) }));
      const left = Math.min(...boxes.map((box) => box.x)) - 24;
      const top = Math.min(...boxes.map((box) => box.y)) - 56;
      return [
        { op: "move", cell: node.id, x: Math.round(left), y: Math.round(top) },
        { op: "resize", cell: node.id, width: Math.round(Math.max(...boxes.map((box) => box.x + (box.width ?? 0))) + 24 - left), height: Math.round(Math.max(...boxes.map((box) => box.y + (box.height ?? 0))) + 24 - top) },
      ];
    });
    void edit([...moves, ...refit]);
  };

  /** This cell and everything after it. */
  const runFrom = (start: string) => {
    if (!graph) return;
    const reached = new Set([start]);
    for (let size = 0; size !== reached.size; ) {
      size = reached.size;
      for (const cell of graph.cells) if (Object.values(cell.inputs).some((from) => reached.has(from)) || cell.after.some(({ from }) => reached.has(from))) reached.add(cell.id);
    }
    void run([...reached]);
  };

  const connect = ({ source, sourceHandle, target, targetHandle }: Connection) => {
    const from = graph?.cells.find((cell) => cell.id === source);
    const to = graph?.cells.find((cell) => cell.id === target);
    if (!from || !to) return;
    if (targetHandle === "exec") return void edit([{ op: "then", from: source, to: target, when: conditionOf(sourceHandle) }]);
    // Dropped on an existing input: that input now comes from here.
    if (targetHandle?.startsWith("in:")) return void edit([{ op: "connect", from: source, to: target, as: targetHandle.slice(3) }]);
    if (Object.values(to.inputs).includes(source)) return;
    void edit([{ op: "connect", from: source, to: target, as: freeName(from.name, new Set([...Object.keys(to.inputs), ...Object.keys(to.values)])) }]);
  };

  /* Moving a frame moves what sat inside it when the drag began. */
  const carried = useRef<{ frame: string; from: { x: number; y: number }; cells: Map<string, { x: number; y: number }> } | null>(null);
  const beginDrag = (node: CellFlowNode, dragged: CellFlowNode[]) => {
    carried.current = null;
    if (node.type !== "frame") return;
    const own = new Set(dragged.map((other) => other.id));
    const cells = new Map(heldBy(node).filter((other) => !own.has(other.id)).map((other) => [other.id, other.position]));
    carried.current = { frame: node.id, from: node.position, cells };
  };
  const carry = (node: CellFlowNode) => {
    const load = carried.current;
    if (!load || load.frame !== node.id || !load.cells.size) return;
    const by = { x: node.position.x - load.from.x, y: node.position.y - load.from.y };
    setNodes((all) => all.map((other) => {
      const start = load.cells.get(other.id);
      return start ? { ...other, position: { x: start.x + by.x, y: start.y + by.y } } : other;
    }));
  };
  const endDrag = (node: CellFlowNode, dragged: CellFlowNode[]) => {
    const load = carried.current;
    carried.current = null;
    const moves = new Map(dragged.map((other) => [other.id, other.position]));
    if (load?.frame === node.id) for (const [id, start] of load.cells) moves.set(id, { x: start.x + node.position.x - load.from.x, y: start.y + node.position.y - load.from.y });
    void edit([...moves].map(([cell, at]) => ({ op: "move", cell, x: Math.round(at.x), y: Math.round(at.y) })));
  };

  const onKeyDown = (event: React.KeyboardEvent) => {
    if ((event.target as HTMLElement).closest(EDITABLE)) {
      if (event.key === "Escape") {
        setEditing(null);
        focusCanvas();
      }
      return;
    }
    const mod = event.ctrlKey || event.metaKey;
    const key = event.key.toLowerCase();
    const ids = selectedIds();
    if (key === "delete" || key === "backspace") {
      const cut = edges.filter((edge) => edge.selected);
      if (ids.length) removeCells(ids);
      else if (cut.length) void edit(cut.map(disconnect));
      else return;
    } else if (mod && key === "c" && ids.length) clipboard = cellsOf(ids);
    else if (mod && key === "x" && ids.length) {
      clipboard = cellsOf(ids);
      removeCells(ids);
    } else if (mod && key === "v" && clipboard.length) {
      const at = flow.screenToFlowPosition(pointer.current);
      void paste(clipboard, { x: Math.round(at.x - Math.min(...clipboard.map((cell) => cell.x))), y: Math.round(at.y - Math.min(...clipboard.map((cell) => cell.y))) });
    } else if (mod && key === "d" && ids.length) void paste(cellsOf(ids), { x: 40, y: 40 });
    else if (mod && key === "a") select(new Set(nodes.map((node) => node.id)));
    else if (mod && key === "enter") void run(ids.length ? cellsOf(ids).filter((cell) => cell.language !== "note").map((cell) => cell.id) : undefined);
    else if (!mod && key === "c" && ids.length) frame(ids);
    else if (!mod && key === "f") void flow.fitView({ nodes: ids.length ? ids.map((id) => ({ id })) : undefined, duration: 200, maxZoom: 1, padding: 0.15 });
    else if (key === "tab" && event.target === canvas.current) openPalette(pointer.current.x, pointer.current.y);
    else if (key === "f2" && ids.length === 1) canvas.current?.querySelector(`[data-id="${CSS.escape(ids[0])}"] header button[title^="Double"]`)?.dispatchEvent(new MouseEvent("dblclick", { bubbles: true }));
    else if (key === "escape") select(new Set());
    else return;
    event.preventDefault();
  };

  const cells = graph?.cells ?? [];
  const menuCell = cells.find((cell) => cell.id === menu?.cell);
  const menuIds = menuCell ? (selectedIds().includes(menuCell.id) ? selectedIds() : [menuCell.id]) : [];

  return (
    <CellActionsContext.Provider value={actions}>
      <Toolbar path={path} graphs={graphs} running={running} canRun={cells.some((cell) => cell.language !== "note")} hasState={cells.some((cell) => cell.fresh)} onOpen={onOpen} onCreate={onCreate} onRun={() => void run()} onStop={() => void stop()} />
      {error || listError ? (
        <div role="alert" className="flex items-start gap-2 border-b border-edge bg-danger/10 px-3 py-2 text-xs text-danger">
          <span className="min-w-0 flex-1 break-words">{error ?? listError}</span>
          {error ? <button type="button" onClick={clearError} aria-label="Dismiss"><X className="h-3.5 w-3.5" /></button> : null}
        </div>
      ) : null}
      {path ? (
        <div
          ref={canvas}
          tabIndex={0}
          aria-label="Graph canvas"
          className="relative min-h-0 flex-1 outline-none"
          onKeyDown={onKeyDown}
          onPointerMove={(event) => { pointer.current = { x: event.clientX, y: event.clientY }; }}
        >
          {graph ? (
            <ReactFlow<CellFlowNode, Edge>
              className="aloe-graph"
              nodes={nodes}
              edges={edges}
              nodeTypes={nodeTypes}
              onNodesChange={(changes) => setNodes((all) => new NodeChangeset<CellFlowNode>(changes.toArray().filter((change) => change.type !== "remove")).applyTo(all))}
              onEdgesChange={(changes) => setEdges((all) => new EdgeChangeset<Edge>(changes.toArray().filter((change) => change.type !== "remove")).applyTo(all))}
              onNodeDragStart={(_event, node, dragged) => beginDrag(node, dragged)}
              onNodeDrag={(_event, node) => carry(node)}
              onNodeDragStop={(_event, node, dragged) => endDrag(node, dragged)}
              onConnect={connect}
              isValidConnection={({ sourceHandle, targetHandle }) => (sourceHandle === "out") === (targetHandle !== "exec")}
              onConnectEnd={(event, state) => {
                if (state.isValid || !state.fromNode || !state.fromHandle?.id) return;
                const loose: Loose = { cell: state.fromNode.id, handle: state.fromHandle.id, type: state.fromHandle.type };
                const at = "changedTouches" in event ? event.changedTouches[0] : event;
                const over = (event.target as HTMLElement).closest<HTMLElement>(".react-flow__node-cell")?.dataset.id;
                // Let go on a pin that can't take it: nothing happens.
                if ((event.target as HTMLElement).closest(".react-flow__handle")) return;
                // Let go on a node's body: use its spare pin. On empty space: offer something new.
                if (over && over !== loose.cell) {
                  if (loose.type === "source") connect({ source: loose.cell, sourceHandle: loose.handle, target: over, targetHandle: loose.handle === "out" ? NEW_INPUT : "exec" });
                  else connect({ source: over, sourceHandle: loose.handle === "exec" ? "then" : "out", target: loose.cell, targetHandle: loose.handle });
                } else if (!over) openPalette(at.clientX, at.clientY, loose);
              }}
              onEdgeDoubleClick={(_event, edge) => void edit([disconnect(edge)])}
              onPaneClick={() => {
                setEditing(null);
                setMenu(null);
                focusCanvas();
              }}
              onNodeClick={(event) => {
                setMenu(null);
                if (!(event.target as HTMLElement).closest(`${EDITABLE}, button, [role=button]`)) focusCanvas();
              }}
              onPaneContextMenu={(event) => {
                event.preventDefault();
                openPalette(event.clientX, event.clientY);
              }}
              onNodeContextMenu={(event, node) => {
                if ((event.target as HTMLElement).closest(EDITABLE)) return;
                event.preventDefault();
                setPalette(null);
                setMenu({ ...inside(event.clientX, event.clientY), cell: node.id });
              }}
              deleteKeyCode={null}
              selectionOnDrag
              selectionKeyCode={null}
              multiSelectionKeyCode={["Shift", "Control", "Meta"]}
              panOnDrag={[1, 2]}
              selectionMode={SelectionMode.Partial}
              connectionRadius={24}
              panOnScroll
              zoomOnDoubleClick={false}
              minZoom={0.15}
              maxZoom={2}
              fitView
              fitViewOptions={{ maxZoom: 1, padding: 0.15 }}
              attributionPosition="top-right"
            >
              <Background gap={20} />
              <Controls showInteractive={false} position="bottom-right" className="!m-3 overflow-hidden rounded-md border border-edge [&_button]:!border-edge [&_button]:!bg-surface [&_button]:!text-ink-soft" />
              <Panel position="bottom-left" className="!m-3 flex items-center gap-1 rounded-lg border border-edge bg-surface p-1 shadow-sm">
                <CanvasButton icon={Plus} label="Add" title="Add a node (right-click or Tab)" onClick={() => { const at = middle(); openPalette(at.x, at.y); }} />
                <CanvasButton icon={SquareDashed} label="Frame" title="Put a frame around the selection (C)" onClick={() => frame(selectedIds())} />
                <CanvasButton icon={LayoutGrid} label="Tidy" title="Line nodes up along their wires" onClick={tidy} />
                <CanvasButton icon={Sparkles} label="Ask Aloe" title="Ask Aloe about the selection or the whole graph" onClick={onAskAloe} />
              </Panel>
              {cells.length === 0 ? (
                <Panel position="top-center" className="pointer-events-none mt-16 max-w-xs text-center">
                  <p className="text-sm font-medium text-ink">Empty graph</p>
                  <p className="mt-1 text-xs leading-5 text-ink-soft">Right-click to add a node, or ask Aloe to build it. Drag a wire onto empty space to add what comes next.</p>
                </Panel>
              ) : null}
              {removed ? (
                <Panel position="top-center" className="!mt-3 flex items-center gap-3 rounded-md border border-edge bg-surface-strong px-3 py-1.5 text-xs text-ink shadow-sm">
                  <span role="status">{removed.label}</span>
                  <button type="button" className="font-semibold text-moss hover:underline" onClick={() => { void edit(removed.operations); setRemoved(null); }}>Undo</button>
                  <button type="button" aria-label="Dismiss" className="text-ink-soft hover:text-ink" onClick={() => setRemoved(null)}><X className="h-3.5 w-3.5" /></button>
                </Panel>
              ) : null}
            </ReactFlow>
          ) : null}
          {palette ? (
            <Palette
              at={palette.at}
              room={{ width: canvas.current?.clientWidth ?? 800, height: canvas.current?.clientHeight ?? 600 }}
              onPick={(block) => void pick(block)}
              onAsk={() => {
                if (palette.loose) select(new Set([palette.loose.cell]));
                setPalette(null);
                onAskAloe();
              }}
              onClose={() => {
                setPalette(null);
                focusCanvas();
              }}
            />
          ) : null}
          {menu && menuCell ? (
            <NodeMenu
              at={menu}
              onClose={() => setMenu(null)}
              items={[
                ...(menuCell.language === "note" ? [] : [
                  { label: "Run", onPick: () => void run(menuIds.filter((id) => cells.find((cell) => cell.id === id)?.language !== "note")), disabled: running },
                  { label: "Run from here", onPick: () => runFrom(menuCell.id), disabled: running },
                  { label: menuCell.collapsed ? "Show code" : "Hide code", onPick: () => void edit(menuIds.map((cell) => ({ op: "update", cell, collapsed: !menuCell.collapsed }))) },
                ]),
                { label: "Ask Aloe", onPick: () => { select(new Set(menuIds)); onAskAloe(); } },
                { label: "Duplicate", keys: "Ctrl D", onPick: () => void paste(cellsOf(menuIds), { x: 40, y: 40 }) },
                { label: "Frame", keys: "C", onPick: () => frame(menuIds) },
                { label: "Delete", keys: "Del", onPick: () => removeCells(menuIds) },
              ]}
            />
          ) : null}
        </div>
      ) : graphs ? (
        <PaneMessage title="No graphs yet">Create one above, or ask Aloe for one. Graphs are ordinary .ipynb files in the project, so existing notebooks open here too.</PaneMessage>
      ) : null}
    </CellActionsContext.Provider>
  );
}

function disconnect(edge: Edge): Operation {
  return edge.targetHandle === "exec" ? { op: "remove_then", from: edge.source, to: edge.target } : { op: "disconnect", to: edge.target, as: (edge.targetHandle ?? "").slice(3) };
}

function tidyMoves(cells: Cell[], sizeOf: (id: string) => { width?: number; height?: number }): Operation[] {
  if (cells.length === 0) return [];
  const known = new Set(cells.map((cell) => cell.id));
  const depth = new Map(cells.map((cell) => [cell.id, 0]));
  for (let round = 0; round < cells.length; round++) {
    let changed = false;
    for (const cell of cells) {
      const before = [...Object.values(cell.inputs), ...cell.after.map(({ from }) => from)].filter((id) => known.has(id));
      const next = Math.max(0, ...before.map((id) => (depth.get(id) ?? 0) + 1));
      if (next !== depth.get(cell.id)) {
        depth.set(cell.id, next);
        changed = true;
      }
    }
    if (!changed) break;
  }
  const moves: Operation[] = [];
  const top = Math.min(...cells.map((cell) => cell.y));
  let x = Math.min(...cells.map((cell) => cell.x));
  for (let column = 0; column <= Math.max(...depth.values()); column++) {
    const members = cells.filter((cell) => depth.get(cell.id) === column).sort((a, b) => a.y - b.y);
    let y = top;
    for (const cell of members) {
      moves.push({ op: "move", cell: cell.id, x: Math.round(x), y: Math.round(y) });
      y += (sizeOf(cell.id).height ?? 200) + 40;
    }
    x += Math.max(0, ...members.map((cell) => sizeOf(cell.id).width ?? 400)) + 90;
  }
  return moves;
}

function CanvasButton({ icon: Icon, label, title, onClick }: { icon: typeof Plus; label: string; title: string; onClick: () => void }) {
  return (
    <button type="button" onClick={onClick} title={title} className="inline-flex items-center gap-1 rounded-md px-2 py-1 text-xs text-ink-soft hover:bg-sage-soft hover:text-ink">
      <Icon className="h-3 w-3" />
      {label}
    </button>
  );
}

type MenuItem = { label: string; keys?: string; disabled?: boolean; onPick: () => void };

function NodeMenu({ at, items, onClose }: { at: { x: number; y: number }; items: MenuItem[]; onClose: () => void }) {
  const box = useRef<HTMLDivElement>(null);
  useEffect(() => {
    box.current?.querySelector("button")?.focus();
    const outside = (event: Event) => !box.current?.contains(event.target as globalThis.Node) && onClose();
    window.addEventListener("pointerdown", outside, true);
    return () => window.removeEventListener("pointerdown", outside, true);
  }, [onClose]);
  return (
    <div
      ref={box}
      role="menu"
      style={{ left: at.x, top: at.y }}
      className="absolute z-20 w-44 rounded-lg border border-edge bg-surface-strong py-1 shadow-xl"
      onContextMenu={(event) => event.preventDefault()}
      onKeyDown={(event) => {
        event.stopPropagation();
        if (event.key === "Escape") onClose();
        const step = event.key === "ArrowDown" ? 1 : event.key === "ArrowUp" ? -1 : 0;
        if (!step) return;
        event.preventDefault();
        const all = [...(box.current?.querySelectorAll<HTMLButtonElement>("button:enabled") ?? [])];
        all[(all.indexOf(document.activeElement as HTMLButtonElement) + step + all.length) % all.length]?.focus();
      }}
    >
      {items.map((item) => (
        <button key={item.label} type="button" role="menuitem" disabled={item.disabled} onClick={() => { onClose(); item.onPick(); }} className="flex w-full items-center justify-between px-3 py-1 text-left text-xs text-ink outline-none hover:bg-sage-soft focus:bg-sage-soft disabled:opacity-40">
          {item.label}
          {item.keys ? <span className="text-[10px] text-ink-soft">{item.keys}</span> : null}
        </button>
      ))}
    </div>
  );
}

type ToolbarProps = {
  path: string | null;
  graphs: Array<{ path: string; name: string }> | null;
  running: boolean;
  canRun: boolean;
  hasState: boolean;
  onOpen: (path: string) => void;
  onCreate: (name: string) => Promise<void>;
  onRun: () => void;
  onStop: () => void;
};

function Toolbar({ path, graphs, running, canRun, hasState, onOpen, onCreate, onRun, onStop }: ToolbarProps) {
  const [name, setName] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const button = "press-tap inline-flex h-7 shrink-0 items-center gap-1.5 rounded-md px-2 text-xs font-medium text-ink-soft hover:bg-sage-soft hover:text-ink disabled:pointer-events-none disabled:opacity-40";

  if (name !== null) {
    const cancel = () => {
      setName(null);
      setError(null);
    };
    return (
      <form
        className="border-b border-edge px-3 py-1.5"
        onSubmit={(event) => {
          event.preventDefault();
          onCreate(name).then(cancel, (reason) => setError(String(reason)));
        }}
      >
        <div className="flex items-center gap-2">
          <input autoFocus value={name} onChange={(event) => setName(event.target.value)} onKeyDown={(event) => event.key === "Escape" && cancel()} aria-label="Graph name" placeholder="Graph name" className="h-7 min-w-0 flex-1 rounded-md border border-edge bg-transparent px-2 text-xs text-ink outline-none focus:border-moss" />
          <button type="submit" disabled={!name.trim()} className={cn(button, "text-ink")}>Create</button>
          <button type="button" onClick={cancel} className={button}>Cancel</button>
        </div>
        {error ? <p role="alert" className="pt-1 text-xs text-danger">{error}</p> : null}
      </form>
    );
  }
  return (
    <div className="flex items-center gap-1 border-b border-edge px-3 py-1.5">
      {graphs?.length ? (
        <select value={path ?? ""} aria-label="Graph" onChange={(event) => onOpen(event.target.value)} className="h-7 min-w-0 max-w-72 cursor-pointer truncate rounded-md bg-canvas px-1 font-mono text-xs text-ink outline-none hover:bg-sage-soft">
          {graphs.map((graph) => <option key={graph.path} value={graph.path}>{graph.name}</option>)}
        </select>
      ) : null}
      <button type="button" onClick={() => setName("")} className={button} title="New graph"><FilePlus2 className="h-3.5 w-3.5" />New</button>
      <span className="flex-1" />
      <button type="button" onClick={onStop} disabled={!running && !hasState} className={button} title={running ? "Stop the run and forget all variables" : "Forget all variables and start clean"}>
        <Square className="h-3 w-3" />{running ? "Stop" : "Reset"}
      </button>
      <button type="button" onClick={onRun} disabled={running || !canRun} className={cn(button, "text-ink")}><Play className="h-3.5 w-3.5" />Run all</button>
    </div>
  );
}
