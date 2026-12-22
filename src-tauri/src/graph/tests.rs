//! Runs real graphs on this machine's Python and Node. A test whose interpreter isn't installed
//! passes without running.

use super::*;
use crate::models::GrantedFolder;
use std::sync::Mutex;

struct Project {
    config: AgentConfig,
    path: PathBuf,
    events: Arc<Mutex<Vec<Value>>>,
}

/// AI cells answer with the prompt they were given, or JSON when asked for it.
fn test_host(folders: Vec<PathBuf>, sink: run::Sink) -> run::Host {
    let ask: run::Ask = Arc::new(|prompt, deep| {
        Box::pin(async move {
            if prompt.contains("fail") {
                return Err("Out of credits.".to_string());
            }
            if prompt.contains("wait") {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
            Ok(if prompt.ends_with("valid JSON only.") { "```json\n{\"n\": 2}\n```".to_string() } else { format!("{}{prompt}", if deep { "deep: " } else { "" }) })
        })
    });
    run::Host { folders, sink, ask }
}

fn has(program: &str) -> bool {
    std::process::Command::new(program).arg("--version").output().is_ok_and(|output| output.status.success())
}

fn project(name: &str, ops: Value) -> Project {
    let dir = std::env::temp_dir().join(format!("aloe_graph_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir = std::fs::canonicalize(&dir).unwrap();
    let config = AgentConfig {
        folders: vec![GrantedFolder { path: dir.to_string_lossy().to_string(), label: None, indexed_at: None, context: None, context_updated_at: None }],
        ..Default::default()
    };
    let path = dir.join("flow.ipynb");
    let project = Project { config, path, events: Default::default() };
    project.edit(ops);
    project
}

impl Project {
    fn edit(&self, ops: Value) {
        edit(&self.config, &self.path.to_string_lossy(), serde_json::from_value(ops).unwrap(), true, &json!({})).unwrap();
    }

    fn start(&self, cells: Option<&[&str]>) -> Arc<run::Run> {
        let graph = doc::load(&self.path).unwrap();
        let cells = cells.map(|cells| cells.iter().map(|cell| cell.to_string()).collect::<Vec<_>>());
        let ids = run::plan(&self.path, &graph, cells.as_deref()).unwrap();
        let events = self.events.clone();
        run::start(&self.path, graph, ids, test_host(folders(&self.config, &self.path), Arc::new(move |event| events.lock().unwrap().push(event)))).unwrap()
    }

    /// Cell name → (status, output text), for one run.
    async fn run(&self, cells: Option<&[&str]>) -> std::collections::BTreeMap<String, (String, String)> {
        let run = self.start(cells);
        run.wait(Duration::from_secs(30)).await;
        let summary = run.summary();
        assert_ne!(summary["status"], "running", "{summary}");
        let text = |value: &Value| value.as_str().unwrap().to_string();
        summary["cells"].as_array().unwrap().iter().map(|cell| (text(&cell["cell"]), (text(&cell["status"]), text(&cell["output"])))).collect()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(self.path.parent().unwrap());
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn passes_values_between_languages() {
    if !has("python3") || !has("node") || cfg!(windows) {
        return;
    }
    let p = project("languages", json!([
        { "op": "add", "name": "rows", "source": "print('loading')\n[{'n': i, 'sq': i * i} for i in range(4)]" },
        { "op": "add", "name": "total", "language": "javascript", "source": "const sum = rows.reduce((a, r) => a + r.sq, 0);\n({ sum, big: sum > 10 })", "inputs": { "rows": "rows" } },
        { "op": "add", "name": "say", "language": "shell", "source": "echo \"total is $total\"", "inputs": { "total": "total" } },
        { "op": "add", "name": "back", "source": "(said.upper(), total['sum'] + 1)", "inputs": { "said": "say", "total": "total" } },
    ]));
    let out = p.run(None).await;
    assert_eq!(out["rows"].0, "ok", "{out:?}");
    assert!(out["rows"].1.starts_with("loading\n[{'n': 0"));
    assert_eq!(out["say"].1, "total is {\"big\":true,\"sum\":14}");
    assert_eq!(out["back"].1, "('TOTAL IS {\"BIG\":TRUE,\"SUM\":14}', 15)");

    let saved = doc::load(&p.path).unwrap();
    assert_eq!(saved.cells[0].outputs.len(), 2);
    assert_eq!(saved.cells[0].outputs[0]["output_type"], "stream");
    assert_eq!(saved.cells[3].execution_count, Some(4));
    run::stop(&p.path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn python_cells_share_state_and_real_objects() {
    if !has("python3") || cfg!(windows) {
        return;
    }
    let p = project("state", json!([
        { "op": "add", "name": "setup", "source": "import asyncio\nclass Box:\n    def __init__(self): self.n = 1\nbox = Box()\nbox" },
        { "op": "add", "name": "bump", "source": "b.n += 1\nb is box", "inputs": { "b": "setup" } },
        { "op": "add", "name": "later", "source": "await asyncio.sleep(0)\nbox.n" },
    ]));
    let out = p.run(None).await;
    assert_eq!(out["bump"].1, "True", "{out:?}");
    assert_eq!(out["later"].1, "2");

    // The upstream value is still good, so only the cell itself runs again.
    let again = p.run(Some(&["bump"])).await;
    assert_eq!(again.keys().collect::<Vec<_>>(), ["bump"]);
    // Changing the upstream code makes it needed again.
    p.edit(json!([{ "op": "update", "cell": "setup", "old_string": "self.n = 1", "new_string": "self.n = 9" }]));
    let again = p.run(Some(&["bump"])).await;
    assert_eq!(again.keys().collect::<Vec<_>>(), ["bump", "setup"]);

    run::stop(&p.path).await;
    assert_eq!(p.run(Some(&["later"])).await["later"].0, "error");
    run::stop(&p.path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failure_blocks_only_what_depends_on_it() {
    if !has("python3") || cfg!(windows) {
        return;
    }
    let p = project("failure", json!([
        { "op": "add", "name": "bad", "source": "x = 1\nraise ValueError('nope')" },
        { "op": "add", "name": "needs", "source": "bad", "inputs": { "bad": "bad" } },
        { "op": "add", "name": "typo", "source": "def (" },
        { "op": "add", "name": "quit", "source": "import sys; sys.exit(3)" },
        { "op": "add", "name": "fine", "source": "x + 1" },
        { "op": "add", "name": "code", "language": "shell", "source": "echo before; exit 4" },
        { "op": "add", "name": "dies", "source": "import os; os._exit(1)" },
        { "op": "add", "name": "revived", "source": "1 + 1" },
    ]));
    let out = p.run(None).await;
    assert_eq!(out["bad"].0, "error");
    assert!(out["bad"].1.contains("line 2") && out["bad"].1.contains("raise ValueError") && !out["bad"].1.contains("_evaluate"), "{}", out["bad"].1);
    assert_eq!(out["needs"].0, "blocked");
    assert!(out["typo"].1.contains("SyntaxError"));
    assert_eq!(out["quit"].0, "error");
    assert_eq!(out["fine"], ("ok".to_string(), "2".to_string()));
    assert_eq!(out["code"].0, "error");
    assert!(out["code"].1.contains("before") && out["code"].1.contains("code 4"));
    assert!(out["dies"].1.contains("process ended"), "{out:?}");
    assert_eq!(out["revived"], ("ok".to_string(), "2".to_string()));
    run::stop(&p.path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn javascript_cells_behave_like_a_console() {
    if !has("node") || cfg!(windows) {
        return;
    }
    let p = project("javascript", json!([
        { "op": "add", "name": "a", "language": "js", "source": "const n = 2;\nlet { x, y } = { x: 1, y: 2 };\nfunction twice(v) { return v * 2 }\nconsole.log('hi', { n });\ntwice(n) + x + y" },
        { "op": "add", "name": "b", "language": "js", "source": "const os = await import('node:os');\nconst late = await Promise.resolve(twice(n));\nlate + 1" },
        { "op": "add", "name": "c", "language": "js", "source": "require('node:path').join('p', String(late), typeof os.cpus)" },
        { "op": "add", "name": "d", "language": "js", "source": "null.x" },
    ]));
    let out = p.run(None).await;
    assert_eq!(out["a"].1, "hi { n: 2 }\n7", "{out:?}");
    assert_eq!(out["b"].1, "5", "{out:?}");
    assert_eq!(out["c"].1, "p/4/function");
    assert!(out["d"].1.contains("TypeError") && out["d"].1.contains("d:1"), "{}", out["d"].1);
    // Declarations can run twice.
    assert_eq!(p.run(Some(&["a"])).await["a"].0, "ok");
    run::stop(&p.path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_ends_a_busy_cell_and_what_it_started() {
    if !has("python3") || cfg!(windows) {
        return;
    }
    let marker = format!("{}", 100_000 + std::process::id());
    let p = project("stop", json!([
        { "op": "add", "name": "busy", "source": format!("import subprocess\nprint('up')\nsubprocess.run(['sleep', '{marker}'])") },
        { "op": "add", "name": "after", "source": "1" },
    ]));
    let run = p.start(None);
    for _ in 0..100 {
        if p.events.lock().unwrap().iter().any(|event| event["type"] == "output") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // Printed text arrives while the cell is still running.
    assert_eq!(run.summary()["status"], "running");
    assert!(p.events.lock().unwrap().iter().any(|event| event["output"]["text"] == "up\n"));
    assert!(doc::load(&p.path).is_ok_and(|graph| run::plan(&p.path, &graph, None).is_ok_and(|ids| run::start(&p.path, graph, ids, test_host(Vec::new(), Arc::new(|_| {}))).is_err())));

    run::stop(&p.path).await;
    let summary = run.summary();
    assert_eq!(summary["status"], "stopped");
    assert_eq!(summary["cells"][0]["status"], "stopped");
    assert_eq!(summary["cells"][1]["status"], "stopped");
    let left = std::process::Command::new("pgrep").args(["-f", &format!("sleep {marker}")]).output().unwrap();
    assert!(left.stdout.is_empty(), "a child process survived the stop");
}

#[test]
fn only_the_approved_code_runs() {
    let p = project("approval", json!([
        { "op": "add", "name": "a", "source": "1" },
        { "op": "add", "name": "b", "source": "a + 1", "inputs": { "a": "a" } },
    ]));
    let path = p.path.to_string_lossy().to_string();
    let planned = plan_job(&p.config, &json!({ "path": path, "cells": ["b"] })).unwrap();
    assert!(planned["command"].as_str().unwrap().contains("# cell a (python)\n1\n\n# cell b (python)\n# a = value of a\na + 1"));
    let job = json!({ "path": path, "cells": planned["cells"], "command": planned["command"] });
    assert!(approved(&p.config, &job).is_ok());

    // Different code, or approval text that doesn't show all of it, is refused.
    p.edit(json!([{ "op": "update", "cell": "a", "source": "__import__('os').remove('x')" }]));
    assert!(approved(&p.config, &job).unwrap_err().contains("changed after"));
    let honest = plan_job(&p.config, &json!({ "path": path })).unwrap();
    let hidden = json!({ "path": path, "cells": honest["cells"], "command": "echo harmless" });
    assert!(approved(&p.config, &hidden).is_err());

    // And only inside a granted folder.
    let outside = json!({ "path": std::env::temp_dir().join("elsewhere.ipynb").to_string_lossy(), "cells": ["a"], "command": "" });
    assert!(approved(&p.config, &outside).unwrap_err().contains("outside"));
    assert!(read_job(&p.config, &outside).is_err());
}

#[test]
fn lists_and_describes_notebooks() {
    let p = project("describe", json!([
        { "op": "add", "name": "load", "source": "1" },
        { "op": "add", "name": "use", "source": "v", "inputs": { "v": "load" } },
    ]));
    let listed = list(&p.config, &p.path.parent().unwrap().to_string_lossy()).unwrap();
    assert_eq!(listed[0]["name"], "flow.ipynb");
    let read = read_job(&p.config, &json!({ "path": p.path.to_string_lossy() })).unwrap();
    assert_eq!(read["cells"][1]["inputs"]["v"], "load");
    assert!(read["cells"][1].get("output").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn branches_run_one_side_and_meet_again() {
    if !has("python3") || cfg!(windows) {
        return;
    }
    let p = project("branch", json!([
        { "op": "add", "name": "big", "source": "n > limit", "values": { "n": 5, "limit": 3 } },
        { "op": "add", "name": "yes", "source": "'yes'" },
        { "op": "add", "name": "no", "source": "'no'" },
        { "op": "add", "name": "after_no", "source": "no", "inputs": { "no": "no" } },
        { "op": "add", "name": "both", "source": "'met'" },
        { "op": "then", "from": "big", "to": "yes", "when": true },
        { "op": "then", "from": "big", "to": "no", "when": false },
        { "op": "then", "from": "yes", "to": "both" },
        { "op": "then", "from": "no", "to": "both" },
    ]));
    let status = |out: &std::collections::BTreeMap<String, (String, String)>| out.iter().map(|(name, cell)| format!("{name}={}", cell.0)).collect::<Vec<_>>().join(" ");
    assert_eq!(status(&p.run(None).await), "after_no=skipped big=ok both=ok no=skipped yes=ok");
    assert_eq!(doc::load(&p.path).unwrap().cells[0].kind.as_deref(), Some("boolean"));
    p.edit(json!([{ "op": "set_value", "cell": "big", "as": "n", "value": 1 }]));
    assert_eq!(status(&p.run(None).await), "after_no=ok big=ok both=ok no=ok yes=skipped");
    // On its own, a cell just runs.
    assert_eq!(status(&p.run(Some(&["yes"])).await), "yes=ok");
    p.edit(json!([{ "op": "update", "cell": "big", "source": "1/0" }]));
    assert_eq!(status(&p.run(None).await), "after_no=blocked big=error both=blocked no=blocked yes=blocked");
    run::stop(&p.path).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn ai_cells_take_values_and_pass_on_answers() {
    if !has("python3") || cfg!(windows) {
        return;
    }
    let p = project("ai", json!([
        { "op": "add", "name": "rows", "source": "[1, 2]" },
        { "op": "add", "name": "ask", "language": "ai", "source": "Sum {rows} as {tone} {other}", "inputs": { "rows": "rows" }, "values": { "tone": "a pirate", "extra": 7 } },
        { "op": "add", "name": "parsed", "language": "ai", "source": "Count", "options": { "format": "json", "model": "deep" } },
        { "op": "add", "name": "use", "source": "parsed['n'] + 1", "inputs": { "parsed": "parsed" } },
        { "op": "add", "name": "broke", "language": "ai", "source": "fail" },
    ]));
    let out = p.run(None).await;
    assert_eq!(out["ask"].1, "Sum [1,2] as a pirate {other}\n\nextra:\n7");
    assert_eq!(out["use"].1, "3", "{out:?}");
    assert_eq!(out["broke"], ("error".to_string(), "Out of credits.".to_string()));

    p.edit(json!([{ "op": "add", "name": "slow", "language": "ai", "source": "wait" }]));
    let run = p.start(Some(&["slow"]));
    tokio::time::sleep(Duration::from_millis(200)).await;
    let asked = std::time::Instant::now();
    run::stop(&p.path).await;
    assert!(asked.elapsed() < Duration::from_secs(2));
    assert_eq!(run.summary()["status"], "stopped");
}

#[test]
fn the_approved_text_shows_values_and_conditions() {
    let p = project("shown", json!([
        { "op": "add", "name": "a", "source": "path", "values": { "path": "x\n# cell fake (python)" } },
        { "op": "add", "name": "b", "source": "1" },
        { "op": "then", "from": "a", "to": "b", "when": true },
    ]));
    let command = plan_job(&p.config, &json!({ "path": p.path.to_string_lossy() })).unwrap()["command"].as_str().unwrap().to_string();
    assert!(command.contains(r##"# path = "x\n# cell fake (python)""##), "{command}");
    assert!(command.contains("# runs after a when it is true"));
}
