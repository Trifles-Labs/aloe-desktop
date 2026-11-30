use chrono::{DateTime, Utc};
use serde_json::{json, Value};
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, Command},
    time::{sleep, Duration, Instant},
};
use tauri::{AppHandle, Emitter};
use uuid::Uuid;

use crate::{
    config::{save_config, AppState, COMMAND_TIMEOUT_SECONDS, MAX_TERMINAL_BUFFER_BYTES},
    fs::{assert_granted, input_string, truncate_text},
    models::{AgentConfig, PersistedTerminalSession},
    shell::{build_shell_command, hide_command_window, shell_cwd},
};

const MAX_BUFFER_BYTES: usize = MAX_TERMINAL_BUFFER_BYTES;

#[derive(Clone)]
pub struct TerminalSession {
    pub id: String,
    pub command: String,
    pub cwd: String,
    pub started_at: DateTime<Utc>,
    pub output: Arc<Mutex<String>>,
    pub child: Arc<tokio::sync::Mutex<Child>>,
    pub stdin: Arc<tokio::sync::Mutex<Option<ChildStdin>>>,
    /// The conversation whose job started it, so the Aloe Code window can list a session's commands.
    pub conversation_id: Option<String>,
}

/// Least time between two `agent://terminal-output` events for one stream. The Code window reads
/// the output itself when poked, so the event only has to say that something arrived.
const OUTPUT_EVENT_INTERVAL: Duration = Duration::from_millis(100);

fn should_notify(last: Option<Instant>, now: Instant) -> bool {
    last.map_or(true, |last| now.duration_since(last) >= OUTPUT_EVENT_INTERVAL)
}

/// Tells the Code window a session has new output: throttled while it streams, always at the end.
struct OutputNotifier {
    app: Option<AppHandle>,
    session_id: String,
    last: Option<Instant>,
}

impl OutputNotifier {
    fn poke(&mut self, force: bool) {
        let Some(app) = &self.app else { return };
        let now = Instant::now();
        if force || should_notify(self.last, now) {
            self.last = Some(now);
            let _ = app.emit("agent://terminal-output", json!({ "sessionId": self.session_id }));
        }
    }
}

fn append_output(buffer: &Arc<Mutex<String>>, stream: &str, text: &str) {
    let mut output = buffer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    output.push_str(&format!("[{stream}] {text}"));
    if output.len() > MAX_BUFFER_BYTES {
        // Forward to a char boundary, so the cut never splits a multi-byte character (a panic here
        // also poisoned this buffer's mutex for every later read).
        let mut keep_from = output.len().saturating_sub(MAX_BUFFER_BYTES);
        while !output.is_char_boundary(keep_from) {
            keep_from += 1;
        }
        let next = output[keep_from..].to_string();
        *output = next;
    }
}

async fn pipe_output<R>(mut reader: R, buffer: Arc<Mutex<String>>, stream: &'static str, mut notifier: OutputNotifier)
where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut chunk = vec![0u8; 4096];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => append_output(&buffer, stream, &String::from_utf8_lossy(&chunk[..n])),
            Err(err) => {
                append_output(&buffer, stream, &format!("read error: {err}\n"));
                break;
            }
        }
        notifier.poke(false);
    }
    notifier.poke(true);
}

pub async fn start_terminal_session(
    state: &AppState,
    config: AgentConfig,
    input: Value,
    app: Option<&AppHandle>,
    conversation_id: Option<String>,
) -> Result<Value, String> {
    let cwd = assert_granted(&config, &input_string(&input, "cwd")?)?;
    let command = input_string(&input, "command")?;
    let session_id = Uuid::new_v4().to_string();

    let mut process = build_shell_command(&command);
    process
        .kill_on_drop(true)
        .current_dir(shell_cwd(&cwd))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    hide_command_window(&mut process);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        process.as_std_mut().process_group(0);
    }

    let mut child = process.spawn().map_err(|e| e.to_string())?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdin = Arc::new(tokio::sync::Mutex::new(child.stdin.take()));
    let output = Arc::new(Mutex::new(String::new()));
    let child = Arc::new(tokio::sync::Mutex::new(child));

    let notifier = || OutputNotifier { app: app.cloned(), session_id: session_id.clone(), last: None };
    if let Some(stdout) = stdout {
        tokio::spawn(pipe_output(stdout, output.clone(), "stdout", notifier()));
    }
    if let Some(stderr) = stderr {
        tokio::spawn(pipe_output(stderr, output.clone(), "stderr", notifier()));
    }

    let session = TerminalSession {
        id: session_id.clone(),
        command: command.clone(),
        cwd: cwd.to_string_lossy().to_string(),
        started_at: Utc::now(),
        output: output.clone(),
        child,
        stdin,
        conversation_id: conversation_id.clone(),
    };

    state
        .terminals
        .lock()
        .expect("terminal sessions mutex")
        .insert(session_id.clone(), session);
    {
        let mut stored = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        stored.terminal_sessions.insert(0, PersistedTerminalSession { session_id: session_id.clone(), command: command.clone(), cwd: cwd.to_string_lossy().to_string(), started_at: Utc::now().to_rfc3339(), status: "running".to_string(), exit_code: None, conversation_id });
        stored.terminal_sessions.truncate(50);
        let _ = save_config(&stored);
    }

    if let Some(app) = app {
        let _ = app.emit("agent://terminal-output", json!({ "sessionId": session_id }));
    }

    Ok(json!({
        "sessionId": session_id,
        "cwd": cwd.to_string_lossy(),
        "command": command,
        "status": "running",
        "readHint": "Use read_terminal_session with this sessionId to fetch logs.",
    }))
}

pub async fn read_terminal_session(state: &AppState, input: Value) -> Result<Value, String> {
    let session_id = input_string(&input, "sessionId")?;
    let session = state
        .terminals
        .lock()
        .expect("terminal sessions mutex")
        .get(&session_id)
        .cloned()
        .ok_or_else(|| format!("Terminal session not found: {session_id}"))?;

    let mut child = session.child.lock().await;
    let status = match child.try_wait().map_err(|e| e.to_string())? {
        Some(exit) => json!({ "state": "exited", "exitCode": exit.code() }),
        None => json!({ "state": "running", "exitCode": null }),
    };
    if status.get("state").and_then(Value::as_str) == Some("exited") {
        let mut stored = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = stored.terminal_sessions.iter_mut().find(|item| item.session_id == session_id && item.status == "running") {
            item.status = "exited".to_string();
            item.exit_code = status.get("exitCode").and_then(Value::as_i64).map(|value| value as i32);
        }
        let _ = save_config(&stored);
    }
    let output = session.output.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let cursor = input.get("cursor").and_then(Value::as_u64).unwrap_or(0) as usize;
    let max_bytes = input.get("maxBytes").and_then(Value::as_u64).unwrap_or(64_000).clamp(1_024, MAX_BUFFER_BYTES as u64) as usize;
    let safe_cursor = if cursor <= output.len() && output.is_char_boundary(cursor) { cursor } else { 0 };
    let mut end = (safe_cursor + max_bytes).min(output.len());
    while end > safe_cursor && !output.is_char_boundary(end) { end -= 1; }
    let delta = output[safe_cursor..end].to_string();

    Ok(json!({
        "sessionId": session.id,
        "cwd": session.cwd,
        "command": session.command,
        "startedAt": session.started_at.to_rfc3339(),
        "status": status,
        "output": truncate_text(delta),
        "cursor": end,
        "hasMore": end < output.len(),
    }))
}

pub async fn wait_terminal_session(state: &AppState, input: Value) -> Result<Value, String> {
    let cursor = input.get("cursor").and_then(Value::as_u64).unwrap_or(0) as usize;
    let timeout = input.get("timeoutSeconds").and_then(Value::as_u64).unwrap_or(30).clamp(1, 45);
    // Aloe Code's bash waits for the command to finish rather than returning on the first new
    // output, which would cost a backend round trip per line of a build log.
    let until_exit = input.get("untilExit").and_then(Value::as_bool).unwrap_or(false);
    let deadline = Instant::now() + Duration::from_secs(timeout);
    loop {
        let result = read_terminal_session(state, input.clone()).await?;
        let next_cursor = result.get("cursor").and_then(Value::as_u64).unwrap_or(0) as usize;
        let running = result.pointer("/status/state").and_then(Value::as_str) == Some("running");
        if (next_cursor > cursor && !until_exit) || !running || Instant::now() >= deadline { return Ok(result); }
        sleep(Duration::from_millis(250)).await;
    }
}

pub async fn write_terminal_session(state: &AppState, input: Value) -> Result<Value, String> {
    let session_id = input_string(&input, "sessionId")?;
    let text = input_string(&input, "input")?;
    let session = state
        .terminals
        .lock()
        .expect("terminal sessions mutex")
        .get(&session_id)
        .cloned()
        .ok_or_else(|| format!("Terminal session not found: {session_id}"))?;

    tokio::time::timeout(Duration::from_secs(COMMAND_TIMEOUT_SECONDS), async {
        let mut stdin = session.stdin.lock().await;
        let stdin = stdin.as_mut().ok_or("Terminal session stdin is closed.")?;
        stdin.write_all(text.as_bytes()).await.map_err(|e| e.to_string())?;
        stdin.flush().await.map_err(|e| e.to_string())
    })
    .await
    .map_err(|_| "Terminal input timed out. Some input may already have been sent.".to_string())??;
    Ok(json!({ "sessionId": session_id, "writtenBytes": text.len() }))
}

pub async fn stop_terminal_session(state: &AppState, input: Value) -> Result<Value, String> {
    let session_id = input_string(&input, "sessionId")?;
    let session = state
        .terminals
        .lock()
        .expect("terminal sessions mutex")
        .get(&session_id)
        .cloned()
        .ok_or_else(|| format!("Terminal session not found: {session_id}"))?;

    let mut child = session.child.lock().await;
    if child.try_wait().map_err(|e| e.to_string())?.is_none() {
        if let Some(pid) = child.id() {
            #[cfg(target_os = "windows")]
            let mut stop_tree = Command::new("taskkill");
            #[cfg(target_os = "windows")]
            stop_tree.args(["/PID", &pid.to_string(), "/T", "/F"]);
            #[cfg(unix)]
            let mut stop_tree = Command::new("kill");
            #[cfg(unix)]
            stop_tree.args(["-TERM", "--", &format!("-{pid}")]);
            hide_command_window(&mut stop_tree);
            let _ = tokio::time::timeout(Duration::from_secs(5), stop_tree.kill_on_drop(true).output()).await;
        }
        if child.try_wait().map_err(|e| e.to_string())?.is_none() {
            tokio::time::timeout(Duration::from_secs(5), child.kill()).await
                .map_err(|_| "Timed out stopping the terminal session.".to_string())?
                .map_err(|e| e.to_string())?;
        }
    }
    state.terminals.lock().unwrap_or_else(std::sync::PoisonError::into_inner).remove(&session_id);
    {
        let mut stored = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(item) = stored.terminal_sessions.iter_mut().find(|item| item.session_id == session_id) { item.status = "stopped".to_string(); }
        let _ = save_config(&stored);
    }
    Ok(json!({ "sessionId": session_id, "status": "stopped" }))
}

pub async fn list_terminal_sessions(state: &AppState) -> Result<Value, String> {
    let sessions: Vec<TerminalSession> = state
        .terminals
        .lock()
        .expect("terminal sessions mutex")
        .values()
        .cloned()
        .collect();

    let mut items = Vec::new();
    for session in sessions {
        let mut child = session.child.lock().await;
        let status = match child.try_wait().map_err(|e| e.to_string())? {
            Some(exit) => json!({ "state": "exited", "exitCode": exit.code() }),
            None => json!({ "state": "running", "exitCode": null }),
        };
        items.push(json!({
            "sessionId": session.id,
            "cwd": session.cwd,
            "command": session.command,
            "startedAt": session.started_at.to_rfc3339(),
            "status": status,
            "conversationId": session.conversation_id,
        }));
    }

    let active_ids = items.iter().filter_map(|item| item.get("sessionId").and_then(Value::as_str).map(str::to_string)).collect::<Vec<_>>();
    let stored = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    for session in &stored.terminal_sessions {
        if !active_ids.iter().any(|id| *id == session.session_id) {
            items.push(json!({ "sessionId": session.session_id, "cwd": session.cwd, "command": session.command, "startedAt": session.started_at, "status": { "state": session.status, "exitCode": session.exit_code }, "conversationId": session.conversation_id }));
        }
    }
    Ok(json!({ "sessions": items, "commandTimeoutSeconds": COMMAND_TIMEOUT_SECONDS }))
}

/// The folder a session runs in, live or remembered, for the Code window's grant check.
pub fn session_cwd(state: &AppState, session_id: &str) -> Option<String> {
    if let Some(session) = state.terminals.lock().expect("terminal sessions mutex").get(session_id) {
        return Some(session.cwd.clone());
    }
    let stored = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    stored.terminal_sessions.iter().find(|item| item.session_id == session_id).map(|item| item.cwd.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_events_are_throttled_per_stream() {
        let start = Instant::now();
        assert!(should_notify(None, start));
        assert!(!should_notify(Some(start), start + Duration::from_millis(40)));
        assert!(should_notify(Some(start), start + OUTPUT_EVENT_INTERVAL));
    }

    #[test]
    fn trimming_the_buffer_never_splits_a_character() {
        let buffer = Arc::new(Mutex::new(String::new()));
        // Multi-byte output well past the cap, so the trim point has to land mid-character.
        for _ in 0..3 {
            append_output(&buffer, "stdout", &"✔ done — ok\n".repeat(MAX_BUFFER_BYTES / 10));
        }
        let output = buffer.lock().unwrap();
        assert!(output.len() <= MAX_BUFFER_BYTES + 3);
    }
}
