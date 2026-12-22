//! Running a graph's cells: what has to run, in which order, and what each one gives back.

use serde_json::{json, Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, LazyLock, Mutex, MutexGuard,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, watch};

use super::doc::{self, Cell, Graph, Language};
use super::kernel::{kill_tree, own_group, read_text, Kernel};
use crate::shell::{build_shell_command, hide_command_window, shell_cwd};

/// Told about everything that happens in a run, for the window. Payloads are described in
/// src/code/graph/bridge.ts.
pub type Sink = Arc<dyn Fn(Value) + Send + Sync>;

/// Answers an AI cell's prompt. The flag asks for the stronger model.
pub type Ask = Arc<dyn Fn(String, bool) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send>> + Send + Sync>;

/// What a run needs from the app around it.
#[derive(Clone)]
pub struct Host {
    /// The graph's folder and the granted ones above it.
    pub folders: Vec<PathBuf>,
    pub sink: Sink,
    pub ask: Ask,
}

/// Printed text kept per cell. More than this is a runaway loop, not something to read.
const MAX_STREAM_BYTES: usize = 500_000;
/// Everything one cell may write into the file.
const MAX_OUTPUT_BYTES: usize = 10_000_000;
const FLUSH_EVERY: Duration = Duration::from_millis(60);
/// A value passed to a shell cell goes in an environment variable, which systems limit.
const MAX_ENV_BYTES: usize = 100_000;
const MAX_PROMPT_CHARS: usize = 200_000;
const MAX_REMEMBERED_RUNS: usize = 50;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What a cell was when it last ran, to tell whether its value still stands for it.
#[derive(Clone)]
struct Ran {
    language: Language,
    source: String,
    inputs: BTreeMap<String, String>,
    values: BTreeMap<String, Value>,
    options: Map<String, Value>,
    count: u64,
    /// What a condition on this cell sees.
    truthy: bool,
}

#[derive(Default)]
struct Kernels {
    running: HashMap<Language, Kernel>,
    /// Values that live here rather than in a kernel: what shell cells printed and AI cells answered.
    held: HashMap<String, Value>,
}

/// One graph's live state. Exists from its first run until its kernels are stopped.
#[derive(Default)]
struct Session {
    kernels: tokio::sync::Mutex<Kernels>,
    ran: Mutex<HashMap<String, Ran>>,
    count: AtomicU64,
    /// Processes to end on stop. Kept apart from `kernels`, which the running cell holds.
    pids: Mutex<HashSet<u32>>,
    active: Mutex<Option<Arc<Run>>>,
}

#[derive(Clone)]
struct CellResult {
    name: String,
    status: &'static str,
    ms: u128,
    outputs: Vec<Value>,
}

pub struct Run {
    pub id: String,
    pub path: PathBuf,
    stopping: AtomicBool,
    results: Mutex<Vec<CellResult>>,
    finished: watch::Sender<bool>,
}

static SESSIONS: LazyLock<Mutex<HashMap<PathBuf, Arc<Session>>>> = LazyLock::new(Default::default);
static RUNS: LazyLock<Mutex<Vec<Arc<Run>>>> = LazyLock::new(Default::default);

fn session(path: &Path) -> Arc<Session> {
    lock(&SESSIONS).entry(path.to_path_buf()).or_default().clone()
}

impl Session {
    /// Whether the kernel still holds this cell's value, computed from its code as it is now.
    fn is_fresh(&self, graph: &Graph, id: &str) -> bool {
        fn check(graph: &Graph, ran: &HashMap<String, Ran>, id: &str) -> Option<u64> {
            let (cell, last) = (graph.by_id(id)?, ran.get(id)?);
            let same = last.language == cell.language && last.source == cell.source && last.inputs == cell.inputs && last.values == cell.values && last.options == cell.options;
            let inputs_older = cell.inputs.values().all(|from| check(graph, ran, from).is_some_and(|count| count < last.count));
            (same && inputs_older).then_some(last.count)
        }
        check(graph, &lock(&self.ran), id).is_some()
    }

    fn forget_language(&self, language: Language) {
        lock(&self.ran).retain(|_, ran| ran.language != language);
    }
}

/// Ids of the cells whose last output still matches their code.
pub fn fresh_cells(path: &Path, graph: &Graph) -> Vec<String> {
    let Some(session) = lock(&SESSIONS).get(path).cloned() else { return Vec::new() };
    // A file edited by hand can hold a circle, which nothing below is prepared to walk.
    if graph.order().is_err() {
        return Vec::new();
    }
    graph.cells.iter().filter(|cell| session.is_fresh(graph, &cell.id)).map(|cell| cell.id.clone()).collect()
}

pub fn active_run(path: &Path) -> Option<Arc<Run>> {
    let session = lock(&SESSIONS).get(path).cloned()?;
    let active = lock(&session.active).clone();
    active
}

/// The cells to run, in order: all of them, or the ones asked for plus whatever they take values
/// from that hasn't run yet or has changed since.
pub fn plan(path: &Path, graph: &Graph, wanted: Option<&[String]>) -> Result<Vec<String>, String> {
    let order = graph.order()?;
    let Some(wanted) = wanted else {
        return Ok(order.into_iter().map(|i| graph.cells[i].id.clone()).collect());
    };
    let session = session(path);
    let mut needed = HashSet::new();
    let mut pending = Vec::new();
    for key in wanted {
        let cell = &graph.cells[graph.find(key)?];
        if cell.language == Language::Note {
            return Err(format!("{} is a note, so there is nothing to run.", cell.name));
        }
        needed.insert(cell.id.clone());
        pending.push(cell.id.clone());
    }
    while let Some(id) = pending.pop() {
        for from in graph.by_id(&id).into_iter().flat_map(|cell| cell.inputs.values()) {
            if !needed.contains(from) && !session.is_fresh(graph, from) {
                needed.insert(from.clone());
                pending.push(from.clone());
            }
        }
    }
    Ok(order.into_iter().map(|i| graph.cells[i].id.clone()).filter(|id| needed.contains(id)).collect())
}

/// The code a run would execute, as one text. This is what the approval card shows and what the
/// safety check judges, so it has to be all of it: see `graph_run` in mod.rs.
pub fn code_of(path: &Path, graph: &Graph, ids: &[String]) -> String {
    let file = path.file_name().map(|name| name.to_string_lossy().to_string()).unwrap_or_default();
    let cells: Vec<String> = ids
        .iter()
        .filter_map(|id| graph.by_id(id))
        .map(|cell| {
            let name = |id: &str| graph.by_id(id).map_or("a missing cell", |cell| cell.name.as_str()).to_string();
            let mut lines = vec![format!("# cell {} ({})", cell.name, cell.language.id())];
            for after in &cell.after {
                lines.push(format!("# runs after {}{}", name(&after.from), after.when.map_or(String::new(), |when| format!(" when it is {when}"))));
            }
            lines.extend(cell.inputs.iter().map(|(variable, from)| format!("# {variable} = value of {}", name(from))));
            // JSON, so a value can't break out of its line.
            lines.extend(cell.values.iter().filter(|(variable, _)| !cell.inputs.contains_key(*variable)).map(|(variable, value)| format!("# {variable} = {value}")));
            lines.push(cell.source.trim_end().to_string());
            lines.join("\n")
        })
        .collect();
    format!("# Run {} cell{} of {file}\n\n{}", cells.len(), if cells.len() == 1 { "" } else { "s" }, cells.join("\n\n"))
}

/// Starts running `ids` of this exact graph and returns at once.
pub fn start(path: &Path, graph: Graph, ids: Vec<String>, host: Host) -> Result<Arc<Run>, String> {
    if ids.is_empty() {
        return Err("There are no cells to run.".to_string());
    }
    let session = session(path);
    let run = Arc::new(Run {
        id: uuid::Uuid::new_v4().to_string(),
        path: path.to_path_buf(),
        stopping: AtomicBool::new(false),
        results: Mutex::new(Vec::new()),
        finished: watch::channel(false).0,
    });
    {
        let mut active = lock(&session.active);
        if active.is_some() {
            return Err("This graph is already running. Wait for it or stop it first.".to_string());
        }
        *active = Some(run.clone());
    }
    {
        let mut runs = lock(&RUNS);
        runs.push(run.clone());
        let extra = runs.len().saturating_sub(MAX_REMEMBERED_RUNS);
        runs.drain(..extra);
    }
    tokio::spawn(execute(session, run.clone(), graph, ids, host));
    Ok(run)
}

async fn execute(session: Arc<Session>, run: Arc<Run>, graph: Graph, ids: Vec<String>, host: Host) {
    let path = run.path.to_string_lossy().to_string();
    let emit = |mut event: Value| {
        event["path"] = json!(path);
        event["runId"] = json!(run.id);
        (host.sink)(event);
    };
    emit(json!({ "type": "run-started", "cells": ids }));
    let mut kernels = session.kernels.lock().await;
    let mut failed: HashSet<&str> = HashSet::new();
    let mut skipped: HashSet<&str> = HashSet::new();
    for id in &ids {
        let Some(cell) = graph.by_id(id) else { continue };
        let started = Instant::now();
        let mut outputs = Vec::new();
        let mut count = None;
        let mut kind = None;
        let status = if run.stopping.load(Ordering::SeqCst) {
            "stopped"
        } else if cell.inputs.values().any(|from| failed.contains(from.as_str())) {
            "blocked"
        } else if cell.inputs.values().any(|from| skipped.contains(from.as_str())) {
            "skipped"
        } else if let Some(held_back) = gate(&session, &ids, cell, &failed, &skipped) {
            held_back
        } else {
            emit(json!({ "type": "cell", "cell": id, "status": "running" }));
            lock(&session.ran).remove(id);
            let number = session.count.fetch_add(1, Ordering::SeqCst) + 1;
            count = Some(number);
            let mut writer = Outputs { cell: id, emit: &emit, list: Vec::new(), pending: None, printed: 0, bytes: 0 };
            let result = run_cell(&session, &run, &mut kernels, &graph, cell, &host, number, &mut writer).await;
            outputs = writer.finish();
            match result {
                Ok(value) => {
                    kind = value.kind;
                    let ran = Ran {
                        language: cell.language,
                        source: cell.source.clone(),
                        inputs: cell.inputs.clone(),
                        values: cell.values.clone(),
                        options: cell.options.clone(),
                        count: number,
                        truthy: value.truthy,
                    };
                    lock(&session.ran).insert(id.clone(), ran);
                    "ok"
                }
                Err(_) if run.stopping.load(Ordering::SeqCst) => "stopped",
                Err(error) => {
                    let output = json!({ "output_type": "error", "ename": error.name, "evalue": error.message, "traceback": error.trace.split('\n').collect::<Vec<_>>() });
                    emit(json!({ "type": "output", "cell": id, "output": output }));
                    outputs.push(output);
                    "error"
                }
            }
        };
        match status {
            "ok" => {}
            "skipped" => drop(skipped.insert(id)),
            _ => drop(failed.insert(id)),
        }
        if count.is_some() {
            // Only onto the code that produced it: the cell may have been edited while it ran.
            let saved = doc::change(&run.path, false, |now| {
                if let Some(at) = now.cells.iter().position(|other| other.id == *id && other.source == cell.source) {
                    now.cells[at].outputs = outputs.clone();
                    now.cells[at].execution_count = count;
                    if status == "ok" {
                        now.cells[at].kind = kind.clone();
                    }
                }
                Ok(())
            });
            if let Err(error) = saved {
                crate::config::debug_log("graph", "outputs_not_saved", error);
            }
        }
        let ms = started.elapsed().as_millis();
        lock(&run.results).push(CellResult { name: cell.name.clone(), status, ms, outputs });
        emit(json!({ "type": "cell", "cell": id, "status": status, "ms": ms as u64 }));
    }
    if run.stopping.load(Ordering::SeqCst) {
        *kernels = Kernels::default();
        lock(&session.ran).clear();
        lock(&session.pids).clear();
    }
    drop(kernels);
    *lock(&session.active) = None;
    emit(json!({ "type": "run-finished", "stopped": run.stopping.load(Ordering::SeqCst) }));
    let _ = run.finished.send_replace(true);
}

/// Whether the cells this one follows let it run: `None` to go ahead, or the status it ends with.
/// Any one of them is enough, so branches can meet again. Cells outside this run don't count, so
/// running a cell on its own just runs it.
fn gate(session: &Session, ids: &[String], cell: &Cell, failed: &HashSet<&str>, skipped: &HashSet<&str>) -> Option<&'static str> {
    let mut held_back = None;
    for after in cell.after.iter().filter(|after| ids.contains(&after.from)) {
        let from = after.from.as_str();
        if failed.contains(from) {
            held_back = Some("blocked");
            continue;
        }
        let truthy = lock(&session.ran).get(from).is_some_and(|ran| ran.truthy);
        if !skipped.contains(from) && after.when.is_none_or(|when| when == truthy) {
            return None;
        }
        held_back = held_back.or(Some("skipped"));
    }
    held_back
}

/// What is known about a value once its cell has run.
struct Made {
    kind: Option<String>,
    truthy: bool,
}

impl Made {
    fn from(value: &Value) -> Self {
        let kind = match value {
            Value::Null => None,
            Value::Bool(_) => Some("boolean"),
            Value::Number(_) => Some("number"),
            Value::String(_) => Some("text"),
            Value::Array(items) if items.first().is_some_and(Value::is_object) => Some("table"),
            Value::Array(_) => Some("list"),
            Value::Object(_) => Some("object"),
        };
        let truthy = match value {
            Value::Null => false,
            Value::Bool(yes) => *yes,
            Value::Number(number) => number.as_f64() != Some(0.0),
            // Text from a command or a model says no in words.
            Value::String(text) => !matches!(text.trim().trim_end_matches('.').to_ascii_lowercase().as_str(), "" | "0" | "false" | "no"),
            Value::Array(items) => !items.is_empty(),
            Value::Object(map) => !map.is_empty(),
        };
        Self { kind: kind.map(str::to_string), truthy }
    }
}

struct CellError {
    name: String,
    message: String,
    trace: String,
}

impl From<String> for CellError {
    fn from(message: String) -> Self {
        Self { name: "Error".to_string(), trace: message.clone(), message }
    }
}

/// Collects a cell's outputs in notebook form and passes them on as they come, printed text in
/// batches so a chatty loop doesn't flood the window.
struct Outputs<'a> {
    cell: &'a str,
    emit: &'a (dyn Fn(Value) + Send + Sync),
    list: Vec<Value>,
    pending: Option<(String, String)>,
    printed: usize,
    bytes: usize,
}

impl Outputs<'_> {
    fn text(&mut self, name: &str, text: &str) {
        if self.printed >= MAX_STREAM_BYTES {
            return;
        }
        self.printed += text.len();
        let text = if self.printed >= MAX_STREAM_BYTES { format!("{text}\n[more output not shown]\n") } else { text.to_string() };
        match &mut self.pending {
            Some((stream, pending)) if stream == name => pending.push_str(&text),
            _ => {
                self.flush();
                self.pending = Some((name.to_string(), text));
            }
        }
    }

    fn flush(&mut self) {
        let Some((name, text)) = self.pending.take() else { return };
        (self.emit)(json!({ "type": "output", "cell": self.cell, "output": { "output_type": "stream", "name": name, "text": text } }));
        if let Some(last) = self.list.last_mut().filter(|last| last["output_type"] == "stream" && last["name"] == name.as_str()) {
            let joined = format!("{}{text}", last["text"].as_str().unwrap_or_default());
            last["text"] = json!(joined);
        } else {
            self.list.push(json!({ "output_type": "stream", "name": name, "text": text }));
        }
    }

    fn push(&mut self, mut output: Value) {
        self.flush();
        let size = output["data"].to_string().len();
        self.bytes += size;
        if self.bytes > MAX_OUTPUT_BYTES {
            output["data"] = json!({ "text/plain": format!("[an output of {} MB is too large to keep]", size / 1_000_000) });
        }
        (self.emit)(json!({ "type": "output", "cell": self.cell, "output": output }));
        self.list.push(output);
    }

    fn finish(mut self) -> Vec<Value> {
        self.flush();
        self.list
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_cell(session: &Session, run: &Run, kernels: &mut Kernels, graph: &Graph, cell: &Cell, host: &Host, count: u64, outputs: &mut Outputs<'_>) -> Result<Made, CellError> {
    let folders = &host.folders;
    let mut inputs: Map<String, Value> = cell.values.iter().map(|(variable, value)| (variable.clone(), json!({ "value": value }))).collect();
    for (variable, from) in &cell.inputs {
        let source = graph.by_id(from).ok_or_else(|| format!("The cell feeding {variable} is gone."))?;
        if !lock(&session.ran).contains_key(from) {
            return Err(format!("{} hasn't run yet, so {variable} has no value.", source.name).into());
        }
        let given = if matches!(source.language, Language::Shell | Language::Ai) {
            json!({ "value": kernels.held.get(from).cloned().unwrap_or_default() })
        } else if source.language == cell.language {
            json!({ "ref": from })
        } else {
            let kernel = kernels.running.get_mut(&source.language).ok_or_else(|| format!("{} has to run again.", source.name))?;
            let value = kernel.export(from).await.map_err(|error| format!("{}'s value can't be passed from {} to {}: {error}.", source.name, source.language.id(), cell.language.id()))?;
            json!({ "value": value })
        };
        inputs.insert(variable.clone(), given);
    }
    if cell.language == Language::Shell {
        return run_shell(session, kernels, cell, inputs, folders, outputs).await;
    }
    if cell.language == Language::Ai {
        return run_prompt(run, kernels, cell, inputs, host, count, outputs).await;
    }

    if !kernels.running.contains_key(&cell.language) {
        let kernel = Kernel::start(cell.language, folders)?;
        lock(&session.pids).extend(kernel.pid());
        kernels.running.insert(cell.language, kernel);
    }
    let kernel = kernels.running.get_mut(&cell.language).expect("started above");
    let result = ask(kernel, cell, inputs, count, outputs).await;
    if let Err(None) = result {
        // It died: everything it held went with it.
        if let Some(pid) = kernels.running.remove(&cell.language).and_then(|kernel| kernel.pid()) {
            lock(&session.pids).remove(&pid);
        }
        session.forget_language(cell.language);
        return Err(format!("The {} process ended while running this cell, so its variables are gone.", cell.language.id()).into());
    }
    result.map_err(|error| error.expect("handled above"))
}

/// `Err(None)` means the kernel is gone.
async fn ask(kernel: &mut Kernel, cell: &Cell, inputs: Map<String, Value>, count: u64, outputs: &mut Outputs<'_>) -> Result<Made, Option<CellError>> {
    // Leftovers a background thread printed since the last cell.
    while kernel.events.try_recv().is_ok() {}
    let sent = kernel.send(&json!({ "op": "run", "cell": cell.id, "name": cell.name, "source": cell.source, "inputs": inputs })).await;
    let mut tick = tokio::time::interval(FLUSH_EVERY);
    loop {
        let event = tokio::select! {
            event = kernel.events.recv() => event,
            _ = tick.tick() => {
                outputs.flush();
                continue;
            }
        };
        // A failed send still reads what the process said before it ended, which is why it ended.
        let Some(event) = event else { return Err(None) };
        match event["type"].as_str() {
            Some("stream") => outputs.text(event["name"].as_str().unwrap_or("stdout"), event["text"].as_str().unwrap_or_default()),
            Some("display") => outputs.push(json!({ "output_type": "display_data", "data": event["data"], "metadata": {} })),
            Some("done") => {
                if let Some(error) = event["error"].as_object() {
                    let text = |key: &str| error.get(key).and_then(Value::as_str).unwrap_or_default().to_string();
                    return Err(Some(CellError { name: text("ename"), message: text("evalue"), trace: text("traceback") }));
                }
                if event["data"].as_object().is_some_and(|data| !data.is_empty()) {
                    outputs.push(json!({ "output_type": "execute_result", "data": event["data"], "metadata": {}, "execution_count": count }));
                }
                return Ok(Made { kind: event["kind"].as_str().map(str::to_string), truthy: event["truthy"].as_bool().unwrap_or(false) });
            }
            _ if sent.is_err() => return Err(None),
            _ => {}
        }
    }
}

/// The prompt as sent: `{name}` becomes that input, and inputs it doesn't mention follow it.
fn fill_prompt(source: &str, inputs: &Map<String, Value>) -> String {
    let mut prompt = String::new();
    let mut used = HashSet::new();
    let mut rest = source;
    while let Some(open) = rest.find('{') {
        let (before, from) = rest.split_at(open);
        prompt.push_str(before);
        let name = from[1..].split('}').next().unwrap_or_default();
        match inputs.get(name) {
            Some(given) if from.len() > name.len() + 1 => {
                prompt.push_str(&as_text(&given["value"]));
                used.insert(name.to_string());
                rest = &from[name.len() + 2..];
            }
            _ => {
                prompt.push('{');
                rest = &from[1..];
            }
        }
    }
    prompt.push_str(rest);
    for (name, given) in inputs.iter().filter(|(name, _)| !used.contains(*name)) {
        prompt.push_str(&format!("\n\n{name}:\n{}", as_text(&given["value"])));
    }
    prompt
}

fn as_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        value => value.to_string(),
    }
}

/// The JSON in a model's answer, which may come wrapped in a code fence.
fn json_in(answer: &str) -> Result<Value, String> {
    let text = answer.trim();
    let text = text.strip_prefix("```json").or_else(|| text.strip_prefix("```")).unwrap_or(text);
    serde_json::from_str(text.trim().trim_end_matches("```").trim()).map_err(|_| format!("The answer isn't JSON: {}", answer.chars().take(300).collect::<String>()))
}

async fn run_prompt(run: &Run, kernels: &mut Kernels, cell: &Cell, inputs: Map<String, Value>, host: &Host, count: u64, outputs: &mut Outputs<'_>) -> Result<Made, CellError> {
    let mut prompt = fill_prompt(&cell.source, &inputs);
    if prompt.trim().is_empty() {
        return Err("Write a prompt first.".to_string().into());
    }
    let wants_json = cell.options.get("format").is_some_and(|format| format == "json");
    if wants_json {
        prompt.push_str("\n\nAnswer with valid JSON only.");
    }
    let length = prompt.chars().count();
    if length > MAX_PROMPT_CHARS {
        return Err(format!("The prompt and its inputs are {length} characters. The limit is {MAX_PROMPT_CHARS}, so pass in less.").into());
    }
    let mut answer = (host.ask)(prompt, cell.options.get("model").is_some_and(|model| model == "deep"));
    let answer = loop {
        // There is no process to kill: stopping just stops waiting.
        match tokio::time::timeout(Duration::from_millis(100), &mut answer).await {
            Ok(answer) => break answer?,
            Err(_) if run.stopping.load(Ordering::SeqCst) => return Err("Stopped.".to_string().into()),
            Err(_) => {}
        }
    };
    let value = if wants_json { json_in(&answer)? } else { Value::String(answer.trim().to_string()) };
    let mut data = json!({ "text/plain": if wants_json { serde_json::to_string_pretty(&value).unwrap_or_default() } else { as_text(&value) } });
    if !value.is_string() {
        data["application/json"] = value.clone();
    }
    outputs.push(json!({ "output_type": "execute_result", "data": data, "metadata": {}, "execution_count": count }));
    let made = Made::from(&value);
    kernels.held.insert(cell.id.clone(), value);
    Ok(made)
}

/// A shell cell runs on its own each time. Its inputs are environment variables and its value is
/// what it printed.
async fn run_shell(session: &Session, kernels: &mut Kernels, cell: &Cell, inputs: Map<String, Value>, folders: &[PathBuf], outputs: &mut Outputs<'_>) -> Result<Made, CellError> {
    // cmd.exe stops at the first line break.
    let source = if cfg!(windows) {
        cell.source.lines().map(str::trim).filter(|line| !line.is_empty()).collect::<Vec<_>>().join(" && ")
    } else {
        cell.source.clone()
    };
    let mut command = build_shell_command(&source);
    for (variable, given) in inputs {
        let text = as_text(&given["value"]);
        if text.len() > MAX_ENV_BYTES {
            return Err(format!("{variable} is too large for a shell cell ({} KB). Write it to a file in another cell and read that.", text.len() / 1_000).into());
        }
        command.env(variable, text.replace('\0', ""));
    }
    let cwd = folders.first().ok_or_else(|| "The graph has no folder.".to_string())?;
    command.current_dir(shell_cwd(cwd)).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    own_group(&mut command);
    hide_command_window(&mut command);
    let mut child = command.spawn().map_err(|e| e.to_string())?;
    let pid = child.id();
    lock(&session.pids).extend(pid);

    let (sender, mut events) = mpsc::channel(256);
    if let Some(stdout) = child.stdout.take() {
        tokio::spawn(read_text(stdout, sender.clone(), "stdout"));
    }
    if let Some(stderr) = child.stderr.take() {
        tokio::spawn(read_text(stderr, sender, "stderr"));
    }
    let mut value = String::new();
    let mut tick = tokio::time::interval(FLUSH_EVERY);
    let mut exit = None;
    loop {
        tokio::select! {
            event = events.recv() => {
                let Some(event) = event else { break };
                let text = event["text"].as_str().unwrap_or_default();
                if event["name"] == "stdout" && value.len() < MAX_OUTPUT_BYTES {
                    value.push_str(text);
                }
                outputs.text(event["name"].as_str().unwrap_or("stdout"), text);
            }
            status = child.wait(), if exit.is_none() => exit = Some(status),
            _ = tick.tick() => {
                outputs.flush();
                // Something it left running in the background can hold the pipes open for good.
                if exit.is_some() && events.is_empty() {
                    break;
                }
            }
        }
    }
    let status = match exit {
        Some(status) => status,
        None => child.wait().await,
    };
    if let Some(pid) = pid {
        lock(&session.pids).remove(&pid);
    }
    let status = status.map_err(|e| e.to_string())?;
    if !status.success() {
        return Err(match status.code() {
            Some(code) => format!("Exited with code {code}."),
            None => "The command was ended.".to_string(),
        }.into());
    }
    let value = Value::String(value.trim_end_matches(['\r', '\n']).to_string());
    let made = Made::from(&value);
    kernels.held.insert(cell.id.clone(), value);
    Ok(made)
}

/// Ends the current run, if any, and the graph's kernels with every value they hold.
pub async fn stop(path: &Path) {
    let Some(session) = lock(&SESSIONS).get(path).cloned() else { return };
    let active = lock(&session.active).clone();
    if let Some(run) = &active {
        run.stopping.store(true, Ordering::SeqCst);
    }
    let kill = || lock(&session.pids).iter().copied().collect::<Vec<_>>().into_iter().for_each(kill_tree);
    kill();
    if let Some(run) = active {
        // A process that was just being started when the first pass ran is caught by the next.
        let mut finished = run.finished.subscribe();
        for _ in 0..20 {
            if tokio::time::timeout(Duration::from_millis(250), finished.wait_for(|done| *done)).await.is_ok() {
                return;
            }
            kill();
        }
        return;
    }
    *session.kernels.lock().await = Kernels::default();
    lock(&session.ran).clear();
    lock(&session.pids).clear();
}

/// The app is closing: no kernel outlives it.
pub fn stop_everything() {
    for session in lock(&SESSIONS).values() {
        lock(&session.pids).iter().copied().for_each(kill_tree);
    }
}

pub fn find_run(id: &str) -> Result<Arc<Run>, String> {
    lock(&RUNS).iter().find(|run| run.id == id).cloned().ok_or_else(|| "That run is no longer remembered.".to_string())
}

impl Run {
    pub async fn wait(&self, timeout: Duration) {
        let mut finished = self.finished.subscribe();
        let _ = tokio::time::timeout(timeout, finished.wait_for(|done| *done)).await;
    }

    /// Progress so far, with outputs as text for the model.
    pub fn summary(&self) -> Value {
        let done = *self.finished.borrow();
        let status = if !done { "running" } else if self.stopping.load(Ordering::SeqCst) { "stopped" } else { "finished" };
        let cells: Vec<Value> = lock(&self.results)
            .iter()
            .map(|cell| json!({ "cell": cell.name, "status": cell.status, "ms": cell.ms as u64, "output": outputs_text(&cell.outputs) }))
            .collect();
        json!({ "runId": self.id, "path": self.path.to_string_lossy(), "status": status, "cells": cells })
    }
}

const MAX_CELL_TEXT: usize = 6_000;

/// A cell's outputs as the model reads them: text as is, pictures named but not included.
pub fn outputs_text(outputs: &[Value]) -> String {
    // Notebook text is one string or a list of lines.
    fn joined(value: &Value) -> Vec<&str> {
        match value {
            Value::Array(lines) => lines.iter().filter_map(Value::as_str).collect(),
            value => value.as_str().into_iter().collect(),
        }
    }
    let mut parts = Vec::new();
    for output in outputs {
        match output["output_type"].as_str() {
            Some("stream") => parts.push(joined(&output["text"]).concat()),
            Some("error") => parts.push(joined(&output["traceback"]).join("\n")),
            _ => {
                let data = &output["data"];
                if let Some(picture) = ["image/png", "image/jpeg", "image/svg+xml"].iter().find(|mime| data.get(**mime).is_some()) {
                    parts.push(format!("[{picture}, shown to the user]"));
                } else {
                    parts.push(joined(&data["text/plain"]).concat());
                }
            }
        }
    }
    let text = parts.iter().map(|part| part.trim_end()).filter(|part| !part.is_empty()).collect::<Vec<_>>().join("\n");
    let length = text.chars().count();
    if length <= MAX_CELL_TEXT {
        return text;
    }
    let head: String = text.chars().take(MAX_CELL_TEXT / 3).collect();
    let tail: String = text.chars().skip(length - MAX_CELL_TEXT * 2 / 3).collect();
    format!("{head}\n[… {} characters left out …]\n{tail}", length - MAX_CELL_TEXT)
}
