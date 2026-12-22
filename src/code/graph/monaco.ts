/* Monaco, with only what cells need: Python, JavaScript, shell, Markdown and prompts. Loaded with
 * the Graph pane, not with the app. */

import * as monaco from "monaco-editor/editor/editor.api";
import "monaco-editor/features/register.all";
import "monaco-editor/languages/definitions/javascript/register";
import "monaco-editor/languages/definitions/markdown/register";
import "monaco-editor/languages/definitions/python/register";
import "monaco-editor/languages/definitions/shell/register";
import { javascriptDefaults, ScriptTarget } from "monaco-editor/languages/features/typescript/register";
import EditorWorker from "monaco-editor/editor/editor.worker?worker";
import TypeScriptWorker from "monaco-editor/language/typescript/ts.worker?worker";

import type { Language } from "./bridge";

export { monaco };

(globalThis as { MonacoEnvironment?: monaco.Environment }).MonacoEnvironment = {
  getWorker: (_id, label) => (label === "javascript" || label === "typescript" ? new TypeScriptWorker() : new EditorWorker()),
};

const PROMPT = "aloe-prompt";
export const MONACO_LANGUAGE: Record<Language, string> = { python: "python", javascript: "javascript", shell: "shell", ai: PROMPT, note: "markdown" };

monaco.languages.register({ id: PROMPT });
monaco.languages.setMonarchTokensProvider(PROMPT, { tokenizer: { root: [[/\{[A-Za-z_]\w*\}/, "variable.input"], [/[^{]+/, ""], [/\{/, ""]] } });

// A cell sees variables from other cells, so "x is not defined" would be wrong more often than right.
javascriptDefaults.setDiagnosticsOptions({ noSemanticValidation: true, noSyntaxValidation: false, noSuggestionDiagnostics: true });
javascriptDefaults.setCompilerOptions({ target: ScriptTarget.ESNext, allowJs: true, allowNonTsExtensions: true });

/** Names each open cell can use: its inputs, and what other cells of its language define. */
const names = new Map<string, { inputs: string[]; shared: string[] }>();
export function setNames(uri: monaco.Uri, inputs: string[], shared: string[]) {
  names.set(uri.toString(), { inputs, shared });
}

for (const language of ["python", "javascript", "shell", PROMPT]) {
  monaco.languages.registerCompletionItemProvider(language, {
    triggerCharacters: language === PROMPT ? ["{"] : language === "shell" ? ["$"] : [],
    provideCompletionItems(model, position) {
      const known = names.get(model.uri.toString());
      if (!known) return { suggestions: [] };
      const word = model.getWordUntilPosition(position);
      const range = new monaco.Range(position.lineNumber, word.startColumn, position.lineNumber, word.endColumn);
      const before = model.getLineContent(position.lineNumber).slice(0, word.startColumn - 1);
      // After a dot it's an attribute, not a variable.
      if (before.endsWith(".")) return { suggestions: [] };
      const open = language === PROMPT && !before.endsWith("{") ? "{" : "";
      const next = model.getLineContent(position.lineNumber)[word.endColumn - 1];
      const close = language === PROMPT && next !== "}" ? "}" : "";
      const item = (name: string, detail: string) => ({ label: name, detail, kind: monaco.languages.CompletionItemKind.Variable, insertText: `${open}${name}${close}`, sortText: `0${name}`, range });
      return { suggestions: [...known.inputs.map((name) => item(name, "input")), ...(language === PROMPT ? [] : known.shared.map((name) => item(name, "from another cell")))] };
    },
  });
}

/** Top-level names a cell's code defines, for completions in the cells that share its kernel. */
export function definedNames(language: Language, source: string): string[] {
  const patterns = language === "python"
    ? [/^([A-Za-z_]\w*)\s*(?::[^=\n]+)?=(?!=)/gm, /^(?:async\s+)?(?:def|class)\s+([A-Za-z_]\w*)/gm, /^import\s+(?:[\w.]+\s+as\s+)?([A-Za-z_]\w*)/gm, /^from\s+\S+\s+import\s+(?:\w+\s+as\s+)?([A-Za-z_]\w*)/gm]
    : language === "javascript" ? [/^(?:const|let|var|class|(?:async\s+)?function\*?)\s+([A-Za-z_$][\w$]*)/gm] : [];
  return [...new Set(patterns.flatMap((pattern) => [...source.matchAll(pattern)].map((match) => match[1])))];
}

const THEME = "aloe";

/** Aloe's colours, read from its CSS variables so every theme works. */
function applyTheme() {
  const style = getComputedStyle(document.documentElement);
  const canvas = document.createElement("canvas");
  canvas.width = canvas.height = 1;
  const pixel = canvas.getContext("2d", { willReadFrequently: true });
  // Monaco takes only hex, so let the browser work out any other notation.
  const color = (name: string) => {
    const value = style.getPropertyValue(name).trim();
    if (!pixel || !CSS.supports("color", value)) return null;
    pixel.clearRect(0, 0, 1, 1);
    pixel.fillStyle = value;
    pixel.fillRect(0, 0, 1, 1);
    return `#${[...pixel.getImageData(0, 0, 1, 1).data].map((part) => part.toString(16).padStart(2, "0")).join("")}`;
  };
  const rule = (token: string, name: string, fontStyle?: string) => {
    const value = color(name);
    return value ? [{ token, foreground: value.slice(1, 7), ...(fontStyle ? { fontStyle } : {}) }] : [];
  };
  const colors = Object.entries({
    "editor.foreground": "--foreground",
    "editorCursor.foreground": "--foreground",
    "editorSuggestWidget.background": "--surface-strong",
    "editorSuggestWidget.border": "--edge",
    "editorSuggestWidget.selectedBackground": "--sage-soft",
    "editorHoverWidget.background": "--surface-strong",
    "editorHoverWidget.border": "--edge",
    "editorWidget.background": "--surface-strong",
    "editorWidget.border": "--edge",
    "input.background": "--surface",
  }).flatMap(([key, name]) => (color(name) ? [[key, color(name) as string]] : []));
  monaco.editor.defineTheme(THEME, {
    base: document.documentElement.classList.contains("dark") ? "vs-dark" : "vs",
    inherit: true,
    rules: [
      ...rule("keyword", "--moss", "bold"),
      ...rule("string", "--clay"),
      ...rule("number", "--gold"),
      ...rule("comment", "--ink-soft", "italic"),
      ...rule("type", "--gold"),
      ...rule("variable", "--sky"),
      ...rule("variable.input", "--moss", "bold"),
      ...rule("identifier", "--foreground"),
      ...rule("delimiter", "--ink-soft"),
    ],
    colors: { ...Object.fromEntries(colors), "editor.background": "#00000000", "editor.lineHighlightBorder": "#00000000", "editorGutter.background": "#00000000", focusBorder: "#00000000" },
  });
  monaco.editor.setTheme(THEME);
}
applyTheme();
new MutationObserver(applyTheme).observe(document.documentElement, { attributes: true, attributeFilter: ["class", "data-theme", "style"] });

/** One text model per cell for as long as its graph is open, so undo survives closing the editor. */
export function modelFor(cell: string, language: Language, value: string): monaco.editor.ITextModel {
  const uri = monaco.Uri.parse(`cell://graph/${encodeURIComponent(cell)}.${language === "javascript" ? "js" : language}`);
  return monaco.editor.getModel(uri) ?? monaco.editor.createModel(value, MONACO_LANGUAGE[language], uri);
}

export function disposeModels() {
  names.clear();
  for (const model of monaco.editor.getModels()) if (model.uri.scheme === "cell") model.dispose();
}
