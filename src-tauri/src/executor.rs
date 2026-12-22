use chrono::Utc;
use serde_json::{json, Value};
use std::{path::{Path, PathBuf}, process::Stdio, time::Duration};
use tauri::{AppHandle, Emitter, Manager};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio_tungstenite::tungstenite::Message;

use crate::browser::dispatch_browser;
use crate::code_tools::{glob_files, grep_files, write_text_file};
use crate::computer::{capture_desktop_screenshot, dispatch_desktop_control};
use crate::config::{add_recent, config_path, debug_log, rescan_folder_contexts, save_config, AppState, COMMAND_TIMEOUT_SECONDS, MAX_REMEMBERED_JOBS, MAX_TEXT_BYTES};
use crate::fs::{
    apply_patch, assert_granted, attach_file, create_file, create_folder, delete_file,
    delete_folder, input_string, list_files, read_file, truncate_text, update_file, update_folder,
    write_binary_file,
};
use crate::models::{AgentConfig, AgentJob, PendingApproval};
use crate::notifications;
use crate::search::search_codebase;
use crate::shell::{build_shell_command, hide_command_window, shell_cwd};
use crate::socket::sync_folders_with_config;
use crate::terminal::{
    list_terminal_sessions, read_terminal_session, start_terminal_session, stop_terminal_session, wait_terminal_session,
    write_terminal_session,
};

/// Job kinds that can change a granted folder's MEMORY.md/AGENTS.md/CLAUDE.md. A completed job of one of
/// these kinds triggers a background re-scan + re-sync so "remember X for this project" is
/// reflected on the very next turn instead of waiting for the app to restart.
const FOLDER_CONTEXT_TRIGGER_KINDS: [&str; 6] =
    ["create_file", "update_file", "write_local_file", "write_text_file", "apply_local_patch", "delete_file"];

/// Fire-and-forget: re-scans every granted folder's context and pushes the refresh to the
/// backend. Best-effort, same as the other outbound syncs in this file — a failure here just
/// means the next natural sync (folder add, app restart) picks up the change instead.
fn maybe_resync_folder_context(app: &AppHandle, job_kind: &str, status: &str) {
    if status != "completed" || !FOLDER_CONTEXT_TRIGGER_KINDS.contains(&job_kind) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        let config_snapshot = {
            let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            rescan_folder_contexts(&mut config);
            let _ = save_config(&config);
            config.clone()
        };
        if let Err(e) = sync_folders_with_config(&state.client, &config_snapshot).await {
            debug_log("folders", "context_resync_error", e);
        }
    });
}

// ── LLM safety check (Auto mode) ─────────────────────────────────────────────
// "Auto" asks Aloe's own model — via the backend, which holds the API key and the conversation
// this command came from — whether the command is safe to run unattended, instead of matching it
// against a fixed allowlist. The backend re-derives the command from the job it already dispatched
// rather than trusting whatever this call sends, so a compromised desktop client can't talk the
// judge into approving a different command than the one that will actually run.
//
// This check is the ONLY gate in auto mode. There is deliberately no local hard veto in front of
// it any more: the previous token/compound blocklist rejected pipes, `&&`, and any command merely
// containing "curl" or "deploy", which is most real development work, so auto mode behaved as ask
// mode for everything worth automating. Everything now rides on `checkCommandSafety` in the
// backend, which fails closed on error, timeout, or an unparseable answer.

/// Generous because the judge may be a reasoning model: deepseek-reasoner answers in 2-5s warm but
/// has been measured at 11s on a cold call, and a timeout here fails closed — i.e. shows the very
/// approval prompt auto mode exists to avoid. Better to wait than to ask spuriously.
const SAFETY_CHECK_TIMEOUT_SECONDS: u64 = 40;

#[derive(serde::Deserialize)]
struct SafetyCheckResponse {
    safe: bool,
    reason: String,
    /// True when the backend's check errored out instead of reaching a verdict. It arrives as
    /// `safe: false` either way, but a check that judged nothing must not refuse the command —
    /// see the match in `execute_job`. Defaults to false so an older backend, which never sends
    /// this field, reads as a genuine verdict rather than a silent failure.
    #[serde(default)]
    failed: bool,
}

async fn check_command_safety(state: &tauri::State<'_, AppState>, config: &AgentConfig, job_id: &str) -> Result<SafetyCheckResponse, String> {
    let credential = config.credential.as_ref().ok_or("No credential configured.")?;
    let response = state.client
        .post(format!("{}/api/agent/jobs/{job_id}/check-command", config.api_url))
        .bearer_auth(credential)
        .timeout(Duration::from_secs(SAFETY_CHECK_TIMEOUT_SECONDS))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !response.status().is_success() {
        return Err(format!("Safety check returned HTTP {}.", response.status()));
    }
    response.json::<SafetyCheckResponse>().await.map_err(|e| e.to_string())
}

// ── Shell command execution ───────────────────────────────────────────────────

async fn command_output(mut pipe: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    // Keep enough to detect truncation and decode the last UTF-8 character.
    let mut prefix = Vec::new();
    (&mut pipe).take((MAX_TEXT_BYTES + 4) as u64).read_to_end(&mut prefix).await?;
    tokio::io::copy(&mut pipe, &mut tokio::io::sink()).await?;
    Ok(prefix)
}

pub async fn run_command(config: AgentConfig, input: Value) -> Result<Value, String> {
    let cwd = assert_granted(&config, &input_string(&input, "cwd")?)?;
    let command = input_string(&input, "command")?;

    let cwd = shell_cwd(&cwd);
    let mut process = build_shell_command(&command);
    process.current_dir(&cwd).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
    hide_command_window(&mut process);

    let mut child = process.spawn().map_err(|e| e.to_string())?;
    let stdout = child.stdout.take().ok_or("Command stdout is unavailable.")?;
    let stderr = child.stderr.take().ok_or("Command stderr is unavailable.")?;
    let (status, stdout, stderr) = tokio::time::timeout(Duration::from_secs(COMMAND_TIMEOUT_SECONDS), async {
        tokio::try_join!(child.wait(), command_output(stdout), command_output(stderr))
    }).await
    .map_err(|_| format!(
        "Command did not finish within {COMMAND_TIMEOUT_SECONDS} seconds and was stopped. Use start_terminal_session for long-running commands."
    ))?
    .map_err(|e| e.to_string())?;

    Ok(json!({
        "cwd": cwd.to_string_lossy(),
        "command": command,
        "exitCode": status.code(),
        "stdout": truncate_text(String::from_utf8_lossy(&stdout).to_string()),
        "stderr": truncate_text(String::from_utf8_lossy(&stderr).to_string()),
    }))
}

// ── Result reporting ──────────────────────────────────────────────────────────

fn result_outbox(config: &AgentConfig) -> Option<PathBuf> {
    let agent_id = config.agent_id.as_deref().filter(|id| is_job_id(id))?;
    Some(config_path().ok()?.with_file_name("job-results").join(agent_id))
}

fn is_job_id(id: &str) -> bool {
    id.len() == 24 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
}

async fn deliver_result(state: &AppState, config: &AgentConfig, job_id: &str, body: &Value) -> bool {
    let Some(credential) = &config.credential else { return false };
    let response = state.client
        .post(format!("{}/api/agent/jobs/{job_id}/result", config.api_url))
        .bearer_auth(credential)
        .timeout(Duration::from_secs(5))
        .json(body)
        .send()
        .await;
    match response {
        Ok(response) => response.status().is_success(),
        Err(error) => {
            debug_log("job", "post_result_error", format!("job_id={job_id} err={error}"));
            false
        }
    }
}

async fn retry_stored_result(state: &AppState, config: &AgentConfig, path: &Path) -> bool {
    let Some(job_id) = path.file_stem().and_then(|value| value.to_str()).filter(|id| is_job_id(id)) else {
        return false;
    };
    let Ok(bytes) = tokio::fs::read(path).await else { return false };
    let Ok(body) = serde_json::from_slice(&bytes) else { return false };
    if !deliver_result(state, config, job_id, &body).await {
        return false;
    }
    let _ = tokio::fs::remove_file(path).await;
    true
}

pub async fn retry_job_results(state: &AppState, config: &AgentConfig) {
    let Some(directory) = result_outbox(config) else { return };
    let Ok(mut entries) = tokio::fs::read_dir(directory).await else { return };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|value| value.to_str()) == Some("json")
            && retry_stored_result(state, config, &path).await
        {
            break;
        }
    }
}

pub async fn post_result(
    state: &AppState,
    config: &AgentConfig,
    job_id: &str,
    status: &str,
    result: Option<Value>,
    error: Option<String>,
) {
    let body = json!({ "status": status, "result": result, "error": error });
    let path = if is_job_id(job_id) { result_outbox(config) } else { None };
    let mut stored = None;
    if let Some(directory) = path {
        let target = directory.join(format!("{job_id}.json"));
        let temporary = target.with_extension("tmp");
        let saved = async {
            tokio::fs::create_dir_all(&directory).await?;
            tokio::fs::write(&temporary, body.to_string()).await?;
            tokio::fs::rename(&temporary, &target).await
        }.await;
        match saved {
            Ok(()) => stored = Some(target),
            Err(error) => debug_log("job", "outbox_write_failed", format!("job_id={job_id} err={error}")),
        }
    }
    if deliver_result(state, config, job_id, &body).await {
        if let Some(path) = stored {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

// ── Job dispatch ──────────────────────────────────────────────────────────────

/// Saving or removing a skill in ~/.agents/skills (local_skills.rs). Other agents on this computer
/// read that folder, so these always ask, in every trust mode.
fn always_asks(kind: &str) -> bool {
    matches!(kind, "write_local_skill" | "remove_local_skill")
}

/// Sends this computer's skill index to the backend now, after a save or removal changed it,
/// rather than waiting for the socket's next rescan.
fn push_local_skill_index(state: &tauri::State<'_, AppState>) {
    crate::local_skills::push_index(state, &crate::local_skills::scan());
}

/// Job kinds that run something on the user's machine, and so go through the command-trust gate.
fn requires_command_approval(kind: &str) -> bool {
    matches!(kind, "run_command" | "run_local_command" | "start_terminal_session" | "write_terminal_session" | "run_skill_script" | "graph_run")
}

pub async fn execute_job(app: AppHandle, job: AgentJob) {
    debug_log("job", "received", format!("job_id={} kind={}", job.id, job.kind));
    let state = app.state::<AppState>();
    {
        let mut started = state.started_jobs.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if started.contains(&job.id) {
            debug_log("job", "duplicate_ignored", format!("job_id={}", job.id));
            return;
        }
        if started.len() >= MAX_REMEMBERED_JOBS {
            started.clear();
        }
        started.insert(job.id.clone());
    }
    // Snapshot once so every path check below — and every tool dispatched from it — sees the same
    // folder grants.
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();

    // Commands require explicit approval, unless "all" (run anything) or "auto" (ask Aloe's own
    // model to judge this specific command against the conversation it came from) says otherwise.
    // Input typed into a running terminal session counts as a command too: approving `python` or a
    // shell must not let everything sent to it afterwards run unseen.
    if always_asks(&job.kind) {
        queue_for_approval(&state, &app, job);
        return;
    }

    if requires_command_approval(&job.kind) {
        // A skill script whose interpreter isn't installed can never run. Say so now, rather than
        // queueing an approval card that the user approves and then watches fail.
        if job.kind == "run_skill_script" {
            if let Err(problem) = crate::skills::preflight(&job.input) {
                let input_snapshot = job.input.clone();
                post_result(&state, &config, &job.id, "failed", None, Some(problem.clone())).await;
                record_and_emit(&app, &state, &job.id, &job.kind, "failed", Some(&problem), Some(input_snapshot), None);
                return;
            }
        }
        // A version of a skill bundle that hasn't run here before always asks, whatever the mode:
        // it is code from wherever the skill came from, not a command Aloe wrote (skills.rs).
        if job.kind == "run_skill_script" && !crate::skills::is_trusted(&config, &job.input) {
            queue_for_approval(&state, &app, job);
            return;
        }

        if config.command_trust_mode == "all" {
            run_approved_command(&app, &state, &config, job, json!({ "mode": "all" })).await;
            return;
        }

        if config.command_trust_mode == "auto" {
            match check_command_safety(&state, &config, &job.id).await {
                Ok(decision) if decision.safe => {
                    let approval = json!({ "mode": "auto", "reason": decision.reason });
                    run_approved_command(&app, &state, &config, job, approval).await;
                    return;
                }
                // The check ran and said no: refuse outright and hand the reason to the model.
                Ok(decision) if !decision.failed => {
                    debug_log("job", "safety_check_declined", format!("job_id={} reason={}", job.id, decision.reason));
                    reject_command(&app, &state, &config, job, &decision.reason).await;
                    return;
                }
                // The check itself broke, so nothing has actually been judged. Fall through to
                // asking the user rather than refusing a command on no evidence.
                Ok(decision) => {
                    debug_log("job", "safety_check_unavailable", format!("job_id={} reason={}", job.id, decision.reason));
                }
                Err(e) => {
                    // Fail closed: a broken/offline safety check falls back to asking, never to
                    // running unattended.
                    debug_log("job", "safety_check_error", format!("job_id={} err={e}", job.id));
                }
            }
        }

        queue_for_approval(&state, &app, job);
        return;
    }

    let input_snapshot = job.input.clone();
    let result = match begin_job(&state, &config, &job.id).await {
        Ok(()) => dispatch_tool(&app, &state, &config, &job).await,
        Err(error) => Err(error),
    };
    let (status, output, error) = outcome(result);
    // The desktop agent waits on every Cua step, so its result goes over the open socket first,
    // which skips a new HTTPS request. The POST still follows as the reliable path, in case the
    // socket dropped before the message went out; the backend just records the same result again.
    if job.kind.starts_with("desktop_cua") {
        if let Some(sender) = state.outbound.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
            let message = json!({ "type": "job_result", "jobId": job.id, "status": status, "result": output, "error": error });
            let _ = sender.send(Message::Text(message.to_string().into()));
        }
    }
    post_result(&state, &config, &job.id, status, output.clone(), error.clone()).await;
    debug_log("job", "completed", format!("job_id={} kind={} status={status}", job.id, job.kind));
    record_and_emit(&app, &state, &job.id, &job.kind, status, error.as_deref(), Some(input_snapshot), output);
    maybe_resync_folder_context(&app, &job.kind, status);
}

/// Runs a run_command/start_terminal_session job that's already been cleared to execute without
/// asking — either "all" mode, or "auto" mode after `check_command_safety` came back safe.
///
/// `approval` records which of those it was, and the judge's own words when a judge was involved.
/// That verdict used to exist only in this device's debug log, so a command the user never saw
/// approved simply appeared in chat as having run. It rides back on the result instead, where the
/// chat card can show what cleared the command alongside what the command did.
async fn run_approved_command(app: &AppHandle, state: &tauri::State<'_, AppState>, config: &AgentConfig, job: AgentJob, approval: Value) {
    let input_snapshot = job.input.clone();
    let result = match begin_job(state, config, &job.id).await {
        Ok(()) => dispatch_tool(app, state, config, &job).await,
        Err(error) => Err(error),
    };
    let result = result.map(|value| with_approval(value, approval));
    let (status, output, error) = outcome(result);
    post_result(state, config, &job.id, status, output.clone(), error.clone()).await;
    record_and_emit(app, state, &job.id, &job.kind, status, error.as_deref(), Some(input_snapshot), output);
}

/// Adds the `approval` field to a command result, leaving anything that is not a JSON object alone.
fn with_approval(mut value: Value, approval: Value) -> Value {
    if let Some(map) = value.as_object_mut() {
        map.insert("approval".to_string(), approval);
    }
    value
}

fn outcome(result: Result<Value, String>) -> (&'static str, Option<Value>, Option<String>) {
    match result {
        Ok(v) => ("completed", Some(v), None),
        Err(m) => ("failed", None, Some(m)),
    }
}

fn record_and_emit(
    app: &AppHandle,
    state: &tauri::State<AppState>,
    job_id: &str,
    kind: &str,
    status: &str,
    error: Option<&str>,
    input: Option<Value>,
    output: Option<Value>,
) {
    let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    add_recent(&mut config, job_id, kind, status, error.unwrap_or("Completed"), input, output);
    let _ = save_config(&config);
    drop(config);
    let _ = app.emit("agent://recent-actions", ());
}

/// Refuses a command outright in "auto" mode and tells the model why.
///
/// The alternative — queueing it for manual approval — meant the judge's reasoning went only to a
/// UI the user often is not looking at, while the model saw nothing at all and was left waiting on
/// a card it could not explain. Returning the reason as the tool's error puts it in the one place
/// that can act on it: the model can say what happened, propose a narrower command, or ask the
/// user directly, all within the same turn.
///
/// A refusal is not final for the user: the model relays the reason, and if they approve the
/// command in the conversation, the retry is judged with their approval in the transcript. That is
/// why the message asks the model to offer a retry rather than to give up — see `buildPrompt` in
/// the backend's command_safety.ts, where a user's own message is what authorizes a command.
async fn reject_command(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    config: &AgentConfig,
    job: AgentJob,
    reason: &str,
) {
    let input_snapshot = job.input.clone();
    let error = format!(
        "Aloe Desktop's safety check declined this command: {reason} \
         It did not run. Tell the user plainly what was blocked and why, and ask whether they want it \
         run anyway. If they approve it in the conversation, run the same command once more: the check \
         weighs the user's own messages, so their message is what authorizes it. Do not retry it \
         unprompted, and do not re-express it through another tool to get around the check."
    );
    post_result(state, config, &job.id, "denied", None, Some(error.clone())).await;
    record_and_emit(app, state, &job.id, &job.kind, "denied", Some(&error), Some(input_snapshot), None);
}

/// Queues a command for manual approval — "ask" mode, and the fail-closed path when "auto"'s
/// safety check could not be reached at all. A check that ran and said no does not come here any
/// more; see `reject_command`.
fn queue_for_approval(state: &tauri::State<AppState>, app: &AppHandle, job: AgentJob) {
    let (command, cwd, default_reason) = if job.kind == "write_terminal_session" {
        // Shown as what it is: text typed into a session that is already running, named by the
        // command that session runs so the user can tell what will interpret it.
        let session = input_string(&job.input, "sessionId")
            .ok()
            .and_then(|id| state.terminals.lock().unwrap_or_else(std::sync::PoisonError::into_inner).get(&id).cloned());
        let text = input_string(&job.input, "input").unwrap_or_default();
        match session {
            Some(session) => (text, session.cwd, format!("Aloe wants to type this into the running terminal session `{}`.", session.command)),
            None => (text, String::new(), "Aloe wants to type this into a running terminal session.".to_string()),
        }
    } else if always_asks(&job.kind) {
        crate::local_skills::approval_summary(&job.kind, &job.input)
    } else if job.kind == "run_skill_script" {
        let first_run = !crate::skills::is_trusted(&state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner), &job.input);
        (
            crate::skills::command_line(&job.input),
            input_string(&job.input, "cwd").unwrap_or_default(),
            crate::skills::approval_reason(&job.input, first_run),
        )
    } else {
        (
            input_string(&job.input, "command").unwrap_or_default(),
            input_string(&job.input, "cwd").unwrap_or_default(),
            "Aloe requested this command.".to_string(),
        )
    };
    let pending = PendingApproval {
        job_id: job.id.clone(),
        expires_at: job.expires_at,
        job_kind: job.kind.clone(),
        conversation_id: job.conversation_id.clone(),
        command,
        cwd,
        // A skill script's reason is always this device's own: it says whether this is a first run.
        reason: if job.kind == "run_skill_script" || always_asks(&job.kind) { default_reason } else { input_string(&job.input, "reason").unwrap_or(default_reason) },
        requested_at: Utc::now().to_rfc3339(),
        input: job.input,
    };
    debug_log("job", "approval_queued", format!("job_id={} kind={}", job.id, job.kind));

    // A decision can arrive as soon as either the socket or the voice prompt sees this job.
    state.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(pending.clone());

    // Mirrors this into the backend's approval queue, so it shows up in the web /app/approvals
    // page alongside email/calendar/GitHub actions — not just in this device's own panel.
    // Best-effort: if the socket isn't up right now, the row simply doesn't exist remotely yet.
    if let Some(sender) = state.outbound.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
        // A local skill script's source goes on the approval card (the backend has no copy of it);
        // the spoken reason stays short.
        let card_reason = match crate::skills::local_script_preview(&pending.input) {
            Some(source) if pending.job_kind == "run_skill_script" => format!("{}\n\nThe script:\n{source}", pending.reason),
            _ => pending.reason.clone(),
        };
        let sync_message = json!({
            "type": "approval_requested",
            "jobId": pending.job_id.clone(),
            "reason": card_reason,
            "command": pending.command.clone(),
            "cwd": pending.cwd.clone(),
        });
        let _ = sender.send(Message::Text(sync_message.to_string().into()));
    }

    // During a voice reply the approval is read out and decided by voice (voice/prompts.rs).
    crate::voice::approval_queued(&pending);
    let _ = app.emit("agent://pending-approval", ());
}

/// Resolves one pending command approval, whether the decision came from this device's own
/// approvals panel or was relayed down from the backend after a decision on the web queue
/// (see the `job_decision` branch in socket.rs). Both paths converge here so there is exactly
/// one place that clears `state.pending`, dispatches the command, and posts the result.
pub async fn resolve_pending_approval(app: &AppHandle, job_id: &str, approved: bool) -> Result<(), String> {
    let state = app.state::<AppState>();
    let pending = {
        let mut list = state.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let idx = list
            .iter()
            .position(|i| i.job_id == job_id)
            .ok_or("Approval request not found.")?;
        list.remove(idx)
    };
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();

    if approved && pending.expires_at.is_some_and(|expires_at| expires_at <= Utc::now()) {
        return Err("This desktop approval has expired.".to_string());
    }

    if !approved {
        // Reaches the model as the tool call's error (see runLocalJob in the backend), so it is
        // phrased as something the model can act on rather than a status code.
        let error = "The user denied this command, so it did not run. Do not retry it or work \
                     around it with another tool — acknowledge the decision and ask what they \
                     would like instead."
            .to_string();
        post_result(&state, &config, &pending.job_id, "denied", None, Some(error)).await;
        return Ok(());
    }

    if let Err(error) = begin_job(&state, &config, &pending.job_id).await {
        post_result(&state, &config, &pending.job_id, "failed", None, Some(error.clone())).await;
        return Err(error);
    }

    if pending.job_kind == "run_skill_script" {
        let mut stored = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        crate::skills::trust(&mut stored, &pending.input);
        let _ = save_config(&stored);
    }

    let input_val = pending.input.clone();
    let job = AgentJob {
        id: pending.job_id.clone(),
        expires_at: pending.expires_at,
        kind: pending.job_kind.clone(),
        input: input_val.clone(),
        conversation_id: pending.conversation_id.clone(),
    };
    let result = dispatch_tool(app, &state, &config, &job).await;
    // Same stamp the unattended paths apply: this one ran because a person said so.
    let result = result.map(|value| with_approval(value, json!({ "mode": "asked" })));
    let (status, output, error) = outcome(result);
    post_result(&state, &config, &pending.job_id, status, output.clone(), error.clone()).await;
    record_and_emit(app, &state, &pending.job_id, &pending.job_kind, status, error.as_deref(), Some(input_val), output);
    maybe_resync_folder_context(app, &pending.job_kind, status);
    if always_asks(&pending.job_kind) && status == "completed" {
        push_local_skill_index(&state);
    }
    Ok(())
}

async fn begin_job(state: &AppState, config: &AgentConfig, job_id: &str) -> Result<(), String> {
    let credential = config.credential.as_ref().ok_or("This desktop is signed out.")?;
    state.client
        .post(format!("{}/api/agent/jobs/{job_id}/begin", config.api_url))
        .bearer_auth(credential)
        .timeout(Duration::from_secs(5))
        .send()
        .await
        .map_err(|error| format!("Could not verify the desktop job: {error}"))?
        .error_for_status()
        .map_err(|_| "This desktop job could not be verified or is no longer active.".to_string())?;
    Ok(())
}

pub async fn dispatch_tool(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    config: &AgentConfig,
    job: &AgentJob,
) -> Result<Value, String> {
    if job.expires_at.is_some_and(|expires_at| expires_at <= Utc::now()) {
        return Err("This desktop job has expired.".to_string());
    }
    // This job may also use its own conversation's scratch folder, and no other's (scratchpad.rs).
    let mut scoped;
    let config = match crate::scratchpad::session_for_job(job.conversation_id.as_deref(), &job.input) {
        Some(session) => {
            scoped = config.clone();
            scoped.scratchpad_session = Some(session);
            &scoped
        }
        None => config,
    };
    // The file as it was before this write, for Aloe Code's Changes pane (changes.rs).
    let tracked = crate::changes::before_job(config, job.conversation_id.as_deref(), &job.kind, &job.input);
    let result = run_tool(app, state, config, job).await;
    if let (Some(pending), Ok(_)) = (tracked, &result) {
        crate::changes::after_job(app, pending);
    }
    result
}

async fn run_tool(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    config: &AgentConfig,
    job: &AgentJob,
) -> Result<Value, String> {
    match job.kind.as_str() {
        "search_local_codebase"  => search_codebase(config, &job.input),
        // Aloe Code's tools (code_tools.rs).
        "glob_files"             => glob_files(config, &job.input),
        "grep_files"             => grep_files(config, &job.input),
        "write_text_file"        => write_text_file(config, &job.input),
        // Graphs (graph/mod.rs). Only graph_run executes anything, so only it needs approval.
        "graph_read"             => crate::graph::read_job(config, &job.input),
        "graph_edit"             => crate::graph::edit_job(app, config, &job.input),
        "graph_plan"             => crate::graph::plan_job(config, &job.input),
        "graph_run"              => crate::graph::run_job(app, config, &job.input),
        "graph_wait"             => crate::graph::wait_job(config, &job.input).await,
        "graph_stop"             => crate::graph::stop_job(config, &job.input).await,
        "list_local_files"       => list_files(config, &job.input),
        "read_local_file"        => read_file(config, &job.input),
        "write_local_file"       => update_file(config, &job.input),
        "apply_local_patch"      => apply_patch(config.clone(), job.input.clone()).await,
        "create_file"            => create_file(config, &job.input),
        "write_binary_file"      => write_binary_file(config, &job.input),
        "read_file"              => read_file(config, &job.input),
        "attach_file"            => attach_file(config, &job.input),
        "share_file"             => crate::shared_files::share_file(state, config, &job.input),
        "update_file"            => update_file(config, &job.input),
        "delete_file"            => delete_file(config, &job.input),
        "create_folder"          => create_folder(config, &job.input),
        "read_folder"            => list_files(config, &job.input),
        "update_folder"          => update_folder(config, &job.input),
        "delete_folder"          => delete_folder(config, &job.input),
        "run_command"            => run_command(config.clone(), job.input.clone()).await,
        "run_local_command"      => run_command(config.clone(), job.input.clone()).await,
        "run_skill_script"       => crate::skills::run_skill_script(&state.client, config, &job.id, &job.input).await,
        // Skills in ~/.agents/skills (local_skills.rs). Saving and removing only run once approved.
        "read_local_skill"       => crate::local_skills::read_local_skill(&job.input),
        "write_local_skill"      => crate::local_skills::write_local_skill(&job.input),
        "remove_local_skill"     => crate::local_skills::remove_local_skill(&job.input),
        "start_terminal_session" => start_terminal_session(state, config.clone(), job.input.clone(), Some(app), job.conversation_id.clone()).await,
        "read_terminal_session"  => read_terminal_session(state, job.input.clone()).await,
        "write_terminal_session" => write_terminal_session(state, job.input.clone()).await,
        "stop_terminal_session"  => stop_terminal_session(state, job.input.clone()).await,
        "list_terminal_sessions" => list_terminal_sessions(state).await,
        "wait_terminal_session"  => wait_terminal_session(state, job.input.clone()).await,
        "open_local_url"         => open_local_url(&job.input).await,
        // Media keys and Spotify links (media.rs): quicker than driving the screen.
        "press_media_key"        => crate::media::press_media_key(&job.input).await,
        "open_spotify"           => crate::media::open_spotify(&job.input).await,
        // One-step app, system and typing actions (quick_actions.rs), each with its own gate.
        "quick_app"              => crate::quick_actions::quick_app(app, &job.input).await,
        "system_control"         => crate::quick_actions::system_control(app, &job.input).await,
        "quick_type"             => crate::quick_actions::quick_type(app, &job.input).await,
        // The native folder picker, titled with Aloe's reason; the user's pick becomes a grant.
        "request_folder_access"  => crate::folder_access::request_folder_access(app, &job.input).await,
        "capture_desktop_screenshot" => capture_desktop_screenshot(app).await,
        "capture_screen_region"  => crate::computer::capture_screen_region(app, &job.input).await,
        "fit_screen_box"         => crate::computer::fit_screen_box(app, &job.input).await,
        "read_screen_text"       => crate::screen_ocr::read_screen_text(app, &job.input).await,
        "get_editor_context"     => get_editor_context(config, &job.input).await,
        "show_notification"      => show_notification(app, &job.input).await,
        // Marks over the screen during a voice reply (voice/drawing.rs).
        "draw_on_screen"         => crate::voice::drawing::apply(app, &job.input).await,
        // Timers, clocks and notes kept on the screen (voice/widgets.rs).
        "screen_widgets"         => crate::voice::widgets::apply(app, &job.input).await,
        // Aloe closing a spoken conversation when the person says they are done (voice/duplex.rs).
        "end_voice_conversation" => crate::voice::end_conversation(),
        // Deprecated (see browser.rs): kept for backends that still dispatch browser_ jobs.
        // Self-contained (its own Chrome process and CDP connection), so it needs neither config
        // nor AppState.
        kind if kind.starts_with("browser_") => dispatch_browser(kind, &job.input).await,
        // Mouse and keyboard control. Gated on the device's own desktop-control switch inside
        // dispatch_desktop_control, not on folder grants: it touches the screen, not the disk.
        kind if kind.starts_with("desktop_") => dispatch_desktop_control(app, kind, &job.input).await,
        _                        => Err(format!("Unknown job type: {}", job.kind)),
    }
}

/// The schemes `open_local_url` may hand to the OS. Anything else is refused: the OS opener runs
/// whatever handler a scheme maps to, so `file:` launches executables, a UNC path runs a binary
/// off a remote share, and handlers like `ms-msdt:` or `search-ms:` have been exploit vectors.
/// This job runs without command approval, so it must never be able to start a program.
const OPENABLE_URL_SCHEMES: [&str; 4] = ["http", "https", "mailto", "tel"];

pub(crate) fn checked_open_url(raw: &str) -> Result<String, String> {
    let parsed = url::Url::parse(raw.trim())
        .map_err(|_| "URL must be absolute, such as https://example.com.".to_string())?;
    if !OPENABLE_URL_SCHEMES.contains(&parsed.scheme()) {
        return Err(format!(
            "Aloe Desktop only opens http, https, mailto and tel links, not {}: links.",
            parsed.scheme()
        ));
    }
    if matches!(parsed.scheme(), "http" | "https") && parsed.host_str().map_or(true, str::is_empty) {
        return Err("URL must include a host.".to_string());
    }
    // The re-serialized form, not the raw input: it is what was checked, and it carries no stray
    // whitespace or quoting for the Windows FileProtocolHandler to reinterpret.
    Ok(parsed.to_string())
}

async fn open_local_url(input: &Value) -> Result<Value, String> {
    let url = checked_open_url(&input_string(input, "url")?)?;

    let status = if cfg!(target_os = "windows") {
        let mut cmd = Command::new("rundll32");
        cmd.arg("url.dll,FileProtocolHandler")
            .arg(&url)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        hide_command_window(&mut cmd);
        cmd.status().await
    } else if cfg!(target_os = "macos") {
        Command::new("open").arg(&url).status().await
    } else {
        Command::new("xdg-open").arg(&url).status().await
    }
    .map_err(|e| e.to_string())?;

    Ok(json!({ "url": url, "opened": status.success(), "exitCode": status.code() }))
}

async fn get_editor_context(config: &AgentConfig, input: &Value) -> Result<Value, String> {
    let cwd = input
        .get("cwd")
        .and_then(|v| v.as_str())
        .map(|path| assert_granted(config, path))
        .transpose()?;

    let output = tokio::time::timeout(
        Duration::from_secs(5),
        {
            let mut cmd = if cfg!(target_os = "windows") {
            let mut cmd = Command::new("cmd");
            cmd.arg("/C").arg("code --status");
            cmd
        } else {
            let mut cmd = Command::new("sh");
            cmd.arg("-lc").arg("code --status");
            cmd
        };
            if let Some(cwd) = &cwd {
                cmd.current_dir(cwd);
            }
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            hide_command_window(&mut cmd);
            cmd.output()
        }
    )
    .await
    .map_err(|_| "VS Code status probe timed out.".to_string())?
    .map_err(|e| e.to_string())?;

    Ok(json!({
        "cwd": cwd.map(|p| p.to_string_lossy().to_string()),
        "available": output.status.success(),
        "status": truncate_text(String::from_utf8_lossy(&output.stdout).to_string()),
        "stderr": truncate_text(String::from_utf8_lossy(&output.stderr).to_string()),
        "selectionSupport": "Install a companion editor extension to expose highlighted text and active selections.",
    }))
}

async fn show_notification(app: &AppHandle, input: &Value) -> Result<Value, String> {
    let title = input_string(input, "title")?;
    let message = input_string(input, "message")?;
    notifications::show_clickable(app, &title, &message)?;

    Ok(json!({
        "title": title,
        "message": message,
        "shown": true,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn command_output_drains_excess_and_preserves_the_utf8_prefix() {
        let mut data = vec![b'x'; MAX_TEXT_BYTES - 1];
        data.extend_from_slice("€".as_bytes());
        data.resize(MAX_TEXT_BYTES * 4, b'y');
        let mut pipe = data.as_slice();

        let prefix = command_output(&mut pipe).await.unwrap();
        assert!(pipe.is_empty());
        assert!(prefix.len() <= MAX_TEXT_BYTES + 4);
        let result = truncate_text(String::from_utf8_lossy(&prefix).into_owned());
        assert_eq!(result["truncated"], true);
        assert_eq!(result["content"].as_str().unwrap(), "x".repeat(MAX_TEXT_BYTES - 1));
    }

    #[test]
    fn open_url_allows_web_and_contact_links() {
        assert_eq!(checked_open_url("https://example.com/a?b=1").unwrap(), "https://example.com/a?b=1");
        assert!(checked_open_url("http://localhost:3000").is_ok());
        assert!(checked_open_url("mailto:someone@example.com").is_ok());
        assert!(checked_open_url("tel:+15551234567").is_ok());
    }

    #[test]
    fn open_url_refuses_schemes_that_can_launch_programs() {
        for url in [
            "file:///C:/Windows/System32/calc.exe",
            "file://attacker.example/share/payload.exe",
            "ms-msdt:/id PCWDiagnostic",
            "search-ms:query=x&crumb=location:\\\\attacker\\share",
            "javascript:alert(1)",
            "C:\\Windows\\System32\\calc.exe",
            "\\\\attacker\\share\\payload.exe",
        ] {
            assert!(checked_open_url(url).is_err(), "should refuse {url}");
        }
    }

    #[test]
    fn saving_or_removing_a_skill_always_asks() {
        assert!(always_asks("write_local_skill"));
        assert!(always_asks("remove_local_skill"));
        assert!(!always_asks("read_local_skill"));
    }

    #[test]
    fn terminal_input_needs_the_same_approval_as_commands() {
        for kind in ["run_command", "run_local_command", "start_terminal_session", "write_terminal_session", "run_skill_script", "graph_run"] {
            assert!(requires_command_approval(kind), "{kind} should need approval");
        }
        for kind in ["read_terminal_session", "list_terminal_sessions", "stop_terminal_session", "read_file", "graph_read", "graph_edit", "graph_plan"] {
            assert!(!requires_command_approval(kind), "{kind} should not need approval");
        }
    }
}
