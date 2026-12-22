/* What a cell printed or returned. Notebook files come from anywhere, so nothing in them is
 * treated as markup: HTML outputs show their text form, and SVG only loads as an image. */

import { memo } from "react";

import type { CellOutput } from "./bridge";

const MAX_ROWS = 100;
const MAX_TEXT = 40_000;

// eslint-disable-next-line no-control-regex
const ANSI = /\u001b\[[0-9;?]*[A-Za-z]/g;

const text = (value: unknown): string => (Array.isArray(value) ? value.join("") : typeof value === "string" ? value : "");
const isRecord = (value: unknown): value is Record<string, unknown> => typeof value === "object" && value !== null && !Array.isArray(value);

export type Table = { columns: string[]; rows: Array<Record<string, unknown>>; total: number };

/** A table, if this output is one: pandas' table format, or a list of flat records. */
export function tableOf(data: Record<string, unknown>): Table | null {
  const resource = data["application/vnd.dataresource+json"];
  if (isRecord(resource) && Array.isArray(resource.data)) {
    const rows = resource.data.filter(isRecord);
    const fields = isRecord(resource.schema) && Array.isArray(resource.schema.fields) ? resource.schema.fields.filter(isRecord).map((field) => String(field.name)) : [];
    return { columns: fields.length ? fields : Object.keys(rows[0] ?? {}), rows, total: typeof resource.total === "number" ? resource.total : rows.length };
  }
  const json = data["application/json"];
  if (Array.isArray(json) && json.length > 0 && json.every(isRecord)) {
    const columns = [...new Set(json.slice(0, MAX_ROWS).flatMap((row) => Object.keys(row)))];
    if (columns.length > 0 && columns.length <= 30) return { columns, rows: json, total: json.length };
  }
  return null;
}

/** An image address the page may load, or null. */
export function imageOf(data: Record<string, unknown>): string | null {
  for (const type of ["image/png", "image/jpeg", "image/gif", "image/webp"]) {
    const encoded = text(data[type]).replace(/\s/g, "");
    if (encoded) return `data:${type};base64,${encoded}`;
  }
  const svg = text(data["image/svg+xml"]);
  return svg ? `data:image/svg+xml;charset=utf-8,${encodeURIComponent(svg)}` : null;
}

function show(value: unknown): string {
  if (value === null || value === undefined) return "";
  return typeof value === "object" ? JSON.stringify(value) : String(value);
}

function Lines({ children, className = "text-ink" }: { children: string; className?: string }) {
  const clean = children.replace(ANSI, "").replace(/\n$/, "");
  const shown = clean.length > MAX_TEXT ? `… ${clean.length - MAX_TEXT} earlier characters are in the file\n${clean.slice(-MAX_TEXT)}` : clean;
  return <pre className={`whitespace-pre-wrap break-words font-mono text-[11px] leading-[1.55] ${className}`}>{shown}</pre>;
}

function Output({ output }: { output: CellOutput }) {
  if (output.output_type === "stream") return <Lines className={output.name === "stderr" ? "text-clay" : "text-ink-soft"}>{text(output.text)}</Lines>;
  if (output.output_type === "error") {
    return <Lines className="text-danger">{output.traceback?.length ? output.traceback.join("\n") : `${output.ename}: ${output.evalue}`}</Lines>;
  }
  const data = output.data ?? {};
  const image = imageOf(data);
  if (image) return <img src={image} alt="Cell output" className="max-w-full rounded bg-white" />;
  const table = tableOf(data);
  if (table) return <DataTable table={table} />;
  const plain = text(data["text/plain"]);
  if (plain) return <Lines>{plain}</Lines>;
  const markdown = text(data["text/markdown"]);
  if (markdown) return <Lines>{markdown}</Lines>;
  if (data["application/json"] !== undefined) return <Lines>{JSON.stringify(data["application/json"], null, 2)}</Lines>;
  return <p className="text-[11px] text-ink-soft">{Object.keys(data)[0] ?? "This output"} can't be shown here.</p>;
}

function DataTable({ table }: { table: Table }) {
  const rows = table.rows.slice(0, MAX_ROWS);
  return (
    <div>
      <table className="w-full border-collapse font-mono text-[11px]">
        <thead>
          <tr>
            {table.columns.map((column) => (
              <th key={column} className={`border-b border-edge px-2 py-1 font-medium text-ink-soft ${typeof rows[0]?.[column] === "number" ? "text-right" : "text-left"}`}>{column}</th>
            ))}
          </tr>
        </thead>
        <tbody>
          {rows.map((row, i) => (
            <tr key={i}>
              {table.columns.map((column) => (
                <td key={column} className={`max-w-56 truncate border-b border-edge/50 px-2 py-0.5 text-ink ${typeof row[column] === "number" ? "text-right tabular-nums" : ""}`} title={show(row[column])}>
                  {show(row[column])}
                </td>
              ))}
            </tr>
          ))}
        </tbody>
      </table>
      {table.total > rows.length ? <p className="px-2 pt-1 text-[10px] text-ink-soft">{rows.length} of {table.total} rows</p> : null}
    </div>
  );
}

export default memo(function CellOutputs({ outputs }: { outputs: CellOutput[] }) {
  return (
    <div className="space-y-1.5">
      {outputs.map((output, i) => <Output key={i} output={output} />)}
    </div>
  );
});
