//! The graph file: an ordinary Jupyter notebook (`.ipynb`, nbformat 4) with a little extra cell
//! metadata, so the same file opens in Jupyter and VS Code.
//!
//! `cell.metadata.aloe` holds what a notebook has no place for: the cell's `name`, its `language`
//! when it isn't the notebook's, where it sits (`x`, `y`), and how it is wired:
//! - `inputs`: variable name → id of the cell whose value it receives.
//! - `values`: variable name → a value typed into the pin, used while nothing is wired to it.
//! - `after`: cells it follows, each optionally only when that cell's value was true or false.
//!
//! Everything else in the file is kept as is.
//!
//! Every change, the user's or Aloe's, is an `Op` applied to the file on disk under one lock. That
//! is what lets both edit the same graph at once without overwriting each other.

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::Path,
    sync::Mutex,
};

const MAX_FILE_BYTES: u64 = 50_000_000;
const COLUMN_WIDTH: f64 = 480.0;
const ROW_HEIGHT: f64 = 340.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    Python,
    JavaScript,
    Shell,
    /// A prompt. Its value is the model's answer.
    Ai,
    /// A Markdown cell: shown, never run.
    Note,
}

impl Language {
    pub fn id(self) -> &'static str {
        match self {
            Self::Python => "python",
            Self::JavaScript => "javascript",
            Self::Shell => "shell",
            Self::Ai => "ai",
            Self::Note => "note",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.to_ascii_lowercase().as_str() {
            "python" | "py" | "python3" => Ok(Self::Python),
            "javascript" | "js" | "node" | "nodejs" => Ok(Self::JavaScript),
            "shell" | "bash" | "sh" => Ok(Self::Shell),
            "ai" | "prompt" => Ok(Self::Ai),
            "note" | "markdown" | "md" => Ok(Self::Note),
            _ => Err(format!("\"{raw}\" isn't a cell language. Use python, javascript, shell, ai or note.")),
        }
    }
}

/// "Run after this cell", or only when its value was `when`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
pub struct After {
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct Cell {
    pub id: String,
    pub name: String,
    pub language: Language,
    pub source: String,
    pub outputs: Vec<Value>,
    pub execution_count: Option<u64>,
    /// Variable name → id of the cell whose value it gets.
    pub inputs: BTreeMap<String, String>,
    /// Variable name → what it is while nothing is wired to it.
    pub values: BTreeMap<String, Value>,
    pub after: Vec<After>,
    pub position: Option<(f64, f64)>,
    /// A note with a size is a frame drawn behind other cells.
    pub size: Option<(f64, f64)>,
    /// Shown as its pins only, without the code.
    pub collapsed: bool,
    /// What sort of value it last gave ("table", "number", …), which colours its wires.
    pub kind: Option<String>,
    /// An AI cell's settings: `format` ("text" or "json") and `model` ("fast" or "deep").
    pub options: Map<String, Value>,
}

impl Cell {
    /// The cells it needs placed before it.
    fn follows(&self) -> impl Iterator<Item = &String> {
        self.inputs.values().chain(self.after.iter().map(|after| &after.from))
    }

    fn clear_outputs(&mut self) {
        self.outputs.clear();
        self.execution_count = None;
    }
}

/// A parsed file. `raw` is the source of truth for writing; `cells` is what everything reads.
#[derive(Debug, Clone)]
pub struct Graph {
    raw: Value,
    pub cells: Vec<Cell>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    Add {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        source: String,
        /// Variable name → cell name or id.
        #[serde(default)]
        inputs: BTreeMap<String, String>,
        #[serde(default)]
        values: BTreeMap<String, Value>,
        #[serde(default)]
        x: Option<f64>,
        #[serde(default)]
        y: Option<f64>,
        #[serde(default)]
        width: Option<f64>,
        #[serde(default)]
        height: Option<f64>,
        #[serde(default)]
        collapsed: bool,
        #[serde(default)]
        options: Map<String, Value>,
    },
    Update {
        cell: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        language: Option<String>,
        #[serde(default)]
        source: Option<String>,
        /// Replaces one exact, unique piece of the source.
        #[serde(default)]
        old_string: Option<String>,
        #[serde(default)]
        new_string: Option<String>,
        #[serde(default)]
        collapsed: Option<bool>,
        #[serde(default)]
        options: Option<Map<String, Value>>,
    },
    Remove { cell: String },
    Connect {
        from: String,
        to: String,
        /// The variable it arrives as. Defaults to the source cell's name.
        #[serde(default, rename = "as")]
        variable: Option<String>,
    },
    Disconnect {
        to: String,
        #[serde(rename = "as")]
        variable: String,
    },
    /// Types a value into an input, adding the input if it's new. A wire to it still wins.
    SetValue {
        cell: String,
        #[serde(rename = "as")]
        variable: String,
        #[serde(default)]
        value: Value,
    },
    /// Removes an input altogether: its wire and its typed value.
    RemoveInput {
        cell: String,
        #[serde(rename = "as")]
        variable: String,
    },
    /// Makes `to` run after `from`, or only when `from`'s value was `when`.
    Then {
        from: String,
        to: String,
        #[serde(default)]
        when: Option<bool>,
    },
    RemoveThen { from: String, to: String },
    Move { cell: String, x: f64, y: f64 },
    Resize { cell: String, width: f64, height: f64 },
    ClearOutputs {
        #[serde(default)]
        cell: Option<String>,
    },
}

pub fn is_identifier(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && name.len() <= 64
}

fn check_name(name: &str, what: &str) -> Result<(), String> {
    if is_identifier(name) {
        Ok(())
    } else {
        Err(format!("\"{name}\" can't be a {what}: use letters, digits and _, starting with a letter."))
    }
}

/// nbformat stores text as one string or a list of lines.
fn text_of(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(lines)) => lines.iter().filter_map(Value::as_str).collect(),
        _ => String::new(),
    }
}

fn lines_of(text: &str) -> Value {
    Value::Array(text.split_inclusive('\n').map(|line| Value::String(line.to_string())).collect())
}

fn object(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = json!({});
    }
    value.as_object_mut().expect("made an object above")
}

impl Graph {
    pub fn empty() -> Self {
        Self {
            raw: json!({
                "cells": [],
                "metadata": {
                    "kernelspec": { "display_name": "Python 3", "language": "python", "name": "python3" },
                    "language_info": { "name": "python" },
                },
                "nbformat": 4,
                "nbformat_minor": 5,
            }),
            cells: Vec::new(),
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        if text.trim().is_empty() {
            return Ok(Self::empty());
        }
        let raw: Value = serde_json::from_str(text).map_err(|e| format!("This notebook isn't valid JSON: {e}"))?;
        if raw["nbformat"].as_u64() != Some(4) {
            return Err("Only version 4 notebooks can be opened. Open and save it in Jupyter to upgrade it.".to_string());
        }
        let listed = raw["cells"].as_array().ok_or("This notebook has no cell list.")?;
        let default_language = ["/metadata/kernelspec/language", "/metadata/language_info/name"]
            .iter()
            .find_map(|at| raw.pointer(at).and_then(Value::as_str))
            .map_or(Ok(Language::Python), Language::parse);

        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        let mut cells = Vec::with_capacity(listed.len());
        for (index, cell) in listed.iter().enumerate() {
            let aloe = &cell["metadata"]["aloe"];
            let language = if cell["cell_type"].as_str() != Some("code") {
                Language::Note
            } else if let Some(named) = aloe["language"].as_str() {
                Language::parse(named)?
            } else {
                default_language.clone().map_err(|_| "This notebook's kernel isn't Python or JavaScript, so it can't be opened here.".to_string())?
            };
            // Files from before nbformat 4.5 have no ids. The position is a stable stand-in until
            // the first edit writes real ones.
            let id = cell["id"].as_str().map_or_else(|| format!("cell-{index}"), str::to_string);
            if !ids.insert(id.clone()) {
                return Err(format!("Two cells share the id {id}."));
            }
            let name = aloe["name"].as_str().filter(|name| is_identifier(name) && !names.contains(*name)).map(str::to_string);
            let name = name.unwrap_or_else(|| unused_name(&names, "cell", index + 1));
            names.insert(name.clone());
            let inputs = aloe["inputs"].as_object().into_iter().flatten().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_string()))).collect();
            let position = aloe["x"].as_f64().zip(aloe["y"].as_f64());
            let size = aloe["width"].as_f64().zip(aloe["height"].as_f64()).filter(|_| language == Language::Note);
            let values = aloe["values"].as_object().into_iter().flatten().filter(|(k, _)| is_identifier(k)).map(|(k, v)| (k.clone(), v.clone())).collect();
            let after = serde_json::from_value(aloe["after"].clone()).unwrap_or_default();
            let collapsed = aloe["collapsed"].as_bool().unwrap_or(false);
            let kind = aloe["kind"].as_str().map(str::to_string);
            let options = aloe["options"].as_object().cloned().unwrap_or_default();
            cells.push(Cell { values, after, size, collapsed, kind, options, id, name, language, source: text_of(cell.get("source")), outputs: cell["outputs"].as_array().cloned().unwrap_or_default(), execution_count: cell["execution_count"].as_u64(), inputs, position });
        }
        // An input whose cell was deleted in another editor is dropped rather than refused.
        for cell in &mut cells {
            cell.inputs.retain(|variable, from| is_identifier(variable) && ids.contains(from));
            cell.after.retain(|after| ids.contains(&after.from));
        }
        Ok(Self { raw, cells })
    }

    pub fn find(&self, key: &str) -> Result<usize, String> {
        self.cells
            .iter()
            .position(|cell| cell.id == key)
            .or_else(|| self.cells.iter().position(|cell| cell.name == key))
            .ok_or_else(|| {
                let names: Vec<&str> = self.cells.iter().map(|cell| cell.name.as_str()).collect();
                format!("There is no cell called \"{key}\". Cells: {}.", if names.is_empty() { "none yet".to_string() } else { names.join(", ") })
            })
    }

    pub fn by_id(&self, id: &str) -> Option<&Cell> {
        self.cells.iter().find(|cell| cell.id == id)
    }

    /// Runnable cells in the order they should run: a cell after the ones it takes values from,
    /// and otherwise top to bottom as written, which is what unconnected notebook cells rely on.
    pub fn order(&self) -> Result<Vec<usize>, String> {
        let index: HashMap<&str, usize> = self.cells.iter().enumerate().map(|(i, cell)| (cell.id.as_str(), i)).collect();
        let mut placed = vec![false; self.cells.len()];
        let mut order = Vec::with_capacity(self.cells.len());
        while order.len() < self.cells.len() {
            let next = (0..self.cells.len()).find(|&i| !placed[i] && self.cells[i].follows().all(|from| index.get(from.as_str()).is_none_or(|&f| placed[f])));
            let Some(next) = next else {
                let stuck: Vec<&str> = (0..self.cells.len()).filter(|&i| !placed[i]).map(|i| self.cells[i].name.as_str()).collect();
                return Err(format!("These cells feed each other in a circle: {}.", stuck.join(", ")));
            };
            placed[next] = true;
            order.push(next);
        }
        order.retain(|&i| self.cells[i].language != Language::Note);
        Ok(order)
    }

    pub fn apply(&mut self, op: Op) -> Result<(), String> {
        match op {
            Op::Add { name, language, source, inputs, values, x, y, width, height, collapsed, options } => {
                let language = language.as_deref().map_or(Ok(Language::Python), Language::parse)?;
                let taken: HashSet<String> = self.cells.iter().map(|cell| cell.name.clone()).collect();
                let name = match name {
                    Some(name) => {
                        self.check_free(&name, None)?;
                        name
                    }
                    None => unused_name(&taken, if language == Language::Note { "note" } else { "cell" }, 1),
                };
                let mut wired = BTreeMap::new();
                for (variable, from) in inputs {
                    check_name(&variable, "variable name")?;
                    let from = &self.cells[self.find(&from)?];
                    check_source(from)?;
                    wired.insert(variable, from.id.clone());
                }
                for variable in values.keys() {
                    check_name(variable, "variable name")?;
                }
                if language == Language::Note && !(wired.is_empty() && values.is_empty()) {
                    return Err("A note can't take inputs.".to_string());
                }
                let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                self.cells.push(Cell { id, name, language, source, outputs: Vec::new(), execution_count: None, inputs: wired, values, after: Vec::new(), position: x.zip(y), size: width.zip(height).filter(|_| language == Language::Note), collapsed, kind: None, options });
            }
            Op::Update { cell, name, language, source, old_string, new_string, collapsed, options } => {
                let at = self.find(&cell)?;
                if let Some(name) = name {
                    self.check_free(&name, Some(at))?;
                    self.cells[at].name = name;
                }
                if let Some(language) = language {
                    let language = Language::parse(&language)?;
                    let id = self.cells[at].id.clone();
                    if language == Language::Note && (self.cells[at].follows().next().is_some() || !self.cells[at].values.is_empty() || self.cells.iter().any(|cell| cell.follows().any(|from| *from == id))) {
                        return Err("Disconnect this cell before turning it into a note.".to_string());
                    }
                    if language != self.cells[at].language {
                        self.cells[at].clear_outputs();
                    }
                    self.cells[at].language = language;
                }
                if let Some(collapsed) = collapsed {
                    self.cells[at].collapsed = collapsed;
                }
                if let Some(options) = options {
                    self.cells[at].options.extend(options);
                }
                if let Some(source) = source {
                    self.cells[at].source = source;
                }
                if let Some(old) = old_string {
                    let current = &self.cells[at].source;
                    match current.matches(&old).count() {
                        1 if !old.is_empty() => self.cells[at].source = current.replacen(&old, &new_string.unwrap_or_default(), 1),
                        0 => return Err(format!("old_string isn't in {}.", self.cells[at].name)),
                        _ => return Err(format!("old_string must match exactly one place in {}.", self.cells[at].name)),
                    }
                }
            }
            Op::Remove { cell } => {
                let removed = self.cells.remove(self.find(&cell)?);
                for cell in &mut self.cells {
                    cell.inputs.retain(|_, from| *from != removed.id);
                    cell.after.retain(|after| after.from != removed.id);
                }
            }
            Op::Connect { from, to, variable } => {
                let (from, to) = (self.find(&from)?, self.find(&to)?);
                check_source(&self.cells[from])?;
                if self.cells[to].language == Language::Note {
                    return Err("A note can't take inputs.".to_string());
                }
                let variable = variable.unwrap_or_else(|| self.cells[from].name.clone());
                check_name(&variable, "variable name")?;
                let id = self.cells[from].id.clone();
                let before = self.cells[to].inputs.insert(variable.clone(), id);
                if let Err(circle) = self.order() {
                    match before {
                        Some(before) => self.cells[to].inputs.insert(variable, before),
                        None => self.cells[to].inputs.remove(&variable),
                    };
                    return Err(circle);
                }
            }
            Op::Disconnect { to, variable } => {
                let at = self.find(&to)?;
                if self.cells[at].inputs.remove(&variable).is_none() {
                    return Err(format!("{} has no input called {variable}.", self.cells[at].name));
                }
            }
            Op::SetValue { cell, variable, value } => {
                let at = self.find(&cell)?;
                check_name(&variable, "variable name")?;
                if self.cells[at].language == Language::Note {
                    return Err("A note can't take inputs.".to_string());
                }
                self.cells[at].values.insert(variable, value);
            }
            Op::RemoveInput { cell, variable } => {
                let at = self.find(&cell)?;
                let wire = self.cells[at].inputs.remove(&variable).is_some();
                if self.cells[at].values.remove(&variable).is_none() && !wire {
                    return Err(format!("{} has no input called {variable}.", self.cells[at].name));
                }
            }
            Op::Then { from, to, when } => {
                let (from, to) = (self.find(&from)?, self.find(&to)?);
                check_source(&self.cells[from])?;
                if self.cells[to].language == Language::Note {
                    return Err("A note doesn't run.".to_string());
                }
                let after = After { from: self.cells[from].id.clone(), when };
                let before = self.cells[to].after.clone();
                self.cells[to].after.retain(|old| old.from != after.from);
                self.cells[to].after.push(after);
                if let Err(circle) = self.order() {
                    self.cells[to].after = before;
                    return Err(circle);
                }
            }
            Op::RemoveThen { from, to } => {
                let (from, to) = (self.find(&from)?, self.find(&to)?);
                let from = self.cells[from].id.clone();
                self.cells[to].after.retain(|after| after.from != from);
            }
            Op::Resize { cell, width, height } => {
                let at = self.find(&cell)?;
                if self.cells[at].language != Language::Note {
                    return Err("Only notes have a size.".to_string());
                }
                self.cells[at].size = Some((width.max(80.0), height.max(60.0)));
            }
            Op::Move { cell, x, y } => {
                let at = self.find(&cell)?;
                self.cells[at].position = Some((x, y));
            }
            Op::ClearOutputs { cell } => match cell {
                Some(cell) => {
                    let at = self.find(&cell)?;
                    self.cells[at].clear_outputs();
                }
                None => self.cells.iter_mut().for_each(Cell::clear_outputs),
            },
        }
        Ok(())
    }

    fn check_free(&self, name: &str, own: Option<usize>) -> Result<(), String> {
        check_name(name, "cell name")?;
        if self.cells.iter().enumerate().any(|(i, cell)| cell.name == name && Some(i) != own) {
            return Err(format!("There is already a cell called {name}."));
        }
        Ok(())
    }

    /// Places cells that have no position yet: a column per step along the wires, clear of
    /// anything already placed.
    pub fn layout(&mut self) {
        let mut depth: HashMap<String, usize> = HashMap::new();
        for _ in 0..self.cells.len() {
            let mut changed = false;
            for cell in &self.cells {
                let next = cell.follows().map(|from| depth.get(from).copied().unwrap_or(0) + 1).max().unwrap_or(0);
                if next <= self.cells.len() && depth.get(&cell.id) != Some(&next) {
                    depth.insert(cell.id.clone(), next);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        let mut taken: Vec<(f64, f64)> = self.cells.iter().filter(|cell| cell.size.is_none()).filter_map(|cell| cell.position).collect();
        for cell in &mut self.cells {
            if cell.position.is_some() {
                continue;
            }
            let x = depth.get(&cell.id).copied().unwrap_or(0) as f64 * COLUMN_WIDTH;
            let mut y = 0.0;
            while taken.iter().any(|(tx, ty)| (tx - x).abs() < COLUMN_WIDTH - 40.0 && (ty - y).abs() < ROW_HEIGHT - 20.0) {
                y += ROW_HEIGHT / 2.0;
            }
            cell.position = Some((x, y));
            taken.push((x, y));
        }
    }

    /// The file's text, in the shape Jupyter itself writes (one-space indent, a final newline).
    pub fn to_text(&self) -> Result<String, String> {
        let old: HashMap<String, Value> = self.raw["cells"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
            .map(|(i, cell)| (cell["id"].as_str().map_or_else(|| format!("cell-{i}"), str::to_string), cell.clone()))
            .collect();
        let cells: Vec<Value> = self.cells.iter().map(|cell| write_cell(old.get(&cell.id).cloned().unwrap_or_else(|| json!({})), cell)).collect();
        let mut raw = self.raw.clone();
        raw["cells"] = Value::Array(cells);
        // Cell ids need 4.5.
        if raw["nbformat_minor"].as_u64().unwrap_or(0) < 5 {
            raw["nbformat_minor"] = json!(5);
        }
        let mut bytes = Vec::new();
        let mut writer = serde_json::Serializer::with_formatter(&mut bytes, serde_json::ser::PrettyFormatter::with_indent(b" "));
        serde::Serialize::serialize(&raw, &mut writer).map_err(|e| e.to_string())?;
        bytes.push(b'\n');
        String::from_utf8(bytes).map_err(|e| e.to_string())
    }
}

fn check_source(cell: &Cell) -> Result<(), String> {
    if cell.language == Language::Note {
        return Err(format!("{} is a note, so it has no value to pass on.", cell.name));
    }
    Ok(())
}

fn unused_name(taken: &HashSet<String>, stem: &str, from: usize) -> String {
    (from..).map(|n| format!("{stem}{n}")).find(|name| !taken.contains(name)).expect("an unbounded range")
}

fn write_cell(mut raw: Value, cell: &Cell) -> Value {
    let map = object(&mut raw);
    let note = cell.language == Language::Note;
    // Raw cells stay raw.
    if !note || map.get("cell_type").and_then(Value::as_str).is_none_or(|kind| kind == "code") {
        map.insert("cell_type".into(), json!(if note { "markdown" } else { "code" }));
    }
    map.insert("id".into(), json!(cell.id));
    map.insert("source".into(), lines_of(&cell.source));
    if note {
        map.remove("outputs");
        map.remove("execution_count");
    } else {
        map.insert("outputs".into(), Value::Array(cell.outputs.clone()));
        map.insert("execution_count".into(), json!(cell.execution_count));
    }
    let metadata = object(map.entry("metadata").or_insert_with(|| json!({})));
    if matches!(cell.language, Language::JavaScript | Language::Shell) {
        // How VS Code marks a cell in another language, so it highlights correctly there.
        object(metadata.entry("vscode").or_insert_with(|| json!({}))).insert("languageId".into(), json!(if cell.language == Language::Shell { "shellscript" } else { "javascript" }));
    } else if let Some(vscode) = metadata.get_mut("vscode").and_then(Value::as_object_mut) {
        vscode.remove("languageId");
    }
    let aloe = object(metadata.entry("aloe").or_insert_with(|| json!({})));
    aloe.insert("name".into(), json!(cell.name));
    aloe.insert("language".into(), json!(cell.language.id()));
    if note {
        aloe.remove("language");
    }
    let mut set = |key: &str, value: Option<Value>| match value {
        Some(value) => drop(aloe.insert(key.into(), value)),
        None => drop(aloe.remove(key)),
    };
    set("inputs", (!cell.inputs.is_empty()).then(|| json!(cell.inputs)));
    set("values", (!cell.values.is_empty()).then(|| json!(cell.values)));
    set("after", (!cell.after.is_empty()).then(|| json!(cell.after)));
    set("options", (!cell.options.is_empty()).then(|| json!(cell.options)));
    set("collapsed", cell.collapsed.then(|| json!(true)));
    set("kind", cell.kind.as_ref().map(|kind| json!(kind)));
    set("width", cell.size.map(|size| json!(size.0.round())));
    set("height", cell.size.map(|size| json!(size.1.round())));
    if let Some((x, y)) = cell.position {
        aloe.insert("x".into(), json!(x.round()));
        aloe.insert("y".into(), json!(y.round()));
    }
    raw
}

/// Held across every read-change-write of a graph file.
static WRITING: Mutex<()> = Mutex::new(());

pub fn load(path: &Path) -> Result<Graph, String> {
    if path.extension().and_then(|e| e.to_str()) != Some("ipynb") {
        return Err("A graph is a notebook file: its name must end in .ipynb.".to_string());
    }
    let meta = fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if meta.len() > MAX_FILE_BYTES {
        return Err("This notebook is over 50 MB. Clear its outputs in Jupyter to open it here.".to_string());
    }
    let mut graph = Graph::parse(&fs::read_to_string(path).map_err(|e| e.to_string())?)?;
    graph.layout();
    Ok(graph)
}

/// Changes the file under the lock. Nothing is written when `change` fails, so a list of
/// operations applies completely or not at all.
pub fn change(path: &Path, create: bool, change: impl FnOnce(&mut Graph) -> Result<(), String>) -> Result<Graph, String> {
    let _guard = WRITING.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut graph = if create && !path.exists() {
        if path.extension().and_then(|e| e.to_str()) != Some("ipynb") {
            return Err("A graph is a notebook file: its name must end in .ipynb.".to_string());
        }
        Graph::empty()
    } else {
        load(path)?
    };
    change(&mut graph)?;
    graph.layout();
    crate::workbench::write_atomically(path, &graph.to_text()?)?;
    Ok(graph)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn op(value: Value) -> Op {
        serde_json::from_value(value).unwrap()
    }

    fn graph(ops: &[Value]) -> Graph {
        let mut graph = Graph::empty();
        for value in ops {
            graph.apply(op(value.clone())).unwrap();
        }
        graph
    }

    fn names(graph: &Graph) -> Vec<&str> {
        graph.order().unwrap().into_iter().map(|i| graph.cells[i].name.as_str()).collect()
    }

    #[test]
    fn runs_wired_cells_after_their_sources_and_the_rest_as_written() {
        let graph = graph(&[
            json!({ "op": "add", "name": "report" }),
            json!({ "op": "add", "name": "notes", "language": "note" }),
            json!({ "op": "add", "name": "load" }),
            json!({ "op": "add", "name": "setup" }),
            json!({ "op": "connect", "from": "load", "to": "report", "as": "rows" }),
        ]);
        assert_eq!(names(&graph), ["load", "report", "setup"]);
    }

    #[test]
    fn refuses_circles_and_keeps_the_graph_as_it_was() {
        let mut graph = graph(&[
            json!({ "op": "add", "name": "a" }),
            json!({ "op": "add", "name": "b", "inputs": { "a": "a" } }),
        ]);
        assert!(graph.apply(op(json!({ "op": "connect", "from": "b", "to": "a" }))).unwrap_err().contains("circle"));
        assert!(graph.apply(op(json!({ "op": "connect", "from": "a", "to": "a" }))).is_err());
        assert!(graph.cells[0].inputs.is_empty());
        assert_eq!(names(&graph), ["a", "b"]);
    }

    #[test]
    fn keeps_pins_flow_and_frames_through_the_file() {
        let mut graph = graph(&[
            json!({ "op": "add", "name": "load", "source": "path", "values": { "path": "a.csv" }, "collapsed": true }),
            json!({ "op": "add", "name": "ok", "source": "1" }),
            json!({ "op": "add", "name": "ask", "language": "ai", "source": "Sum up {load}", "options": { "format": "json" } }),
            json!({ "op": "add", "name": "frame", "language": "note", "source": "Step 1", "x": 0, "y": 0, "width": 500, "height": 300 }),
            json!({ "op": "then", "from": "load", "to": "ok", "when": false }),
            json!({ "op": "set_value", "cell": "ok", "as": "n", "value": 3 }),
        ]);
        assert!(graph.apply(op(json!({ "op": "then", "from": "ok", "to": "load" }))).unwrap_err().contains("circle"));
        assert!(graph.cells[0].after.is_empty());
        let again = Graph::parse(&graph.to_text().unwrap()).unwrap();
        assert_eq!(again.cells[0].values["path"], "a.csv");
        assert!(again.cells[0].collapsed);
        assert_eq!(again.cells[1].after, [After { from: graph.cells[0].id.clone(), when: Some(false) }]);
        assert_eq!((again.cells[2].language, &again.cells[2].options["format"]), (Language::Ai, &json!("json")));
        assert_eq!(again.cells[3].size, Some((500.0, 300.0)));
        graph.apply(op(json!({ "op": "remove", "cell": "load" }))).unwrap();
        assert!(graph.cells[0].after.is_empty());
    }

    #[test]
    fn round_trips_through_a_notebook_and_keeps_what_it_does_not_know() {
        let text = r##"{"cells":[
            {"cell_type":"markdown","metadata":{"tags":["keep"]},"source":["# Title\n","text"]},
            {"cell_type":"code","execution_count":3,"metadata":{"collapsed":true},"outputs":[],"source":"x = 1"}
        ],"metadata":{"kernelspec":{"language":"python","name":"python3"},"custom":{"a":1}},"nbformat":4,"nbformat_minor":2}"##;
        let mut graph = Graph::parse(text).unwrap();
        assert_eq!(graph.cells[0].source, "# Title\ntext");
        assert_eq!(graph.cells[1].language, Language::Python);
        graph.apply(op(json!({ "op": "add", "name": "js", "language": "js", "source": "x + 1\n", "inputs": { "x": "cell2" } }))).unwrap();
        graph.layout();

        let saved = graph.to_text().unwrap();
        let raw: Value = serde_json::from_str(&saved).unwrap();
        assert_eq!(raw["metadata"]["custom"]["a"], 1);
        assert_eq!(raw["cells"][0]["metadata"]["tags"][0], "keep");
        assert!(raw["cells"][0].get("outputs").is_none());
        assert_eq!(raw["cells"][1]["metadata"]["collapsed"], true);
        assert_eq!(raw["cells"][1]["execution_count"], 3);
        assert_eq!(raw["cells"][2]["metadata"]["vscode"]["languageId"], "javascript");
        assert_eq!(raw["nbformat_minor"], 5);

        let again = Graph::parse(&saved).unwrap();
        assert_eq!(again.cells[2].inputs["x"], again.cells[1].id);
        assert_eq!(again.cells[2].source, "x + 1\n");
        assert_eq!(again.to_text().unwrap(), saved);
    }

    #[test]
    fn edits_by_name_or_id_and_cleans_up_wires() {
        let mut graph = graph(&[
            json!({ "op": "add", "name": "a", "source": "one two" }),
            json!({ "op": "add", "name": "b", "inputs": { "a": "a" } }),
        ]);
        let id = graph.cells[0].id.clone();
        graph.apply(op(json!({ "op": "update", "cell": id, "old_string": "two", "new_string": "three", "name": "first" }))).unwrap();
        assert_eq!((graph.cells[0].name.as_str(), graph.cells[0].source.as_str()), ("first", "one three"));
        assert!(graph.apply(op(json!({ "op": "update", "cell": "first", "name": "b" }))).is_err());
        assert!(graph.apply(op(json!({ "op": "update", "cell": "first", "name": "not ok\n" }))).is_err());
        assert!(graph.apply(op(json!({ "op": "update", "cell": "first", "old_string": "zzz" }))).is_err());
        graph.apply(op(json!({ "op": "remove", "cell": "first" }))).unwrap();
        assert!(graph.cells[0].inputs.is_empty());
    }

    #[test]
    fn lays_new_cells_out_without_overlap() {
        let mut graph = graph(&[
            json!({ "op": "add", "name": "a", "x": 0.0, "y": 0.0 }),
            json!({ "op": "add", "name": "b" }),
            json!({ "op": "add", "name": "c", "inputs": { "a": "a" } }),
        ]);
        graph.layout();
        let at: Vec<(f64, f64)> = graph.cells.iter().map(|cell| cell.position.unwrap()).collect();
        assert_eq!(at[0], (0.0, 0.0));
        assert!(at[1].0 == 0.0 && at[1].1 >= ROW_HEIGHT - 20.0);
        assert_eq!(at[2].0, COLUMN_WIDTH);
    }

    #[test]
    fn a_failed_change_writes_nothing() {
        let path = std::env::temp_dir().join(format!("aloe_graph_doc_{}.ipynb", std::process::id()));
        let _ = fs::remove_file(&path);
        assert!(change(&path, false, |_| Ok(())).is_err());
        change(&path, true, |graph| graph.apply(op(json!({ "op": "add", "name": "a" })))).unwrap();
        let before = fs::read_to_string(&path).unwrap();
        let failed = change(&path, false, |graph| {
            graph.apply(op(json!({ "op": "add", "name": "b" })))?;
            graph.apply(op(json!({ "op": "remove", "cell": "missing" })))
        });
        assert!(failed.is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        fs::remove_file(&path).unwrap();
    }
}
