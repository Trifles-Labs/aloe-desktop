// Aloe Code's JavaScript kernel (graph/kernel.rs). One JSON message per line on stdin and stdout.
// Cells run in this process's own global scope, so what one cell defines the next can use.
(() => {
  const fs = require("node:fs"), path = require("node:path"), vm = require("node:vm"), util = require("node:util");
  const { Writable } = require("node:stream");
  const { Console } = require("node:console");
  const { createRequire } = require("node:module");
  const input = process.stdin;

  const TEXT_LIMIT = 100_000, JSON_LIMIT = 200_000, EXPORT_LIMIT = 16_000_000;
  const values = new Map();

  const send = (message) => {
    const bytes = Buffer.from(JSON.stringify(message) + "\n");
    for (let sent = 0; sent < bytes.length; ) {
      try {
        sent += fs.writeSync(1, bytes, sent);
      } catch (error) {
        if (error.code !== "EAGAIN") throw error;
      }
    }
  };
  const stream = (name) => new Writable({ decodeStrings: false, write: (text, _encoding, done) => (send({ type: "stream", name, text: String(text) }), done()) });
  const out = stream("stdout"), err = stream("stderr");
  Object.defineProperty(process, "stdout", { value: out, configurable: true });
  Object.defineProperty(process, "stderr", { value: err, configurable: true });
  Object.defineProperty(process, "stdin", { value: new (require("node:stream").Readable)({ read() { this.push(null); } }), configurable: true });
  globalThis.console = new Console({ stdout: out, stderr: err });
  globalThis.require = createRequire(path.join(process.cwd(), "cell.js"));

  const clip = (text) => (text.length <= TEXT_LIMIT ? text : text.slice(0, TEXT_LIMIT) + "…");
  const bundle = (value) => {
    const data = { "text/plain": clip(typeof value === "string" ? value : util.inspect(value, { depth: 4, maxArrayLength: 200 })) };
    if (value !== null && typeof value === "object") {
      try {
        const json = JSON.stringify(value);
        if (json && json.length <= JSON_LIMIT) data["application/json"] = JSON.parse(json);
      } catch {
        /* circular: the text form is enough */
      }
    }
    return data;
  };
  // The sort of value, for the colour of its pin.
  const kindOf = (value) => {
    if (value === undefined || value === null) return null;
    if (typeof value === "string") return "text";
    if (typeof value === "bigint") return "number";
    if (Array.isArray(value)) return value.length && value[0] !== null && typeof value[0] === "object" && !Array.isArray(value[0]) ? "table" : "list";
    return typeof value;
  };
  globalThis.display = (...shown) => shown.forEach((value) => send({ type: "display", data: bundle(value) }));

  // `const x` at the top of a cell would refuse to run a second time, so top-level declarations
  // become reassignable, as they are in a browser console.
  const redeclarable = (source) => source.replace(/^(const|let)(?=\s|\{|\[)/gm, "var").replace(/^class\s+([A-Za-z_$][\w$]*)/gm, "var $1 = class $1");
  // Node warns once that this loader is experimental, in the middle of whichever cell is running.
  const warn = process.emitWarning;
  process.emitWarning = (warning, ...rest) => (String(warning).includes("USE_MAIN_CONTEXT_DEFAULT_LOADER") ? undefined : warn.call(process, warning, ...rest));
  const importer = vm.constants?.USE_MAIN_CONTEXT_DEFAULT_LOADER;
  const compile = (source, name) => new vm.Script(source, { filename: name, ...(importer ? { importModuleDynamically: importer } : {}) });

  // Top-level await needs a function around the cell. Its declarations are put on the global
  // object, and its last line, when that is an expression, is the cell's value.
  const awaiting = (source) => {
    const body = source.replace(/^var\s+([A-Za-z_$][\w$]*)\s*=/gm, "globalThis.$1 =").replace(/^(async\s+)?function(\*?)\s+([A-Za-z_$][\w$]*)/gm, "globalThis.$3 = $1function$2 $3");
    const lines = body.trimEnd().split("\n");
    const last = lines.pop() ?? "";
    const wrap = (inner) => `(async () => {${inner}\n})()`;
    return [wrap([...lines, `return (${last.replace(/;\s*$/, "")}\n)`].join("\n")), wrap(body)];
  };

  const evaluate = async (source, name) => {
    const code = redeclarable(source);
    let script;
    try {
      script = compile(code, name);
    } catch (error) {
      if (!/\bawait\b/.test(code)) throw error;
      const [returning, plain] = awaiting(code);
      try {
        script = compile(returning, name);
      } catch {
        script = compile(plain, name);
      }
    }
    return await script.runInThisContext();
  };

  const describe = (error) => {
    if (!(error instanceof Error) && typeof error?.message !== "string") return { ename: "Error", evalue: util.inspect(error), traceback: util.inspect(error) };
    const stack = String(error.stack ?? error).split("\n").filter((line) => !/\[eval\]|node:/.test(line)).join("\n");
    return { ename: error.name ?? "Error", evalue: error.message, traceback: stack };
  };

  const handle = async (message) => {
    if (message.op === "run") {
      for (const [param, given] of Object.entries(message.inputs)) globalThis[param] = "ref" in given ? values.get(given.ref) : given.value;
      values.delete(message.cell);
      try {
        const value = await evaluate(message.source, message.name);
        values.set(message.cell, value);
        return { type: "done", data: value === undefined ? {} : bundle(value), kind: kindOf(value), truthy: Boolean(value) };
      } catch (error) {
        return { type: "done", error: describe(error) };
      }
    }
    if (message.op === "export") {
      try {
        const json = JSON.stringify(values.get(message.cell) ?? null);
        if (json === undefined) throw new Error("it has no JSON form");
        if (json.length > EXPORT_LIMIT) throw new Error("it is over 16 MB as JSON");
        return { type: "exported", json };
      } catch (error) {
        return { type: "exported", error: error.message };
      }
    }
    return { type: "done", error: { ename: "KernelError", evalue: "unknown request", traceback: "" } };
  };

  // An error thrown later, from a timer or a forgotten promise, is reported without ending the kernel.
  process.on("uncaughtException", (error) => send({ type: "stream", name: "stderr", text: `${describe(error).traceback}\n` }));
  process.on("unhandledRejection", (error) => send({ type: "stream", name: "stderr", text: `Unhandled rejection: ${describe(error).traceback}\n` }));

  let pending = "", queue = Promise.resolve();
  input.setEncoding("utf8");
  input.on("data", (chunk) => {
    pending += chunk;
    for (let end = pending.indexOf("\n"); end >= 0; end = pending.indexOf("\n")) {
      const line = pending.slice(0, end);
      pending = pending.slice(end + 1);
      queue = queue.then(() => handle(JSON.parse(line))).then(send);
    }
  });
  input.on("end", () => process.exit(0));
})();
