/* What sort of value a pin carries, as a colour and a word. */

export const KIND_COLORS: Record<string, string> = {
  text: "#d16ba5",
  number: "#7fc56b",
  boolean: "#c4473d",
  table: "#4a9fd8",
  list: "#4fc0b0",
  object: "#5b7fe0",
  image: "#d9a441",
  function: "#9a7be0",
};
export const UNKNOWN_COLOR = "var(--ink-soft)";

export const colorOf = (kind: string | null | undefined) => (kind && KIND_COLORS[kind]) || UNKNOWN_COLOR;

export function kindOf(value: unknown): string | null {
  if (value === null || value === undefined) return null;
  if (typeof value === "string") return "text";
  if (typeof value === "number") return "number";
  if (typeof value === "boolean") return "boolean";
  if (Array.isArray(value)) return typeof value[0] === "object" && value[0] !== null && !Array.isArray(value[0]) ? "table" : "list";
  return "object";
}

/** What typing into a pin means: a pin that holds text keeps text, any other takes JSON and falls
 *  back to text. */
export function parseValue(text: string, before: unknown): unknown {
  if (typeof before === "string") return text;
  const trimmed = text.trim();
  if (trimmed === "") return null;
  if (trimmed === "True") return true;
  if (trimmed === "False") return false;
  if (trimmed === "None") return null;
  try {
    return JSON.parse(trimmed);
  } catch {
    return text;
  }
}

export const showValue = (value: unknown): string => (value === null || value === undefined ? "" : typeof value === "string" ? value : JSON.stringify(value));
