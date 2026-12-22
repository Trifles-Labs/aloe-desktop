/* The node palette: right-click the canvas, press Tab, or drop a wire on empty space. */

import { useEffect, useMemo, useRef, useState } from "react";
import { Sparkles } from "lucide-react";

import { cn } from "@aloe/ui/lib/utils";
import { findBlocks, type Block } from "./blocks";

type Props = {
  /** Where to open, in pixels inside the canvas. */
  at: { x: number; y: number };
  room: { width: number; height: number };
  onPick: (block: Block) => void;
  /** Hands what was typed to Aloe instead. */
  onAsk: () => void;
  onClose: () => void;
};

const WIDTH = 270;
const HEIGHT = 340;

export default function Palette({ at, room, onPick, onAsk, onClose }: Props) {
  const [query, setQuery] = useState("");
  const [active, setActive] = useState(0);
  const found = useMemo(() => findBlocks(query), [query]);
  const box = useRef<HTMLDivElement>(null);
  const list = useRef<HTMLUListElement>(null);
  const grouped = !query.trim();

  useEffect(() => {
    const outside = (event: Event) => !box.current?.contains(event.target as globalThis.Node) && onClose();
    window.addEventListener("pointerdown", outside, true);
    return () => window.removeEventListener("pointerdown", outside, true);
  }, [onClose]);
  useEffect(() => {
    list.current?.querySelector('[aria-selected="true"]')?.scrollIntoView({ block: "nearest" });
  }, [active, found]);

  const last = found.length; // the "Ask Aloe" row
  return (
    <div
      ref={box}
      role="dialog"
      aria-label="Add a node"
      onKeyDown={(event) => event.stopPropagation()}
      onContextMenu={(event) => event.preventDefault()}
      style={{ left: Math.max(4, Math.min(at.x, room.width - WIDTH - 4)), top: Math.max(4, Math.min(at.y, room.height - HEIGHT - 4)), width: WIDTH, maxHeight: HEIGHT }}
      className="absolute z-20 flex flex-col overflow-hidden rounded-lg border border-edge bg-surface-strong shadow-xl"
    >
      <input
        autoFocus
        value={query}
        role="combobox"
        aria-expanded
        aria-controls="aloe-graph-palette"
        aria-activedescendant={`aloe-graph-palette-${active}`}
        aria-label="Search nodes"
        placeholder="Search nodes"
        onChange={(event) => {
          setQuery(event.target.value);
          setActive(0);
        }}
        onKeyDown={(event) => {
          if (event.key === "Escape") onClose();
          else if (event.key === "ArrowDown") setActive((at) => (at >= last ? 0 : at + 1));
          else if (event.key === "ArrowUp") setActive((at) => (at <= 0 ? last : at - 1));
          else if (event.key === "Enter") {
            if (active < found.length) onPick(found[active]);
            else onAsk();
          } else return;
          event.preventDefault();
        }}
        className="border-b border-edge bg-transparent px-3 py-2 text-xs text-ink outline-none placeholder:text-ink-soft/70"
      />
      <ul ref={list} id="aloe-graph-palette" role="listbox" aria-label="Nodes" className="min-h-0 flex-1 overflow-auto py-1">
        {found.map((block, i) => (
          <li key={block.id} role="presentation">
            {grouped && block.group !== found[i - 1]?.group ? <p className="px-3 pb-0.5 pt-2 text-[10px] font-medium text-ink-soft">{block.group}</p> : null}
            <Row index={i} active={active === i} onHover={setActive} onPick={() => onPick(block)} label={block.title} hint={block.hint} />
          </li>
        ))}
        <li role="presentation" className="mt-1 border-t border-edge pt-1">
          <Row index={last} active={active === last} onHover={setActive} onPick={onAsk} label="Ask Aloe to build it" hint="" ai />
        </li>
      </ul>
    </div>
  );
}

function Row({ index, active, label, hint, ai, onHover, onPick }: { index: number; active: boolean; label: string; hint: string; ai?: boolean; onHover: (index: number) => void; onPick: () => void }) {
  return (
    <div
      id={`aloe-graph-palette-${index}`}
      role="option"
      aria-selected={active}
      onPointerMove={() => onHover(index)}
      onClick={onPick}
      className={cn("mx-1 flex cursor-pointer items-baseline gap-2 rounded px-2 py-1 text-xs text-ink", active && "bg-sage-soft")}
    >
      {ai ? <Sparkles className="h-3 w-3 shrink-0 self-center text-moss" /> : null}
      <span className="shrink-0">{label}</span>
      <span className="truncate text-[11px] text-ink-soft">{hint}</span>
    </div>
  );
}
