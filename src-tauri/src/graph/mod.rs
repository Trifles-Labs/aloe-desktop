//! Aloe Code's graphs: a notebook file whose cells can also be wired together, so one cell's value
//! arrives in another as a variable. The user edits and runs them in the Graph pane; Aloe does with
//! the `graph_*` jobs. Both go through the functions here.
//!
//! Running a cell runs code, so for Aloe `graph_run` passes the same command approval as a shell
//! command (executor.rs). The approval is for specific code: the job carries the text that was
//! judged, and it only runs if the file still says exactly that.

mod doc;
mod kernel;
mod run;

use serde_json::{json, Value};
use std::{path::{Path, PathBuf}, sync::Arc, time::Duration};
use tauri::{AppHandle, Emitter, Manager};

use crate::config::AppState;
use crate::fs::{assert_granted, assert_safe_write, input_string};
use crate::models::AgentConfig;
use doc::{Graph, Op};
pub use run::stop_everything;

const EVENT: &str = "agent://graph";
const MAX_LISTED: usize = 200;
const ASK_TIMEOUT: Duration = Duration::from_secs(180);
/// Below the backend's 60-second job timeout.
const MAX_WAIT_SECONDS: u64 = 45;

fn sink(app: &AppHandle) -> run::Sink {
    let app = app.clone();
    Arc::new(move |event| {
        let _ = app.emit(EVENT, event);
    })
}

/// Everything a run needs: where it may work, where it reports, and how AI cells get answers.
fn host(app: &AppHandle, config: &AgentConfig, path: &Path) -> run::Host {
    let client = app.state::<AppState>().client.clone();
    let (url, credential) = (format!("{}/api/agent/graph/ask", config.api_url), config.credential.clone());
    let ask: run::Ask = Arc::new(move |prompt, deep| {
        let (client, url, credential) = (client.clone(), url.clone(), credential.clone());
        Box::pin(async move {
            let credential = credential.ok_or("Sign in to Aloe to run AI cells.")?;
            let response = client
                .post(url)
                .bearer_auth(credential)
                .timeout(ASK_TIMEOUT)
                .json(&json!({ "prompt": prompt, "model": if deep { "deep" } else { "fast" } }))
                .send()
                .await
                .map_err(|e| if e.is_timeout() { "Aloe took too long to answer.".to_string() } else { format!("Couldn't reach Aloe: {e}") })?;
            let status = response.status();
            let body: Value = response.json().await.unwrap_or_default();
            match body["text"].as_str().filter(|_| status.is_success()) {
                Some(text) => Ok(text.to_string()),
                None => Err(body["error"].as_str().map_or_else(|| format!("Aloe answered with an error ({status})."), str::to_string)),
            }
        })
    });
    run::Host { folders: folders(config, path), sink: sink(app), ask }
}

/// What the Graph pane draws.
fn view(path: &Path, graph: &Graph) -> Value {
    let fresh = run::fresh_cells(path, graph);
    let cells: Vec<Value> = graph
        .cells
        .iter()
        .map(|cell| {
            let (x, y) = cell.position.unwrap_or_default();
            json!({
                "id": cell.id,
                "name": cell.name,
                "language": cell.language.id(),
                "source": cell.source,
                "outputs": cell.outputs,
                "inputs": cell.inputs,
                "values": cell.values,
                "after": cell.after,
                "options": cell.options,
                "collapsed": cell.collapsed,
                "kind": cell.kind,
                "width": cell.size.map(|size| size.0),
                "height": cell.size.map(|size| size.1),
                "x": x,
                "y": y,
                "fresh": fresh.contains(&cell.id),
            })
        })
        .collect();
    json!({ "path": path.to_string_lossy(), "cells": cells, "runId": run::active_run(path).map(|run| run.id.clone()) })
}

/// What the model reads: names instead of ids, and outputs as text.
fn description(path: &Path, graph: &Graph) -> Value {
    let fresh = run::fresh_cells(path, graph);
    let cells: Vec<Value> = graph
        .cells
        .iter()
        .map(|cell| {
            let inputs: serde_json::Map<String, Value> = cell.inputs.iter().filter_map(|(variable, from)| Some((variable.clone(), json!(graph.by_id(from)?.name)))).collect();
            let mut out = json!({ "name": cell.name, "language": cell.language.id(), "source": cell.source });
            if !inputs.is_empty() {
                out["inputs"] = Value::Object(inputs);
            }
            let typed: serde_json::Map<String, Value> = cell.values.iter().filter(|(variable, _)| !cell.inputs.contains_key(*variable)).map(|(variable, value)| (variable.clone(), value.clone())).collect();
            if !typed.is_empty() {
                out["values"] = Value::Object(typed);
            }
            let after: Vec<Value> = cell.after.iter().filter_map(|after| Some(json!({ "from": graph.by_id(&after.from)?.name, "when": after.when }))).collect();
            if !after.is_empty() {
                out["after"] = json!(after);
            }
            if !cell.options.is_empty() {
                out["options"] = json!(cell.options);
            }
            let output = run::outputs_text(&cell.outputs);
            if !output.is_empty() {
                out["output"] = json!(output);
                if !fresh.contains(&cell.id) {
                    out["outputIsFromEarlierRun"] = json!(true);
                }
            }
            out
        })
        .collect();
    json!({ "path": path.to_string_lossy(), "cells": cells, "running": run::active_run(path).is_some() })
}

fn folders(config: &AgentConfig, path: &Path) -> Vec<PathBuf> {
    kernel::granted_folders(path, |dir| assert_granted(config, &dir.to_string_lossy()).is_ok())
}

fn edit(config: &AgentConfig, path: &str, ops: Vec<Op>, create: bool, input: &Value) -> Result<(PathBuf, Graph), String> {
    let path = assert_granted(config, path)?;
    assert_safe_write(&path, input)?;
    let graph = doc::change(&path, create, |graph| {
        let total = ops.len();
        for (i, op) in ops.into_iter().enumerate() {
            graph.apply(op).map_err(|error| if total > 1 { format!("Operation {} of {total}: {error} Nothing was changed.", i + 1) } else { error })?;
        }
        Ok(())
    })?;
    Ok((path, graph))
}

fn changed(app: &AppHandle, path: &Path) {
    let _ = app.emit(EVENT, json!({ "type": "changed", "path": path.to_string_lossy() }));
}

// ── Aloe's jobs (executor.rs) ─────────────────────────────────────────────────

pub fn read_job(config: &AgentConfig, input: &Value) -> Result<Value, String> {
    let path = assert_granted(config, &input_string(input, "path")?)?;
    Ok(description(&path, &doc::load(&path)?))
}

pub fn edit_job(app: &AppHandle, config: &AgentConfig, input: &Value) -> Result<Value, String> {
    let ops: Vec<Op> = serde_json::from_value(input["operations"].clone()).map_err(|e| format!("operations aren't valid: {e}"))?;
    if ops.is_empty() {
        return Err("operations is empty.".to_string());
    }
    let (path, graph) = edit(config, &input_string(input, "path")?, ops, true, input)?;
    changed(app, &path);
    let cells: Vec<&str> = graph.cells.iter().map(|cell| cell.name.as_str()).collect();
    Ok(json!({ "path": path.to_string_lossy(), "cells": cells }))
}

fn wanted_cells(input: &Value) -> Option<Vec<String>> {
    let cells: Vec<String> = input["cells"].as_array()?.iter().filter_map(Value::as_str).map(str::to_string).collect();
    (!cells.is_empty()).then_some(cells)
}

/// Step one of a run: which cells it takes and their code. The backend sends both back in
/// `graph_run`, where the approval happens.
pub fn plan_job(config: &AgentConfig, input: &Value) -> Result<Value, String> {
    let path = assert_granted(config, &input_string(input, "path")?)?;
    let graph = doc::load(&path)?;
    let cells = run::plan(&path, &graph, wanted_cells(input).as_deref())?;
    if cells.is_empty() {
        return Err("This graph has no cells to run.".to_string());
    }
    let cwd = path.parent().map(|dir| dir.to_string_lossy().to_string()).unwrap_or_default();
    Ok(json!({ "command": run::code_of(&path, &graph, &cells), "cells": cells, "cwd": cwd }))
}

/// The graph an approved run may execute: the cells named by id, only if their code is still what
/// was approved. Checked here, after any wait on the approval card, on the copy that will run.
fn approved(config: &AgentConfig, input: &Value) -> Result<(PathBuf, Graph, Vec<String>), String> {
    let path = assert_granted(config, &input_string(input, "path")?)?;
    let graph = doc::load(&path)?;
    let cells = wanted_cells(input).ok_or("cells is required.")?;
    if input_string(input, "command")? != run::code_of(&path, &graph, &cells) {
        return Err("The graph changed after this run was approved, so nothing ran. Read it and run it again.".to_string());
    }
    // Same rule for the order they run in.
    let order: Vec<String> = graph.order()?.into_iter().map(|i| graph.cells[i].id.clone()).filter(|id| cells.contains(id)).collect();
    if order != cells {
        return Err("The graph's connections changed after this run was approved, so nothing ran. Run it again.".to_string());
    }
    Ok((path, graph, cells))
}

pub fn run_job(app: &AppHandle, config: &AgentConfig, input: &Value) -> Result<Value, String> {
    let (path, graph, cells) = approved(config, input)?;
    // Outputs are saved into the file.
    assert_safe_write(&path, input)?;
    let host = host(app, config, &path);
    Ok(run::start(&path, graph, cells, host)?.summary())
}

pub async fn wait_job(config: &AgentConfig, input: &Value) -> Result<Value, String> {
    let run = run::find_run(&input_string(input, "runId")?)?;
    assert_granted(config, &run.path.to_string_lossy())?;
    let seconds = input["timeoutSeconds"].as_u64().unwrap_or(0).min(MAX_WAIT_SECONDS);
    run.wait(Duration::from_secs(seconds)).await;
    Ok(run.summary())
}

pub async fn stop_job(config: &AgentConfig, input: &Value) -> Result<Value, String> {
    let path = assert_granted(config, &input_string(input, "path")?)?;
    run::stop(&path).await;
    Ok(json!({ "path": path.to_string_lossy(), "status": "stopped" }))
}

// ── The Graph pane's commands (lib.rs) ────────────────────────────────────────

/// Notebooks in a project, most recently changed first.
pub fn list(config: &AgentConfig, project: &str) -> Result<Value, String> {
    let root = assert_granted(config, project)?;
    let mut found: Vec<(std::time::SystemTime, PathBuf)> = ignore::WalkBuilder::new(&root)
        .filter_entry(|entry| !matches!(entry.file_name().to_str(), Some("node_modules" | ".ipynb_checkpoints" | ".venv" | "venv")))
        .build()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "ipynb"))
        .filter_map(|entry| Some((entry.metadata().ok()?.modified().ok()?, entry.into_path())))
        .collect();
    found.sort_by(|a, b| b.0.cmp(&a.0));
    found.truncate(MAX_LISTED);
    let graphs: Vec<Value> = found
        .into_iter()
        .map(|(_, path)| json!({ "path": path.to_string_lossy(), "name": path.strip_prefix(&root).unwrap_or(&path).to_string_lossy().replace('\\', "/") }))
        .collect();
    Ok(json!(graphs))
}

/// A new, empty graph at the top of the project.
pub fn create(app: &AppHandle, config: &AgentConfig, project: &str, name: &str) -> Result<Value, String> {
    let name = name.trim().trim_end_matches(".ipynb").trim();
    if name.is_empty() || name.starts_with('.') || name.len() > 80 || name.chars().any(|c| c.is_control() || r#"/\:*?"<>|"#.contains(c)) {
        return Err("Use a plain file name, without slashes or special characters.".to_string());
    }
    let path = assert_granted(config, project)?.join(format!("{name}.ipynb"));
    if path.exists() {
        return Err(format!("{name}.ipynb already exists."));
    }
    let (path, graph) = edit(config, &path.to_string_lossy(), Vec::new(), true, &json!({}))?;
    changed(app, &path);
    Ok(view(&path, &graph))
}

pub fn open(config: &AgentConfig, path: &str) -> Result<Value, String> {
    let path = assert_granted(config, path)?;
    Ok(view(&path, &doc::load(&path)?))
}

pub fn edit_by_user(config: &AgentConfig, path: &str, operations: Value) -> Result<Value, String> {
    let ops: Vec<Op> = serde_json::from_value(operations).map_err(|e| e.to_string())?;
    let (path, graph) = edit(config, path, ops, false, &json!({}))?;
    Ok(view(&path, &graph))
}

/// The user pressed Run, which is their approval.
pub fn run_by_user(app: &AppHandle, config: &AgentConfig, path: &str, cells: Option<Vec<String>>) -> Result<String, String> {
    let path = assert_granted(config, path)?;
    assert_safe_write(&path, &json!({}))?;
    let graph = doc::load(&path)?;
    let cells = run::plan(&path, &graph, cells.as_deref())?;
    let host = host(app, config, &path);
    Ok(run::start(&path, graph, cells, host)?.id.clone())
}

pub async fn stop_by_user(app: &AppHandle, config: &AgentConfig, path: &str) -> Result<(), String> {
    let path = assert_granted(config, path)?;
    run::stop(&path).await;
    changed(app, &path);
    Ok(())
}

#[cfg(test)]
mod tests;
