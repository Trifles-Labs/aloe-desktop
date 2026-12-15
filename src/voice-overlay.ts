import "@fontsource-variable/geist";
import { invoke } from "@tauri-apps/api/core";
import "./voice-drawing";
import { mountOrb } from "@aloe/ui/components/ui/orb/orb-core";
import { voiceOrb, type OrbSpec } from "./voice-orb";
import { markdownBlocks } from "./voice-writing";
import { disableBrowserContextMenu } from "./lib/context-menu";

disableBrowserContextMenu();

/* The push-to-talk overlay (voice.html). No React, like overlay.ts: voice/overlay.rs owns the
   state and pushes it in whole with window.eval; this renders it, and runs one animation loop
   that springs the island to fit its content, smooths the voice level, and keeps the orb. The
   loop only runs while the overlay shows. */

type Phase = "idle" | "listening" | "transcribing" | "thinking" | "speaking" | "asking" | "done" | "error";
type PromptView = { text: string; options: string[]; hint: string };
type View = {
  phase: Phase;
  transcript: string;
  reply: string;
  status: string | null;
  error: string | null;
  prompt: PromptView | null;
  textSize: string;
  highContrast: boolean;
  control: boolean;
  /* Conversation mode: just the orb, until there is something to read or answer. */
  compact: boolean;
  /* Conversation mode is asleep: the orb dims until someone speaks. */
  asleep: boolean;
  /* Conversation mode: share of this month's conversation allowance used (0 to 1), drawn as a ring
     around the orb. Missing when the backend didn't say. */
  usage?: number | null;
  /* Which limit the ring shows: whichever is closest to running out. */
  usageKind?: "conversation" | "five_hour" | "weekly" | null;
};
type Rect = { x: number; y: number; width: number; height: number };

const LABELS: Record<Phase, string> = {
  idle: "",
  listening: "Listening",
  transcribing: "Listening",
  thinking: "Thinking",
  speaking: "Aloe",
  asking: "Aloe is asking",
  done: "Aloe",
  error: "Aloe",
};
const CONTROL_LABEL = "Using your computer";

const $ = (id: string) => document.getElementById(id)!;
const root = $("root");
const glow = $("glow");
const orb = $("orb");
const island = $("island");
const inner = $("inner");
const body = $("body");
const label = $("label");
const said = $("said");
const reply = $("reply");
const status = $("status");
const error = $("error");
const askText = $("ask-text");
const askOptions = $("ask-options");
const askHint = $("ask-hint");
const live = $("live");
const orbSvg = $("orb-svg") as unknown as SVGSVGElement;

const reducedMotion = window.matchMedia("(prefers-reduced-motion: reduce)");
/* Where the island sits from the top of the screen, as in voice.html. */
const ISLAND_TOP = 12;

/* The reply without its Markdown syntax, for the screen reader and to tell whether there is one.
   The island itself shows it formatted (showReply). */
const plain = (markdown: string) =>
  markdown
    .replace(/```[^\n]*\n[\s\S]*?(```|$)/g, "[code]\n")
    .replace(/^\s{0,3}#{1,6}\s+/gm, "")
    .replace(/^\s{0,3}[-*+]\s+/gm, "• ")
    .replace(/!?\[([^\]]*)\]\([^)]*\)/g, "$1")
    .replace(/(\*\*|__|~~|`|\$\$|\$|\\\(|\\\)|\\\[|\\\])/g, "")
    .replace(/\n{3,}/g, "\n\n")
    .trim();

/* Every word is a span of its own (.wd), so the read-along can light it up. Text that grows (a
   live transcript, a streaming reply) only animates its new words; anything else is a rewrite and
   fades over as a whole. Returns what happened. */
const shown = new WeakMap<HTMLElement, string>();
const words = (text: string, animate: boolean): Node[] => {
  const nodes: Node[] = [];
  let word = 0;
  for (const piece of text.split(/(\s+)/)) {
    if (!piece) continue;
    if (/^\s+$/.test(piece)) {
      nodes.push(document.createTextNode(piece));
      continue;
    }
    const span = document.createElement("span");
    span.className = animate ? "wd w" : "wd";
    span.textContent = piece;
    if (animate) span.style.animationDelay = `${Math.min(word++, 8) * 18}ms`;
    nodes.push(span);
  }
  return nodes;
};
const flow = (element: HTMLElement, next: string): "same" | "grew" | "rewrote" => {
  const before = shown.get(element) ?? "";
  if (next === before) return "same";
  shown.set(element, next);
  if (!before || !next.startsWith(before)) {
    element.replaceChildren(...words(next, false));
    if (before && next) {
      element.classList.remove("rewrite");
      void element.offsetWidth; // Restart the fade.
      element.classList.add("rewrite");
    }
    return "rewrote";
  }
  // A word cut mid-stream ("hel" then "hello") is redrawn whole rather than split in two spans.
  const tail = before.match(/\S+$/)?.[0] ?? "";
  if (tail && element.lastChild instanceof HTMLElement && element.lastChild.textContent === tail) {
    element.lastChild.remove();
    element.append(...words(next.slice(before.length - tail.length), true));
  } else {
    element.append(...words(next.slice(before.length), true));
  }
  return "grew";
};

/* The reply as Markdown with its maths set (voice-writing.ts: DOM nodes and textContent, KaTeX
   with trust off). As it streams in, only the blocks that changed are rebuilt — usually just the
   last line — so words already up keep their place and read-along state, and new ones fade in. */
let replySource = "";
let replySources: string[] = [];
const showReply = (markdown: string): "same" | "grew" | "rewrote" => {
  if (markdown === replySource) return "same";
  const before = replySource;
  replySource = markdown;
  const blocks = markdownBlocks(markdown);
  const sources = blocks.map((block) => block.source);
  if (!before || !markdown.startsWith(before)) {
    reply.replaceChildren(...blocks.map((block) => block.element));
    replySources = sources;
    if (before && markdown) {
      reply.classList.remove("rewrite");
      void reply.offsetWidth; // Restart the fade.
      reply.classList.add("rewrite");
    }
    return "rewrote";
  }
  let keep = 0;
  while (keep < replySources.length && keep < sources.length && replySources[keep] === sources[keep]) keep++;
  const kept = Array.from(reply.children).slice(0, keep);
  const keptWords = kept.reduce((n, block) => n + block.getElementsByClassName("wd").length, 0);
  const shownWords = replyWords.length;
  for (const block of Array.from(reply.children).slice(keep)) block.remove();
  reply.append(...blocks.slice(keep).map((block) => block.element));
  replySources = sources;
  // Rebuilt words that were already on screen stay as they were; only new ones fade in.
  for (let i = Math.max(keptWords, shownWords), fresh = 0; i < replyWords.length; i++, fresh++) {
    replyWords[i]!.classList.add("w");
    replyWords[i]!.style.animationDelay = `${Math.min(fresh, 8) * 18}ms`;
  }
  norms.length = Math.min(norms.length, keptWords);
  for (let i = keptWords; i < replyWords.length; i++) replyWords[i]!.toggleAttribute("data-said", i < saidThrough);
  if (lit >= keptWords) replyWords[lit]?.setAttribute("data-now", "");
  return "grew";
};

/* ---- Read-along ----
   The speaker (voice/speaker.rs) reports the sentence being heard and how far into its audio
   playback is. That sentence is found among the reply's words, and the word at that point —
   by characters, which tracks speech better than by words — is lit, with everything before it
   marked as said. Text the reply doesn't contain (fillers, questions read back) is ignored. */
type Spoken = { text: string; at: number };
const replyWords = reply.getElementsByClassName("wd") as HTMLCollectionOf<HTMLElement>;
const norms: string[] = [];
const norm = (word: string) => word.toLowerCase().replace(/[^\p{L}\p{N}]/gu, "");
/* Where the next sentence is looked for first: just past the last one found. */
let cursor = 0;
let sentence: { text: string; map: number[]; weights: number[] } | null = null;
let lit = -1;
let saidThrough = 0;
let readingTimer = 0;

const syncNorms = () => {
  if (norms.length > replyWords.length) norms.length = 0;
  for (let i = norms.length; i < replyWords.length; i++) norms.push(norm(replyWords[i].textContent ?? ""));
};

/* Each spoken word's place among the reply's words, or null if the sentence isn't in the reply. */
const locate = (spoken: string[]): number[] | null => {
  const LOOK = 6;
  const startsAt = (i: number) => norms[i] === spoken[0] && (spoken.length < 2 || norms.slice(i + 1, i + 1 + LOOK).includes(spoken[1]));
  let anchor = -1;
  for (let i = cursor; i < norms.length && anchor < 0; i++) if (startsAt(i)) anchor = i;
  for (let i = 0; i < Math.min(cursor, norms.length) && anchor < 0; i++) if (startsAt(i)) anchor = i;
  if (anchor < 0) return null;
  const map: number[] = [];
  let next = anchor;
  for (const word of spoken) {
    const found = norms.slice(next, next + LOOK).indexOf(word);
    if (found >= 0) next += found + 1;
    map.push(Math.max(anchor, next - 1));
  }
  return map;
};

const light = (index: number, said: number) => {
  if (lit !== index) {
    replyWords[lit]?.removeAttribute("data-now");
    replyWords[index]?.setAttribute("data-now", "");
    lit = index;
  }
  if (said !== saidThrough) {
    for (let i = Math.min(said, saidThrough); i < Math.max(said, saidThrough); i++) replyWords[i]?.toggleAttribute("data-said", i < said);
    saidThrough = said;
  }
};

const resetReading = () => {
  window.clearTimeout(readingTimer);
  delete root.dataset.reading;
  light(-1, 0);
  sentence = null;
  cursor = 0;
};

const onSpoken = (now: Spoken | null) => {
  window.clearTimeout(readingTimer);
  if (!now) {
    // Between sentences: keep the place for a moment, so the next one carries on from it.
    replyWords[lit]?.removeAttribute("data-now");
    lit = -1;
    readingTimer = window.setTimeout(resetReading, 1600);
    return;
  }
  syncNorms();
  if (sentence?.text !== now.text) {
    const spoken = now.text.split(/\s+/).map(norm).filter(Boolean);
    const map = spoken.length ? locate(spoken) : null;
    if (!map) {
      sentence = { text: now.text, map: [], weights: [] };
      return;
    }
    const weights: number[] = [];
    let total = 0;
    for (const word of spoken) weights.push((total += word.length + 1));
    sentence = { text: now.text, map, weights: weights.map((w) => w / total) };
    cursor = map[map.length - 1] + 1;
  }
  if (!sentence.map.length) return;
  let k = sentence.weights.findIndex((w) => w >= now.at);
  if (k < 0) k = sentence.map.length - 1;
  root.dataset.reading = "";
  light(sentence.map[k], sentence.map[k]);
};

/* ---- The orb ----
   The same orbs as Aloe's chat (voice-orb.ts decides which). The island's own glow ring, driven by
   the voice level in the loop below, is what shows that you are being heard. A new orb is mounted
   only when its look changes, since render() runs on every state push. */
const TEXT_SCALE: Record<string, number> = { s: 0.9, m: 1, l: 1.25, xl: 1.55 };
const ORB_PX = 24;
let orbKey = "";
let orbHandle: ReturnType<typeof mountOrb> | null = null;
const COMPACT_ORB = 1.35;
const setOrb = (next: OrbSpec, textSize: string, held: boolean, compact: boolean) => {
  const size = Math.round(ORB_PX * (TEXT_SCALE[textSize] ?? 1) * (compact ? COMPACT_ORB : 1));
  const key = `${next.state}/${next.variant ?? ""}/${size}`;
  if (key !== orbKey) {
    orbKey = key;
    orbHandle?.destroy();
    orbSvg.setAttribute("width", String(size));
    orbSvg.setAttribute("height", String(size));
    orbSvg.setAttribute("viewBox", `0 0 ${size} ${size}`);
    orbSvg.setAttribute("fill", "currentColor");
    orbHandle = mountOrb(orbSvg, { state: next.state, variant: next.variant, size } as Parameters<typeof mountOrb>[1]);
  }
  // Done and error hold the orb still on its frame.
  if (held) orbHandle?.pause();
  else orbHandle?.play();
};

/* The usage ring around the orb: a circle that fills toward whichever limit is closest to running out
   (this month's conversation time, the 5-hour allowance or the weekly one; Rust picks). Hidden outside
   conversation mode (no value). The ring turns gold near the end and red at the end. */
const USAGE_NAMES: Record<string, string> = {
  conversation: "this month's conversation time",
  five_hour: "the 5-hour limit",
  weekly: "the weekly limit",
};
const usageFill = document.getElementById("usage-fill") as SVGCircleElement | null;
const usageRing = document.getElementById("usage") as SVGSVGElement | null;
const setUsage = (usage: number | null, kind: string) => {
  if (!usageFill || !usageRing) return;
  usageRing.toggleAttribute("data-on", usage !== null);
  if (usage === null) return;
  const used = Math.min(1, Math.max(0, usage));
  // pathLength is 100, so the dash is a percentage. A sliver always shows once anything is used.
  usageFill.style.strokeDasharray = `${used > 0 ? Math.max(used * 100, 1.5) : 0} 100`;
  usageRing.dataset.level = used >= 0.95 ? "out" : used >= 0.8 ? "low" : "ok";
  usageRing.dataset.kind = kind;
  usageRing.setAttribute("aria-label", `${Math.round(used * 100)}% of ${USAGE_NAMES[kind] ?? USAGE_NAMES.conversation} used`);
};

const setLabel = (text: string, control: boolean) => {
  label.toggleAttribute("data-control", control);
  if (label.textContent === text) return;
  label.textContent = text;
  label.classList.remove("swap");
  void label.offsetWidth; // Restart the fade.
  label.classList.add("swap");
};

/* What a screen reader hears, once the words settle, so it reads sentences rather than each word. */
let liveTimer = 0;
const announce = (text: string) => {
  window.clearTimeout(liveTimer);
  liveTimer = window.setTimeout(() => {
    if (live.textContent !== text) live.textContent = text;
  }, 700);
};

let phase: Phase = "idle";
let hideTimer = 0;

/* The orb opens into the slim "what Aloe is doing" island while the backend works. Phases flip
   quickly during a turn (working, a word of speech, working again between tool calls), so the
   island is debounced: it only opens once the work has lasted a moment (a quick answer never opens
   it), and only folds back once the work has really stopped. Without this it kept expanding and
   shrinking. */
const SLIM_IN_MS = 450;
const SLIM_OUT_MS = 1100;
let slimOn = false;
let slimTimer = 0;
let lastHeadStatus: string | null = null;
let lastView: View | null = null;
const settleSlim = (want: boolean) => {
  if (want === slimOn) {
    window.clearTimeout(slimTimer);
    slimTimer = 0;
    return;
  }
  if (slimTimer) return;
  slimTimer = window.setTimeout(() => {
    slimTimer = 0;
    slimOn = want;
    if (lastView) render(lastView);
  }, want ? SLIM_IN_MS : SLIM_OUT_MS);
};

const render = (view: View) => {
  lastView = view;
  // Styling first, so even a fading island keeps the size and contrast the user chose.
  document.documentElement.dataset.size = view.textSize || "m";
  document.documentElement.dataset.contrast = view.highContrast ? "high" : "normal";
  const wasIdle = phase === "idle";
  phase = view.phase;
  root.dataset.phase = view.phase;
  if (view.phase === "listening") resetReading();
  if (view.phase === "idle") {
    // Keep the old text while the island rises away.
    delete root.dataset.open;
    window.clearTimeout(slimTimer);
    slimTimer = 0;
    slimOn = false;
    report(null);
    window.clearTimeout(hideTimer);
    hideTimer = window.setTimeout(stop, 700);
    return;
  }
  window.clearTimeout(hideTimer);
  root.dataset.open = "";
  root.toggleAttribute("data-control", view.control);
  if (wasIdle) {
    // Drop in already at its size, not growing from nothing.
    snap = true;
    start();
  }

  const replyText = plain(view.reply);
  const prompt = view.phase === "asking" ? view.prompt : null;
  // A conversation is only the orb. A question, an approval or an error still needs reading, so it
  // opens the full island for as long as it is there, and the orb goes back when it has been dealt with.
  const quiet = view.compact && !prompt && view.phase !== "error";
  // While Aloe's backend is working (searching, calling tools, using the computer) the orb opens
  // into a slim island that says what it is doing, then folds back down to the orb.
  settleSlim(quiet && (view.phase === "thinking" || view.phase === "transcribing"));
  const slim = quiet && slimOn;
  const compact = quiet && !slim;
  root.toggleAttribute("data-compact", compact);
  root.toggleAttribute("data-slim", slim);
  root.toggleAttribute("data-asleep", compact && view.asleep);
  setUsage(view.usage ?? null, view.usageKind ?? "conversation");
  const working = view.control && (view.phase === "thinking" || view.phase === "transcribing");
  // What Aloe is doing right now ("Searching Gmail...") leads the island, beside the orb that
  // matches it, rather than sitting in a second line below.
  const headStatus = (view.phase === "thinking" || view.phase === "transcribing") && view.status ? view.status : null;
  if (headStatus) lastHeadStatus = headStatus;
  // While the slim island lingers after the work stops, keep saying what it was doing rather than
  // flashing "Listening" for a second before it folds away.
  const lingering = slim && view.phase !== "thinking" && view.phase !== "transcribing" ? lastHeadStatus : null;
  setLabel(headStatus ?? lingering ?? (working ? CONTROL_LABEL : LABELS[view.phase]), working);
  setOrb(voiceOrb(view.phase, view.status, view.control), view.textSize || "m", view.phase === "done" || view.phase === "error" || (compact && view.asleep), compact);
  flow(said, view.transcript);
  if (showReply(replyText ? view.reply.trim() : "") === "rewrote") {
    // A new reply (or none): start reading along from its top.
    norms.length = 0;
    lit = -1;
    saidThrough = 0;
    resetReading();
    stickToEnd = true;
  }
  status.textContent = headStatus ? "" : (view.status ?? "");
  error.textContent = view.error ?? "";
  if (askText.textContent !== (prompt?.text ?? "")) {
    askText.textContent = prompt?.text ?? "";
    askHint.textContent = prompt?.hint ?? "";
    askOptions.replaceChildren(
      ...(prompt?.options ?? []).map((option, index) => {
        const item = document.createElement("li");
        item.textContent = option;
        item.style.animationDelay = `${index * 45}ms`;
        return item;
      }),
    );
  }
  root.toggleAttribute("data-replied", Boolean(replyText) && view.phase !== "listening" && view.phase !== "transcribing");
  root.toggleAttribute("data-content", !quiet && Boolean(view.transcript || replyText || (!headStatus && view.status) || view.error || prompt));
  // A conversation is spoken to the person: reading its transcript out as well would talk over it.
  if (quiet) return;
  announce(
    [working ? CONTROL_LABEL : LABELS[view.phase], prompt ? [prompt.text, ...prompt.options, prompt.hint].join(". ") : replyText || view.transcript, view.error ?? ""]
      .filter(Boolean)
      .join(". "),
  );
};

/* ---- The island's hit area ----
   The window is click-through except where Rust has been told the island is. Its settled size
   is reported, not every frame of the spring. */
let reported = "";
const report = (rect: Rect | null) => {
  const key = rect ? `${Math.round(rect.x)},${Math.round(rect.y)},${Math.round(rect.width)},${Math.round(rect.height)}` : "";
  if (key === reported) return;
  reported = key;
  void invoke("voice_overlay_island", { rect }).catch(() => undefined);
};

/* ---- The animation loop ---- */

const size = { w: 0, h: 0, tw: 0, th: 0 };
let snap = true;
let level = 0;
let levelTarget = 0;
let frame = 0;
let last = 0;

const measure = () => {
  // Layout size, unrounded: the island's drop-in scale must not shrink it, and rounding down
  // would wrap or clip the last word by a pixel.
  const style = getComputedStyle(inner);
  size.tw = Math.ceil(parseFloat(style.width));
  size.th = Math.ceil(parseFloat(style.height));
  edges();
  if (phase !== "idle") report({ x: (window.innerWidth - size.tw) / 2, y: ISLAND_TOP, width: size.tw, height: size.th });
};
new ResizeObserver(measure).observe(inner);

/* ---- Scrolling ----
   The body scrolls under the wheel. On its own it follows the voice — the spoken word sits about
   a third of the way down — or, when Aloe is quiet, the newest text, unless the user scrolled up
   to reread. A scroll by the user holds the follow for a few seconds. */
const HOLD_MS = 3500;
let heldUntil = 0;
let stickToEnd = true;

const edges = () => {
  const max = body.scrollHeight - body.clientHeight;
  body.toggleAttribute("data-clip-top", body.scrollTop > 1);
  body.toggleAttribute("data-clip-bottom", max - body.scrollTop > 1);
};
body.addEventListener("scroll", edges, { passive: true });

const userScrolled = () => {
  heldUntil = performance.now() + HOLD_MS;
  requestAnimationFrame(() => {
    stickToEnd = body.scrollHeight - body.clientHeight - body.scrollTop < 8;
  });
};
body.addEventListener("wheel", userScrolled, { passive: true });
body.addEventListener("pointerdown", userScrolled, { passive: true });
body.addEventListener("touchmove", userScrolled, { passive: true });

const follow = (now: number, dt: number) => {
  const max = body.scrollHeight - body.clientHeight;
  if (max <= 0 || now < heldUntil) return;
  let target: number | null = null;
  const word = replyWords[lit] ?? (saidThrough > 0 ? replyWords[saidThrough - 1] : undefined);
  if ("reading" in root.dataset && word) target = word.offsetTop - body.clientHeight * 0.33;
  else if (stickToEnd) target = max;
  if (target === null) return;
  target = Math.min(max, Math.max(0, target));
  const gap = target - body.scrollTop;
  if (Math.abs(gap) < 1) return;
  if (reducedMotion.matches) {
    body.scrollTop = target;
    return;
  }
  // Eased, but at least a pixel a frame so it never stalls on rounding.
  const step = gap * (1 - Math.exp(-dt / 0.14));
  body.scrollTop += Math.sign(gap) * Math.min(Math.abs(gap), Math.max(1, Math.abs(step)));
};

const bloom = (t: number) => {
  if ("control" in root.dataset && (phase === "thinking" || phase === "transcribing")) {
    // Driving the computer breathes like the desktop-control glow.
    return reducedMotion.matches ? 0.5 : 0.5 + 0.5 * Math.sin(t * 2);
  }
  switch (phase) {
    case "listening":
      return 0.2 + level * 0.75;
    case "thinking":
    case "transcribing":
      return reducedMotion.matches ? 0.45 : 0.3 + 0.3 * (0.5 + 0.5 * Math.sin(t * 2.2));
    case "speaking":
      return 0.4;
    case "asking":
      return 0.6;
    case "error":
      return 0.35;
    default:
      return 0;
  }
};

const tick = (now: number) => {
  frame = requestAnimationFrame(tick);
  const dt = Math.min((now - (last || now)) / 1000, 1 / 30);
  last = now;
  const t = now / 1000;

  level += (levelTarget - level) * (1 - Math.exp(-dt / 0.08));
  glow.style.setProperty("--bloom", bloom(t).toFixed(3));
  orb.style.setProperty("--halo", (phase === "listening" ? level : phase === "speaking" ? 0.35 : 0.15).toFixed(3));

  // The island grows and shrinks to fit, eased so new lines open it smoothly.
  if (snap || reducedMotion.matches) {
    size.w = size.tw;
    size.h = size.th;
    snap = false;
  } else {
    const ease = 1 - Math.exp(-dt / 0.075);
    size.w += (size.tw - size.w) * ease;
    size.h += (size.th - size.h) * ease;
  }
  island.style.width = `${size.w.toFixed(1)}px`;
  island.style.height = `${size.h.toFixed(1)}px`;

  follow(now, dt);
};

const start = () => {
  if (!frame) {
    last = 0;
    measure();
    frame = requestAnimationFrame(tick);
  }
};
const stop = () => {
  cancelAnimationFrame(frame);
  frame = 0;
  levelTarget = level = 0;
  orbHandle?.destroy();
  orbHandle = null;
  orbKey = "";
};

const voiceWindow = window as Window & {
  __aloeVoice?: (view: View) => void;
  __aloeVoiceLevel?: (level: number) => void;
  __aloeVoiceSpoken?: (now: Spoken | null) => void;
};
voiceWindow.__aloeVoice = render;
voiceWindow.__aloeVoiceSpoken = onSpoken;
voiceWindow.__aloeVoiceLevel = (value) => {
  levelTarget = value;
};
// The window is created by the hold that turns it on, so its first state can land before this
// script runs — ask once.
void invoke<View>("voice_overlay_state").then(render, () => undefined);

$("close").addEventListener("click", () => {
  void invoke("voice_stop").catch(() => undefined);
});
$("stop").addEventListener("click", () => {
  void invoke("stop_desktop_control").catch(() => undefined);
});
