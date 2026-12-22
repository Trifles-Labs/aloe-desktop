/* Ready-made nodes for the palette. A block is only a starting point: it adds an ordinary cell
 * whose code the user (or Aloe) can open and change. Python blocks use the standard library, apart
 * from the charts. */

import type { Language, Operation } from "./bridge";

export type Block = {
  id: string;
  group: string;
  title: string;
  hint: string;
  /** What the new cell is called, before a number is added to keep it unique. */
  name: string;
  language: Language;
  source: string;
  /** Its pins, in the order a dropped wire should fill them. */
  values?: Record<string, unknown>;
  options?: Record<string, unknown>;
  /** Extra words the search finds it by. */
  words?: string;
  /** Opens with its code showing. */
  open?: boolean;
};

const lines = (...text: string[]) => text.join("\n");

export const BLOCKS: Block[] = [
  { id: "python", group: "Code", title: "Python", hint: "Write your own", name: "step", language: "python", source: "", open: true, words: "code function script" },
  { id: "javascript", group: "Code", title: "JavaScript", hint: "Write your own, in Node.js", name: "step", language: "javascript", source: "", open: true, words: "code js node" },
  { id: "shell", group: "Code", title: "Shell", hint: "Run a command", name: "command", language: "shell", source: "", open: true, words: "code bash terminal cmd" },
  { id: "note", group: "Code", title: "Note", hint: "Text in Markdown", name: "note", language: "note", source: "", open: true, words: "comment markdown" },

  { id: "ask", group: "AI", title: "Ask AI", hint: "Answer a prompt", name: "answer", language: "ai", source: "Answer in one paragraph.\n\n{input}", values: { input: "" }, open: true, words: "llm prompt gpt claude model chat" },
  { id: "summarize", group: "AI", title: "Summarize", hint: "Shorten a text", name: "summary", language: "ai", source: "Summarize this in at most {sentences} sentences. Give only the summary.\n\n{text}", values: { text: "", sentences: 3 } },
  { id: "extract", group: "AI", title: "Extract data", hint: "Text to JSON fields", name: "fields", language: "ai", source: "From the text below, return a JSON object with these fields: {fields}. Use null for anything the text doesn't say.\n\n{text}", values: { text: "", fields: "name, date, amount" }, options: { format: "json" }, words: "json parse structured" },
  { id: "classify", group: "AI", title: "Classify", hint: "Pick one label", name: "label", language: "ai", source: "Which one of these labels fits the text best: {labels}? Answer with the label only.\n\n{text}", values: { text: "", labels: "positive, negative, neutral" }, words: "sentiment category" },
  { id: "decide", group: "AI", title: "AI branch", hint: "Yes or no, then two ways on", name: "decision", language: "ai", source: "{question}\n\nAnswer only yes or no.\n\n{text}", values: { text: "", question: "Is this urgent?" }, options: { branch: true }, words: "if condition decide" },

  { id: "branch", group: "Flow", title: "Branch", hint: "True or False, then two ways on", name: "branch", language: "python", source: "bool(condition)", values: { condition: true }, options: { branch: true }, words: "if else condition" },
  { id: "compare", group: "Flow", title: "Compare", hint: "a and b with ==, <, >, in", name: "check", language: "python", source: lines("import operator", "tests = {'==': operator.eq, '!=': operator.ne, '<': operator.lt, '<=': operator.le, '>': operator.gt, '>=': operator.ge, 'in': lambda x, y: x in y}", "tests[test](a, b)"), values: { a: 1, test: "==", b: 1 }, options: { branch: true }, words: "equal greater less if" },
  { id: "each", group: "Flow", title: "For each", hint: "Do something to every item", name: "results", language: "python", source: lines("def do(item):", "    return item", "", "[do(item) for item in items]"), values: { items: [] }, open: true, words: "loop map iterate" },
  { id: "wait", group: "Flow", title: "Wait", hint: "Pause for some seconds", name: "wait", language: "python", source: lines("import time", "time.sleep(seconds)"), values: { seconds: 1 }, words: "delay sleep" },

  { id: "read_text", group: "Files", title: "Read text file", hint: "", name: "text", language: "python", source: lines("from pathlib import Path", "Path(path).read_text(encoding='utf-8')"), values: { path: "notes.txt" }, words: "open load" },
  {
    id: "read_csv", group: "Files", title: "Read CSV", hint: "A list of rows", name: "rows", language: "python", values: { path: "data.csv" }, words: "open load table spreadsheet",
    source: lines("import csv", "", "def cell(text):", "    for kind in (int, float):", "        try:", "            return kind(text)", "        except (TypeError, ValueError):", "            pass", "    return text", "", "with open(path, newline='', encoding='utf-8-sig') as file:", "    table = [{key: cell(text) for key, text in row.items()} for row in csv.DictReader(file)]", "table"),
  },
  { id: "read_json", group: "Files", title: "Read JSON", hint: "", name: "data", language: "python", source: lines("import json", "from pathlib import Path", "json.loads(Path(path).read_text(encoding='utf-8'))"), values: { path: "data.json" }, words: "open load" },
  { id: "list_files", group: "Files", title: "List files", hint: "Paths matching a pattern", name: "files", language: "python", source: lines("from pathlib import Path", "sorted(str(found) for found in Path('.').glob(pattern) if found.is_file())"), values: { pattern: "*" }, words: "folder directory glob" },
  { id: "write_text", group: "Files", title: "Write text file", hint: "Replaces the file", name: "saved", language: "python", source: lines("from pathlib import Path", "Path(path).write_text(str(text), encoding='utf-8')", "path"), values: { text: "", path: "output.txt" }, words: "save export" },
  { id: "write_csv", group: "Files", title: "Write CSV", hint: "Replaces the file", name: "saved", language: "python", source: lines("import csv", "with open(path, 'w', newline='', encoding='utf-8') as file:", "    writer = csv.DictWriter(file, fieldnames=list(rows[0]) if rows else [])", "    writer.writeheader()", "    writer.writerows(rows)", "path"), values: { rows: [], path: "output.csv" }, words: "save export table" },

  { id: "http_get", group: "Web", title: "HTTP request", hint: "JSON or text from a URL", name: "response", language: "javascript", source: lines("const reply = await fetch(url);", "if (!reply.ok) throw new Error(`${reply.status} ${reply.statusText}`);", "const body = await reply.text();", "const isJson = (reply.headers.get('content-type') ?? '').includes('json');", "isJson ? JSON.parse(body) : body"), values: { url: "https://api.github.com/zen" }, words: "fetch api download get" },
  { id: "http_post", group: "Web", title: "POST JSON", hint: "Send data to a URL", name: "response", language: "javascript", source: lines("const reply = await fetch(url, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(data) });", "if (!reply.ok) throw new Error(`${reply.status} ${reply.statusText}`);", "await reply.text()"), values: { data: {}, url: "" }, words: "fetch api send webhook" },

  { id: "filter", group: "Data", title: "Filter rows", hint: "Keep rows where a column equals something", name: "filtered", language: "python", source: "[row for row in rows if row[column] == equals]", values: { rows: [], column: "", equals: "" }, words: "where select" },
  { id: "sort", group: "Data", title: "Sort rows", hint: "", name: "ordered", language: "python", source: "sorted(rows, key=lambda row: row[column], reverse=descending)", values: { rows: [], column: "", descending: false }, words: "order" },
  { id: "group", group: "Data", title: "Group and sum", hint: "Totals per group", name: "totals", language: "python", source: lines("from collections import defaultdict", "sums = defaultdict(int)", "for row in rows:", "    sums[row[by]] += row[value]", "[{by: key, value: total} for key, total in sums.items()]"), values: { rows: [], by: "", value: "" }, words: "aggregate total pivot" },
  { id: "pick", group: "Data", title: "Pick columns", hint: "", name: "picked", language: "python", source: lines("wanted = [name.strip() for name in columns.split(',')]", "[{name: row[name] for name in wanted} for row in rows]"), values: { rows: [], columns: "a, b" }, words: "select fields" },
  { id: "count", group: "Data", title: "Count", hint: "How many items", name: "count", language: "python", source: "len(items)", values: { items: [] }, words: "length size" },
  { id: "add", group: "Data", title: "Add", hint: "a + b", name: "sum", language: "python", source: "a + b", values: { a: 0, b: 0 }, words: "plus math join concatenate" },
  { id: "multiply", group: "Data", title: "Multiply", hint: "a × b", name: "product", language: "python", source: "a * b", values: { a: 1, b: 1 }, words: "times math" },
  { id: "template", group: "Data", title: "Fill template", hint: "Put values into text", name: "message", language: "python", source: "template.format(value=value)", values: { value: "", template: "Hello {value}" }, words: "format string text" },

  { id: "bar", group: "Charts", title: "Bar chart", hint: "Needs matplotlib", name: "chart", language: "python", source: lines("import matplotlib.pyplot as plt", "figure, axes = plt.subplots(figsize=(6, 3.5))", "axes.bar([str(row[x]) for row in rows], [row[y] for row in rows])", "axes.set(xlabel=x, ylabel=y)", "None"), values: { rows: [], x: "", y: "" }, words: "plot graph visualize" },
  { id: "line", group: "Charts", title: "Line chart", hint: "Needs matplotlib", name: "chart", language: "python", source: lines("import matplotlib.pyplot as plt", "figure, axes = plt.subplots(figsize=(6, 3.5))", "axes.plot([row[x] for row in rows], [row[y] for row in rows])", "axes.set(xlabel=x, ylabel=y)", "None"), values: { rows: [], x: "", y: "" }, words: "plot graph visualize" },
];

export function findBlocks(query: string): Block[] {
  const words = query.toLowerCase().split(/\s+/).filter(Boolean);
  if (!words.length) return BLOCKS;
  const rank = (block: Block) => (block.title.toLowerCase().startsWith(words[0]) ? 0 : block.title.toLowerCase().includes(words[0]) ? 1 : 2);
  return BLOCKS.filter((block) => {
    const text = `${block.title} ${block.group} ${block.hint} ${block.words ?? ""}`.toLowerCase();
    return words.every((word) => text.includes(word));
  }).sort((a, b) => rank(a) - rank(b));
}

export function freeName(stem: string, taken: Set<string>): string {
  if (!taken.has(stem)) return stem;
  for (let i = 2; ; i++) if (!taken.has(`${stem}_${i}`)) return `${stem}_${i}`;
}

/** The wire the palette was pulled out of, if any. */
export type Loose = { cell: string; handle: string; type: "source" | "target" };

/** The operations that add a block at a spot, joined to the wire it was pulled from. */
export function addBlock(block: Block, at: { x: number; y: number }, taken: Set<string>, loose: Loose | null): { name: string; operations: Operation[] } {
  const name = freeName(block.name, taken);
  const operations: Operation[] = [
    { op: "add", name, language: block.language, source: block.source, values: block.values ?? {}, options: block.options ?? {}, collapsed: !block.open, x: Math.round(at.x), y: Math.round(at.y) },
  ];
  if (loose && block.language !== "note") {
    if (loose.type === "source") {
      if (loose.handle === "out") operations.push({ op: "connect", from: loose.cell, to: name, as: Object.keys(block.values ?? {})[0] });
      else operations.push({ op: "then", from: loose.cell, to: name, when: conditionOf(loose.handle) });
    } else if (loose.handle === "exec") {
      operations.push({ op: "then", from: name, to: loose.cell });
    } else {
      operations.push({ op: "connect", from: name, to: loose.cell, as: loose.handle.startsWith("in:") ? loose.handle.slice(3) : name });
    }
  }
  return { name, operations };
}

export const conditionOf = (handle: string | null | undefined): boolean | undefined => (handle === "true" ? true : handle === "false" ? false : undefined);
