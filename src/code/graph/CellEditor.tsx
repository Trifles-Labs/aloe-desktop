/* A cell's code. A big graph would need dozens of editors, so code is drawn as coloured text and
 * only the cell being edited gets a real Monaco. */

import { useEffect, useRef, useState } from "react";

import type { Language } from "./bridge";
import { modelFor, monaco, MONACO_LANGUAGE, setNames } from "./monaco";

const FONT_SIZE = 12;
const LINE_HEIGHT = 19;
const PADDING = 8;
const MAX_HEIGHT = 380;
const FONT = 'var(--font-mono), "Geist Mono Variable", ui-monospace, monospace';

type Props = {
  cell: string;
  language: Language;
  value: string;
  label: string;
  placeholder: string;
  editing: boolean;
  /** What completions offer besides the language's own. */
  inputs: string[];
  shared: string[];
  onEdit: () => void;
  onChange: (value: string) => void;
  onRun: () => void;
  onSave: () => void;
  onClose: () => void;
};

export default function CellEditor(props: Props) {
  return props.editing ? <LiveEditor key={`${props.cell}:${props.language}`} {...props} /> : <StaticCode {...props} />;
}

function StaticCode({ language, value, label, placeholder, onEdit }: Props) {
  const [html, setHtml] = useState<{ source: string; markup: string } | null>(null);
  useEffect(() => {
    let current = true;
    // Monaco escapes the source; the markup is only its own colour spans.
    void monaco.editor.colorize(value, MONACO_LANGUAGE[language], { tabSize: 4 }).then((markup) => current && setHtml({ source: value, markup }));
    return () => {
      current = false;
    };
  }, [language, value]);

  const style = { fontFamily: FONT, fontSize: FONT_SIZE, lineHeight: `${LINE_HEIGHT}px`, padding: `${PADDING}px 10px`, maxHeight: MAX_HEIGHT, minHeight: LINE_HEIGHT + 2 * PADDING };
  return (
    <div
      role="button"
      tabIndex={0}
      aria-label={`Edit ${label}`}
      onClick={onEdit}
      onKeyDown={(event) => {
        if (event.key !== "Enter") return;
        event.preventDefault();
        onEdit();
      }}
      className="overflow-auto whitespace-pre text-ink outline-none"
      style={style}
    >
      {!value ? <span className="text-ink-soft/60">{placeholder}</span> : html?.source === value ? <div dangerouslySetInnerHTML={{ __html: html.markup }} /> : value}
    </div>
  );
}

function LiveEditor({ cell, language, value, label, placeholder, inputs, shared, onChange, onRun, onSave, onClose }: Props) {
  const host = useRef<HTMLDivElement>(null);
  const editor = useRef<monaco.editor.IStandaloneCodeEditor | null>(null);
  const applying = useRef(false);
  const callbacks = useRef({ onChange, onRun, onSave, onClose });
  callbacks.current = { onChange, onRun, onSave, onClose };

  useEffect(() => {
    if (!host.current) return;
    const model = modelFor(cell, language, value);
    const created = monaco.editor.create(host.current, {
      model,
      ariaLabel: label,
      placeholder,
      fontFamily: getComputedStyle(host.current).fontFamily,
      fontSize: FONT_SIZE,
      lineHeight: LINE_HEIGHT,
      padding: { top: PADDING, bottom: PADDING },
      minimap: { enabled: false },
      lineNumbers: "off",
      glyphMargin: false,
      folding: false,
      lineDecorationsWidth: 10,
      lineNumbersMinChars: 0,
      renderLineHighlight: "none",
      overviewRulerLanes: 0,
      hideCursorInOverviewRuler: true,
      scrollBeyondLastLine: false,
      scrollbar: { alwaysConsumeMouseWheel: false, verticalScrollbarSize: 8, horizontalScrollbarSize: 8 },
      wordWrap: language === "ai" || language === "note" ? "on" : "off",
      wordBasedSuggestions: "currentDocument",
      quickSuggestions: language === "note" ? false : { other: true, comments: false, strings: false },
      tabSize: language === "javascript" ? 2 : 4,
      stickyScroll: { enabled: false },
      contextmenu: false,
      // Popups stay inside the canvas, so they zoom with it and land on the text.
      fixedOverflowWidgets: false,
    });
    editor.current = created;
    const fit = () => {
      if (!host.current) return;
      const height = Math.min(MAX_HEIGHT, Math.max(LINE_HEIGHT + 2 * PADDING, created.getContentHeight()));
      host.current.style.height = `${height}px`;
      created.layout({ width: host.current.offsetWidth, height });
    };
    const listeners = [
      created.onDidContentSizeChange(fit),
      model.onDidChangeContent(() => {
        if (!applying.current) callbacks.current.onChange(model.getValue(monaco.editor.EndOfLinePreference.LF));
      }),
    ];
    const run = () => callbacks.current.onRun();
    created.addAction({ id: "aloe.run", label: "Run cell", keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyCode.Enter, monaco.KeyMod.Shift | monaco.KeyCode.Enter], run });
    created.addAction({ id: "aloe.save", label: "Save", keybindings: [monaco.KeyMod.CtrlCmd | monaco.KeyCode.KeyS], run: () => callbacks.current.onSave() });
    // Escape first closes whatever popup is open, as in any editor.
    created.addAction({ id: "aloe.close", label: "Stop editing", keybindings: [monaco.KeyCode.Escape], precondition: "!suggestWidgetVisible && !findWidgetVisible && !parameterHintsVisible && !renameInputVisible && !inSnippetMode && !editorHasMultipleSelections", run: () => callbacks.current.onClose() });
    fit();
    created.setPosition(model.getFullModelRange().getEndPosition());
    created.focus();
    return () => {
      listeners.forEach((listener) => listener.dispose());
      created.dispose();
      editor.current = null;
    };
    // Later values arrive through the effects below.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Aloe, undo of a delete, or another program changed the code: apply it as an edit, so the
  // cursor holds its place and Ctrl+Z can take it back.
  useEffect(() => {
    const model = editor.current?.getModel();
    if (!model || model.getValue(monaco.editor.EndOfLinePreference.LF) === value) return;
    applying.current = true;
    // Its own undo step, apart from whatever was being typed.
    model.pushStackElement();
    model.pushEditOperations([], [{ range: model.getFullModelRange(), text: value }], () => null);
    model.pushStackElement();
    applying.current = false;
  }, [value]);

  const known = [inputs.join(" "), shared.join(" ")].join("|");
  useEffect(() => {
    const model = editor.current?.getModel();
    if (model) setNames(model.uri, inputs, shared);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [known]);

  return <div ref={host} style={{ fontFamily: FONT, height: LINE_HEIGHT + 2 * PADDING }} />;
}
