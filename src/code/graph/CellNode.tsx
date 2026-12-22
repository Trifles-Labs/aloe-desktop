/* A cell on the canvas, laid out like a Blueprint node: execution pins in the title bar, inputs
 * down the left with a value to type while nothing is wired, outputs down the right, then the code
 * and what it last gave back. */

import { createContext, memo, useContext, useEffect, useRef, useState, type PointerEvent } from "react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import { Handle, NodeResizer, Position, useUpdateNodeInternals, type Node, type NodeProps } from "@xyflow/react";
import { ChevronDown, ChevronRight, Loader2, Play, Plus, Sparkles, X } from "lucide-react";

import { cn } from "@aloe/ui/lib/utils";
import type { Cell, Language, Operation } from "./bridge";
import CellEditor from "./CellEditor";
import CellOutputs from "./CellOutputs";
import { colorOf, kindOf, parseValue, showValue } from "./kinds";
import type { LiveCell } from "./useGraph";

export type CellNodeData = {
  cell: Cell;
  source: string;
  live: LiveCell | undefined;
  /** Kind of value arriving on each wired input. */
  kinds: Record<string, string | null>;
  /** Some cell runs only when this one is true, or false. */
  branches: boolean;
  /** Names other cells of the same language define. */
  shared: string[];
  editing: boolean;
};
export type CellFlowNode = Node<CellNodeData, "cell" | "frame">;

export type CellActions = {
  /** False when the edit was refused. */
  edit: (operations: Operation[]) => Promise<boolean>;
  type: (cell: string, source: string) => void;
  save: () => void;
  run: (cell: string) => void;
  /** Opens a cell's code for editing, or closes it with null. */
  open: (cell: string | null) => void;
  askAloe: (cell: string) => void;
  busy: boolean;
};
export const CellActionsContext = createContext<CellActions | null>(null);

export const LANGUAGE_LABELS: Record<Language, string> = { python: "Python", javascript: "JavaScript", shell: "Shell", ai: "AI", note: "Note" };
const PLACEHOLDER: Record<Language, string> = {
  python: "Code. The last line is the value.",
  javascript: "Code. The last line is the value.",
  shell: "A command. What it prints is the value.",
  ai: "A prompt. Use {name} for an input.",
  note: "Write in Markdown",
};
const NAME = /^[A-Za-z_][A-Za-z0-9_]*$/;

/** The left handle that takes a new wire. Existing inputs are `in:<variable>`. */
export const NEW_INPUT = "new";
export const inputHandle = (variable: string) => `in:${variable}`;

const DATA_PIN = "!h-2.5 !w-2.5 !rounded-full !border-2 !border-surface";
const EXEC_PIN = "aloe-exec !h-3 !w-3 !rounded-none !border-0 !bg-ink";

/** Scrolling over a long cell scrolls it; over a short one it moves the canvas. */
function keepWheelIfScrollable(event: PointerEvent<HTMLElement>) {
  const box = event.currentTarget.querySelector<HTMLElement>("[data-scrolls]") ?? event.currentTarget;
  event.currentTarget.classList.toggle("nowheel", box.scrollHeight > box.clientHeight + 1 || box.scrollWidth > box.clientWidth + 1 || Boolean(event.currentTarget.querySelector(".monaco-editor")));
}

function statusOf({ cell, live }: CellNodeData): { text: string; className: string } | null {
  if (live) {
    const took = live.ms !== undefined ? (live.ms < 1000 ? ` ${live.ms} ms` : ` ${(live.ms / 1000).toFixed(1)} s`) : "";
    switch (live.status) {
      case "waiting": return { text: "Waiting", className: "text-ink-soft" };
      case "running": return { text: "Running", className: "text-moss" };
      case "error": return { text: "Failed", className: "text-danger" };
      case "blocked": return { text: "An input failed", className: "text-clay" };
      case "skipped": return { text: "Skipped", className: "text-ink-soft" };
      case "stopped": return { text: "Stopped", className: "text-ink-soft" };
      case "ok": if (cell.fresh) return { text: `Done${took}`, className: "text-moss" };
    }
  }
  if (cell.fresh) return { text: "Done", className: "text-moss" };
  return cell.outputs.length ? { text: "Out of date", className: "text-ink-soft" } : null;
}

/** A node's name: a single click selects the node, a double click renames it. */
function Title({ value, onCommit }: { value: string; onCommit: (value: string) => Promise<boolean> }) {
  const [renaming, setRenaming] = useState(false);
  const field = useRef<HTMLSpanElement>(null);
  useEffect(() => {
    const input = renaming ? field.current?.querySelector("input") : null;
    input?.focus();
    input?.select();
  }, [renaming]);
  if (!renaming) {
    return (
      <button
        type="button"
        title="Double-click to rename"
        onDoubleClick={() => setRenaming(true)}
        onKeyDown={(event) => (event.key === "F2" || event.key === "Enter") && setRenaming(true)}
        className="min-w-0 cursor-[inherit] truncate px-0.5 font-mono text-xs font-semibold text-ink outline-none focus-visible:underline"
      >
        {value}
      </button>
    );
  }
  return (
    <span className="contents" onBlur={() => setRenaming(false)} ref={field}>
      <NameField value={value} label="Cell name" className="text-xs font-semibold text-ink" onCommit={onCommit} />
    </span>
  );
}

/** Text that turns into a field when clicked. Escape puts it back. */
function NameField({ value, label, className, onCommit }: { value: string; label: string; className?: string; onCommit: (value: string) => Promise<boolean> }) {
  const [draft, setDraft] = useState(value);
  useEffect(() => setDraft(value), [value]);
  const valid = NAME.test(draft);
  return (
    <input
      value={draft}
      aria-label={label}
      aria-invalid={!valid}
      title={valid ? label : "Letters, digits and _, not starting with a digit"}
      spellCheck={false}
      size={Math.max(2, Math.min(draft.length, 22))}
      onChange={(event) => setDraft(event.target.value)}
      onBlur={() => {
        if (!valid || draft === value) setDraft(value);
        else void onCommit(draft).then((done) => !done && setDraft(value));
      }}
      onKeyDown={(event) => {
        if (event.key === "Enter") event.currentTarget.blur();
        if (event.key === "Escape") setDraft(value);
      }}
      className={cn("nodrag min-w-0 rounded bg-transparent px-0.5 font-mono outline-none hover:bg-sage-soft/60 focus:bg-sage-soft", !valid && "text-danger", className)}
    />
  );
}

function ValueField({ value, label, onCommit }: { value: unknown; label: string; onCommit: (value: unknown) => void }) {
  const shown = showValue(value);
  const [draft, setDraft] = useState(shown);
  useEffect(() => setDraft(shown), [shown]);
  if (typeof value === "boolean") return <input type="checkbox" checked={value} aria-label={label} onChange={(event) => onCommit(event.target.checked)} className="nodrag h-3 w-3 cursor-pointer accent-(--moss)" />;
  return (
    <input
      value={draft}
      aria-label={label}
      title={shown || undefined}
      placeholder={value === null ? "none" : "empty"}
      spellCheck={false}
      size={Math.max(5, Math.min(draft.length, 20))}
      onChange={(event) => setDraft(event.target.value)}
      onBlur={() => draft !== shown && onCommit(parseValue(draft, value))}
      onKeyDown={(event) => {
        if (event.key === "Enter") event.currentTarget.blur();
        if (event.key === "Escape") setDraft(shown);
      }}
      className="nodrag min-w-0 rounded border border-edge bg-canvas px-1 font-mono text-[10px] leading-4 text-ink outline-none placeholder:text-ink-soft/50 focus:border-ink-soft"
    />
  );
}

function OutPin({ id, label, color, exec, title }: { id: string; label: string; color?: string; exec?: boolean; title: string }) {
  return (
    <div className="relative flex h-6 items-center justify-end pl-2 pr-3.5 text-[11px] text-ink-soft">
      {label}
      <Handle type="source" position={Position.Right} id={id} title={title} className={exec ? EXEC_PIN : DATA_PIN} style={exec ? undefined : { background: color }} />
    </div>
  );
}

export default memo(function CellNode({ id, data, selected }: NodeProps<CellFlowNode>) {
  const actions = useContext(CellActionsContext);
  const refreshHandles = useUpdateNodeInternals();
  const { cell, source, live, kinds, editing } = data;
  const variables = [...new Set([...Object.keys(cell.values), ...Object.keys(cell.inputs)])];
  const branches = data.branches || cell.options.branch === true || cell.kind === "boolean";
  const pins = `${variables.join(" ")}|${branches}|${cell.language === "note"}`;
  useEffect(() => refreshHandles(id), [id, pins, refreshHandles]);
  if (!actions) return null;

  const isNote = cell.language === "note";
  const status = isNote ? null : statusOf(data);
  const running = live?.status === "running";
  const failed = live?.status === "error";
  const outputs = live?.outputs ?? cell.outputs;
  const showCode = editing || !cell.collapsed || isNote;

  return (
    <article
      aria-label={`${LANGUAGE_LABELS[cell.language]} cell ${cell.name}`}
      className={cn(
        "rounded-md border bg-surface shadow-md",
        cell.collapsed && !editing ? "w-max min-w-[190px] max-w-[400px]" : "w-[400px]",
        selected ? "border-gold ring-1 ring-gold" : failed ? "border-danger" : running ? "border-moss ring-1 ring-moss" : "border-edge",
        live?.status === "skipped" && "opacity-55",
      )}
    >
      <header className="relative flex h-8 cursor-grab items-center gap-1.5 rounded-t-md border-b border-edge bg-surface-strong pl-4 pr-4 active:cursor-grabbing">
        {isNote ? null : <Handle type="target" position={Position.Left} id="exec" title="Runs after" className={EXEC_PIN} />}
        {isNote ? null : (
          <button type="button" onClick={() => void actions.edit([{ op: "update", cell: id, collapsed: !cell.collapsed }])} aria-expanded={showCode} aria-label={cell.collapsed ? "Show code" : "Hide code"} className="nodrag -ml-1 text-ink-soft hover:text-ink">
            {cell.collapsed ? <ChevronRight className="h-3.5 w-3.5" /> : <ChevronDown className="h-3.5 w-3.5" />}
          </button>
        )}
        {cell.language === "ai" ? <Sparkles className="h-3 w-3 shrink-0 text-moss" /> : null}
        <Title value={cell.name} onCommit={(name) => actions.edit([{ op: "update", cell: id, name }])} />
        {showCode ? (
          <select
            value={cell.language}
            aria-label="Cell language"
            onChange={(event) => void actions.edit([{ op: "update", cell: id, language: event.target.value as Language }])}
            className="nodrag cursor-pointer rounded bg-surface-strong text-[11px] text-ink-soft outline-none hover:text-ink"
          >
            {Object.entries(LANGUAGE_LABELS).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
          </select>
        ) : null}
        <span className="min-w-2 flex-1" />
        {status ? <span role="status" className={cn("shrink-0 text-[10px]", status.className)}>{status.text}</span> : null}
        {isNote ? null : (
          <button
            type="button"
            disabled={actions.busy}
            onClick={() => actions.run(id)}
            aria-label={`Run ${cell.name}`}
            title="Run this cell and anything it needs (Ctrl+Enter)"
            className={cn("nodrag flex h-5 w-5 shrink-0 items-center justify-center rounded text-ink-soft hover:bg-sage-soft hover:text-ink", actions.busy && !running && "opacity-40")}
          >
            {running ? <Loader2 className="h-3 w-3 animate-spin text-moss" /> : <Play className="h-3 w-3" />}
          </button>
        )}
        {isNote ? null : <Handle type="source" position={Position.Right} id="then" title="Then" className={EXEC_PIN} />}
      </header>

      {isNote ? null : (
        <div className="flex justify-between gap-3 py-1">
          <div className="min-w-0">
            {variables.map((variable) => {
              const wired = variable in cell.inputs;
              const color = colorOf(wired ? kinds[variable] : kindOf(cell.values[variable]));
              return (
                <div key={variable} className="group relative flex h-6 items-center gap-1 pl-3 pr-1 text-[11px]">
                  <Handle type="target" position={Position.Left} id={inputHandle(variable)} className={DATA_PIN} style={wired ? { background: color } : { background: "var(--surface)", borderColor: color, boxShadow: "none" }} />
                  <NameField
                    value={variable}
                    label="Input variable name"
                    className="text-ink-soft"
                    onCommit={async (name) => {
                      if (variables.includes(name)) return false;
                      return actions.edit([
                        { op: "remove_input", cell: id, as: variable },
                        ...(variable in cell.values ? [{ op: "set_value" as const, cell: id, as: name, value: cell.values[variable] }] : []),
                        ...(wired ? [{ op: "connect" as const, from: cell.inputs[variable], to: id, as: name }] : []),
                      ]);
                    }}
                  />
                  {wired ? null : <ValueField value={cell.values[variable]} label={`Value of ${variable}`} onCommit={(value) => void actions.edit([{ op: "set_value", cell: id, as: variable, value }])} />}
                  <button type="button" onClick={() => void actions.edit([{ op: "remove_input", cell: id, as: variable }])} aria-label={`Remove input ${variable}`} className="nodrag text-ink-soft opacity-0 hover:text-danger focus:opacity-100 group-hover:opacity-100">
                    <X className="h-3 w-3" />
                  </button>
                </div>
              );
            })}
            <div className="relative flex h-6 items-center pl-3 text-[11px]">
              <Handle type="target" position={Position.Left} id={NEW_INPUT} title="Drop a wire here to add an input" className={cn(DATA_PIN, "!bg-surface opacity-60")} />
              <button
                type="button"
                onClick={() => {
                  let name = "input";
                  for (let i = 2; variables.includes(name); i++) name = `input_${i}`;
                  void actions.edit([{ op: "set_value", cell: id, as: name, value: "" }]);
                }}
                className="nodrag flex items-center gap-0.5 rounded px-0.5 text-ink-soft/70 hover:text-ink"
              >
                <Plus className="h-3 w-3" />
                Input
              </button>
            </div>
          </div>
          <div className="shrink-0">
            <OutPin id="out" label={cell.kind ?? "value"} color={colorOf(cell.kind)} title={`${cell.name}'s value`} />
            {branches ? <OutPin id="true" label="True" exec title="Then, if the value is true" /> : null}
            {branches ? <OutPin id="false" label="False" exec title="Then, if the value is false" /> : null}
          </div>
        </div>
      )}

      {!showCode ? null : isNote && !editing && source.trim() ? (
        <Markdown source={source} onEdit={() => actions.open(id)} />
      ) : (
        <div className={cn("nodrag nopan cursor-text", !isNote && "border-t border-edge")} onPointerEnter={keepWheelIfScrollable} onKeyDown={(event) => event.stopPropagation()} onBlur={actions.save}>
          <CellEditor
            cell={id}
            language={cell.language}
            value={source}
            label={`Code of ${cell.name}`}
            placeholder={PLACEHOLDER[cell.language]}
            editing={editing}
            inputs={variables}
            shared={data.shared}
            onEdit={() => actions.open(id)}
            onChange={(value) => actions.type(id, value)}
            onRun={() => (isNote ? actions.open(null) : !actions.busy && actions.run(id))}
            onSave={actions.save}
            onClose={() => actions.open(null)}
          />
        </div>
      )}

      {cell.language === "ai" && showCode ? (
        <div className="flex items-center gap-3 border-t border-edge px-2.5 py-1 text-[11px] text-ink-soft">
          <label className="nodrag flex items-center gap-1">
            Answer
            <select value={cell.options.format === "json" ? "json" : "text"} onChange={(event) => void actions.edit([{ op: "update", cell: id, options: { format: event.target.value } }])} className="cursor-pointer rounded bg-surface text-ink outline-none">
              <option value="text">Text</option>
              <option value="json">JSON</option>
            </select>
          </label>
          <label className="nodrag flex items-center gap-1">
            Model
            <select value={cell.options.model === "deep" ? "deep" : "fast"} onChange={(event) => void actions.edit([{ op: "update", cell: id, options: { model: event.target.value } }])} className="cursor-pointer rounded bg-surface text-ink outline-none">
              <option value="fast">Fast</option>
              <option value="deep">Deep</option>
            </select>
          </label>
        </div>
      ) : null}

      {!isNote && outputs.length > 0 ? (
        <div data-scrolls className={cn("nodrag nopan max-h-72 cursor-auto select-text overflow-auto border-t border-edge px-2.5 py-2", !live && !cell.fresh && "opacity-60")} onPointerEnter={keepWheelIfScrollable}>
          <CellOutputs outputs={outputs} />
        </div>
      ) : null}
      {failed ? (
        <button type="button" onClick={() => actions.askAloe(id)} className="nodrag flex w-full items-center gap-1.5 border-t border-edge px-2.5 py-1.5 text-[11px] font-medium text-moss hover:bg-sage-soft">
          <Sparkles className="h-3 w-3" />
          Ask Aloe to fix this
        </button>
      ) : null}
    </article>
  );
});

/** A note's links and images are inert: images would be fetched from wherever the file says, just
 *  by opening it. */
function Markdown({ source, onEdit }: { source: string; onEdit: () => void }) {
  return (
    <div className="space-y-2 px-3 py-2 text-[13px] leading-6 text-ink [&_code]:font-mono [&_h1]:text-lg [&_h2]:text-base [&_ol]:list-decimal [&_ol]:pl-5 [&_ul]:list-disc [&_ul]:pl-5" onDoubleClick={onEdit} title="Double-click to edit">
      <ReactMarkdown remarkPlugins={[remarkGfm]} components={{ img: ({ alt }) => <span>{alt}</span>, a: ({ children }) => <span className="underline">{children}</span> }}>{source}</ReactMarkdown>
    </div>
  );
}

/** A comment box: moving it moves what is inside (GraphPane). Only its title takes the pointer. */
export const FrameNode = memo(function FrameNode({ id, data, selected }: NodeProps<CellFlowNode>) {
  const actions = useContext(CellActionsContext);
  const { source } = data;
  const [draft, setDraft] = useState(source);
  useEffect(() => setDraft(source), [source]);
  if (!actions) return null;
  return (
    <>
      <NodeResizer
        isVisible={selected}
        minWidth={160}
        minHeight={100}
        lineClassName="!border-gold"
        handleClassName="!h-2 !w-2 !border-gold !bg-surface"
        onResizeEnd={(_event, box) => void actions.edit([
          { op: "resize", cell: id, width: Math.round(box.width), height: Math.round(box.height) },
          { op: "move", cell: id, x: Math.round(box.x), y: Math.round(box.y) },
        ])}
      />
      <section aria-label={`Frame ${source}`} className={cn("pointer-events-none h-full w-full rounded-md border bg-ink/[0.035]", selected ? "border-gold" : "border-edge")}>
        <header className="pointer-events-auto cursor-grab rounded-t-md bg-ink/[0.07] px-3 py-1.5 active:cursor-grabbing">
          <input
            value={draft}
            aria-label="Frame title"
            placeholder="Comment"
            size={Math.max(8, draft.length)}
            onChange={(event) => setDraft(event.target.value)}
            onBlur={() => draft !== source && void actions.edit([{ op: "update", cell: id, source: draft }])}
            onKeyDown={(event) => (event.key === "Enter" || event.key === "Escape") && event.currentTarget.blur()}
            className="nodrag max-w-full bg-transparent text-base font-semibold text-ink outline-none placeholder:text-ink-soft/60"
          />
        </header>
      </section>
    </>
  );
});
