use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::json;
use tauri::{AppHandle, Emitter, Manager};
use tokio::time::{sleep, Duration};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, Message},
};


use crate::config::{
    debug_log, normalize_api_url, save_config, secret_fingerprint,
    AppState, SOCKET_HEARTBEAT_MS, SOCKET_RECONNECT_MAX_MS,
};
use crate::executor::{execute_job, resolve_pending_approval};
use crate::models::{
    AgentConfig, JobDecisionMessage, JobList,
    SocketJobMessage,
};

// ── Socket state helpers ──────────────────────────────────────────────────────

pub fn set_socket_state(app: &AppHandle, status: &str, error: Option<String>) {
    debug_log("socket", "state", format!("status={status}"));
    let state = app.state::<AppState>();
    {
        let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        config.socket_status = status.to_string();
        config.socket_error = error;
        let _ = save_config(&config);
    }
    crate::desktop::refresh_tray_menu(app);
    let _ = app.emit("agent://socket-status", ());
}

pub fn clear_agent_credentials(config: &mut AgentConfig, reason: &str) {
    debug_log("config", "clear_credentials", format!("reason={reason}"));
    config.agent_id = None;
    config.credential = None;
    config.user_token = None;
    config.user_profile = None;
    config.socket_status = "disconnected".to_string();
    config.socket_error = Some(reason.to_string());
}

// ── Folder sync ───────────────────────────────────────────────────────────────

const SOCKET_IO_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn sync_folders_with_config(client: &Client, config: &AgentConfig) -> Result<(), String> {
    let credential = config.credential.clone().ok_or("Agent is not registered.")?;
    debug_log("folders", "sync_start", format!("count={}", config.folders.len()));
    let response = client
        .put(format!("{}/api/agent/folders", config.api_url))
        .timeout(SOCKET_IO_TIMEOUT)
        .bearer_auth(credential)
        .json(&json!({ "folders": config.folders, "scratchpadRoot": crate::scratchpad::display_root() }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status().is_success() {
        Ok(())
    } else {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        debug_log("folders", "sync_failed", format!("status={status}"));
        Err(body)
    }
}

// ── WebSocket loop ────────────────────────────────────────────────────────────

pub async fn socket_loop(app: AppHandle) {
    let mut reconnect_ms = 1_000u64;
    debug_log("socket", "loop_started", "");

    loop {
        let state = app.state::<AppState>();
        let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();

        let Some(credential) = config.credential.clone() else {
            set_socket_state(&app, "disconnected", Some("Agent is not registered yet.".to_string()));
            sleep(Duration::from_millis(reconnect_ms)).await;
            continue;
        };

        let fp = secret_fingerprint(&credential);
        let ws_url = websocket_url(&config.api_url);
        debug_log("socket", "connect_attempt", format!("fp={fp} delay_ms={reconnect_ms}"));

        let mut request = match ws_url.into_client_request() {
            Ok(r) => r,
            Err(e) => {
                set_socket_state(&app, "reconnecting", Some(format!("WebSocket request failed: {e}")));
                reconnect_ms = backoff(reconnect_ms);
                sleep(Duration::from_millis(reconnect_ms)).await;
                continue;
            }
        };

        match HeaderValue::from_str(&format!("Bearer {credential}")) {
            Ok(v) => { request.headers_mut().insert("Authorization", v); }
            Err(e) => {
                set_socket_state(&app, "reconnecting", Some(format!("Authorization header failed: {e}")));
                reconnect_ms = backoff(reconnect_ms);
                sleep(Duration::from_millis(reconnect_ms)).await;
                continue;
            }
        }

        let connected = tokio::time::timeout(SOCKET_IO_TIMEOUT, connect_async(request)).await
            .map_err(|_| "WebSocket handshake timed out.".to_string())
            .and_then(|result| result.map_err(|e| e.to_string()));
        match connected {
            Ok((socket, _)) => {
                debug_log("socket", "connected", format!("fp={fp}"));
                set_socket_state(&app, "connected", None);
                if let Err(e) = sync_folders_with_config(&state.client, &config).await {
                    debug_log("folders", "sync_error", e);
                }
                // Drain any jobs (e.g. notifications) that were queued while the desktop was offline
                drain_queued_jobs(&app, &state, &config, &credential, &fp).await;
                reconnect_ms = 1_000;
                run_connected_loop(&app, socket, &credential, &fp).await;
            }
            Err(err_str) => {
                debug_log("socket", "connect_error", format!("fp={fp} err={err_str}"));
                set_socket_state(&app, "reconnecting", Some(err_str));
                handle_offline_fallback(&app, &state, &config, &credential, &fp).await;
            }
        }

        sleep(Duration::from_millis(reconnect_ms)).await;
        reconnect_ms = backoff(reconnect_ms);
    }
}

fn websocket_url(api_url: &str) -> String {
    let base = normalize_api_url(api_url);
    let ws_base = base
        .strip_prefix("https://").map(|r| format!("wss://{r}"))
        .or_else(|| base.strip_prefix("http://").map(|r| format!("ws://{r}")))
        .unwrap_or(base);
    format!("{ws_base}/api/agent/socket")
}

fn backoff(current_ms: u64) -> u64 {
    (current_ms * 2).min(SOCKET_RECONNECT_MAX_MS)
}

/// How many heartbeats between rescans of ~/.agents/skills: about every 30 seconds.
const LOCAL_SKILL_RESCAN_TICKS: u64 = 6;

async fn send_message<S>(app: &AppHandle, sink: &mut S, message: Message) -> bool
where
    S: SinkExt<Message> + Unpin,
    S::Error: std::fmt::Display,
{
    let error = match tokio::time::timeout(SOCKET_IO_TIMEOUT, sink.send(message)).await {
        Ok(Ok(())) => return true,
        Ok(Err(error)) => format!("WebSocket send failed: {error}"),
        Err(_) => "WebSocket send timed out.".to_string(),
    };
    set_socket_state(app, "reconnecting", Some(error));
    false
}

async fn run_connected_loop(
    app: &AppHandle,
    socket: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    credential: &str,
    fp: &str,
) {
    let (mut write, mut read) = socket.split();
    let command_trust_mode = app.state::<AppState>().config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).command_trust_mode.clone();
    let hello = json!({ "type": "hello", "commandTrustMode": command_trust_mode, "checksJobStart": true });
    if !send_message(app, &mut write, Message::Text(hello.to_string().into())).await {
        return;
    }
    let mut heartbeat = tokio::time::interval(Duration::from_millis(SOCKET_HEARTBEAT_MS));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The names and descriptions of the skills in ~/.agents/skills (local_skills.rs), sent on
    // connect and again whenever a rescan finds them changed, so chats from this computer list them.
    let mut local_skill_index = crate::local_skills::index_message(&crate::local_skills::scan()).to_string();
    if !send_message(app, &mut write, Message::Text(local_skill_index.clone().into())).await {
        return;
    }
    let mut ticks: u64 = 0;
    // Dropping the connection cancels any retry pass still working through its outbox.
    let mut result_retry = tokio::task::JoinSet::new();

    // Lets code outside this loop (queue_for_approval, on the executor side) push a message onto
    // this specific live connection — e.g. syncing a newly queued local-command approval to the
    // backend. Once this function returns, `outbound_rx` drops and any further send on the
    // stored sender simply fails (silently, by design — see queue_for_approval) until the next
    // connection replaces it.
    let (outbound_tx, mut outbound_rx) = tokio::sync::mpsc::unbounded_channel();
    *app.state::<AppState>().outbound.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(outbound_tx);

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                let current = app.state::<AppState>().config.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner).credential.clone();
                if current.as_deref() != Some(credential) {
                    debug_log("socket", "closing_after_logout", format!("fp={fp}"));
                    let _ = tokio::time::timeout(Duration::from_secs(1), write.close()).await;
                    set_socket_state(app, "disconnected", Some("Logged out.".to_string()));
                    return;
                }
                if !send_message(app, &mut write, Message::Text(json!({ "type": "heartbeat" }).to_string().into())).await {
                    return;
                }
                ticks += 1;
                if let Some(Err(error)) = result_retry.try_join_next() {
                    debug_log("socket", "result_retry_error", format!("{error}"));
                }
                if result_retry.is_empty() {
                    let app = app.clone();
                    result_retry.spawn(async move {
                        let state = app.state::<AppState>();
                        let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
                        crate::executor::retry_job_results(&state, &config).await;
                    });
                }
                if ticks % LOCAL_SKILL_RESCAN_TICKS == 0 {
                    let index = crate::local_skills::index_message(&crate::local_skills::scan()).to_string();
                    if index != local_skill_index {
                        local_skill_index = index;
                        if !send_message(app, &mut write, Message::Text(local_skill_index.clone().into())).await {
                            return;
                        }
                    }
                }
            }
            Some(message) = outbound_rx.recv() => {
                if !send_message(app, &mut write, message).await {
                    return;
                }
            }
            next = read.next() => {
                let Some(Ok(message)) = next else {
                    set_socket_state(app, "reconnecting", Some("WebSocket closed.".to_string()));
                    return;
                };
                if !message.is_text() {
                    continue;
                }
                let text = message.to_text().unwrap_or_default();
                let Ok(payload) = serde_json::from_str::<SocketJobMessage>(text) else {
                    continue;
                };
                match payload.kind.as_str() {
                    "job_request" => {
                        if let Some(job) = payload.job {
                            debug_log("socket", "job_request", format!("job_id={} kind={}", job.id, job.kind));
                            let handle = app.clone();
                            tokio::spawn(async move { execute_job(handle, job).await; });
                        }
                    }
                    "job_decision" => {
                        if let Ok(decision) = serde_json::from_str::<JobDecisionMessage>(text) {
                            debug_log("socket", "job_decision", format!("job_id={} approved={}", decision.job_id, decision.approved));
                            let handle = app.clone();
                            tokio::spawn(async move {
                                if let Err(e) = resolve_pending_approval(&handle, &decision.job_id, decision.approved).await {
                                    debug_log("socket", "job_decision_error", format!("job_id={} err={e}", decision.job_id));
                                }
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn drain_queued_jobs(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    config: &AgentConfig,
    credential: &str,
    fp: &str,
) {
    if let Ok(resp) = state.client
        .get(format!("{}/api/agent/jobs", config.api_url))
        .timeout(SOCKET_IO_TIMEOUT)
        .bearer_auth(credential)
        .send()
        .await
    {
        if let Ok(list) = resp.json::<JobList>().await {
            if !list.jobs.is_empty() {
                debug_log("socket", "drain_queued", format!("fp={fp} count={}", list.jobs.len()));
            }
            for job in list.jobs {
                let handle = app.clone();
                tokio::spawn(async move { execute_job(handle, job).await; });
            }
        }
    }
}

async fn handle_offline_fallback(
    app: &AppHandle,
    state: &tauri::State<'_, AppState>,
    config: &AgentConfig,
    credential: &str,
    fp: &str,
) {
    let heartbeat = state.client
        .post(format!("{}/api/agent/heartbeat", config.api_url))
        .timeout(SOCKET_IO_TIMEOUT)
        .bearer_auth(credential)
        .send()
        .await;

    match &heartbeat {
        Ok(r) => debug_log("http_fallback", "heartbeat", format!("fp={fp} status={}", r.status())),
        Err(e) => debug_log("http_fallback", "heartbeat_error", format!("fp={fp} err={e}")),
    }

    if heartbeat.as_ref().is_ok_and(|r| r.status().as_u16() == 401) {
        let mut cfg = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if cfg.credential.as_deref() == Some(credential) {
            clear_agent_credentials(&mut cfg, "You were signed out. Sign in again to keep using Aloe.");
            let _ = save_config(&cfg);
        }
        drop(cfg);
        let _ = app.emit("agent://socket-status", ());
        return;
    }

    drain_queued_jobs(app, state, config, credential, fp).await;
}
