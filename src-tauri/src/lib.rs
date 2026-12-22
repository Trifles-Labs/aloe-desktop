mod browser;
mod changes;
mod code_chats;
mod code_tools;
mod computer;
mod config;
mod cua;
mod cursor;
mod desk;
mod desktop;
mod executor;
mod folder_access;
mod fs;
mod graph;
mod models;
mod notifications;
mod overlay;
mod project;
mod quick_actions;
mod screen_fit;
mod screen_grid;
mod screen_ocr;
mod scratchpad;
mod search;
mod local_skills;
mod media;
mod shared_files;
mod shell;
mod skills;
mod socket;
mod terminal;
mod updater;
mod voice;
mod workbench;

use serde_json::json;
use std::{collections::{HashMap, HashSet}, fs as std_fs, sync::Mutex};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_deep_link::DeepLinkExt;
use tauri_plugin_dialog::DialogExt;
#[cfg(target_os = "linux")]
use tauri_plugin_dialog::MessageDialogKind;
use tauri_plugin_opener::OpenerExt;
use tokio_tungstenite::tungstenite::Message;

use config::{
    debug_log, load_config, make_granted_folder, rescan_folder_contexts,
    save_config, secret_fingerprint, AppState,
};
use models::{AgentConfig, ErrorResponse, PendingApproval, RegisterResponse, SearchMatch};
use search::{search_content as search_content_fn, search_files as search_files_fn};
use socket::{clear_agent_credentials, sync_folders_with_config};

#[cfg(target_os = "linux")]
const SOFTWARE_RENDERING_ALERT_ENV: &str = "ALOE_SOFTWARE_RENDERING_ALERT";

// ── Read-only commands ────────────────────────────────────────────────────────

#[tauri::command]
fn get_config(state: State<AppState>) -> AgentConfig {
    state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

#[tauri::command]
fn get_pending_approvals(state: State<AppState>) -> Vec<PendingApproval> {
    let now = chrono::Utc::now();
    let mut pending = state.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    pending.retain(|approval| approval.expires_at.is_none_or(|expiry| expiry > now));
    pending.clone()
}

#[tauri::command]
fn hide_main_window(app: AppHandle) {
    desktop::hide_main_window(&app);
}

#[tauri::command]
fn open_external_url(app: AppHandle, url: String) -> Result<(), String> {
    app.opener()
        .open_url(url, None::<String>)
        .map_err(|error| error.to_string())
}

// ── Google sign-in deep link ─────────────────────────────────────────────────

/// Custom protocol the browser returns the Google OAuth token through
/// (`aloe://auth/callback?token=…`, minted by the web app's sign-in callback page).
const OAUTH_DEEP_LINK_SCHEME: &str = "aloe";
/// Event the frontend listens for when a deep link arrives while the app is running.
const OAUTH_TOKEN_EVENT: &str = "aloe-google-auth";

/// How long a sign-in started from this app stays open to its deep link.
const SIGN_IN_WINDOW: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// A token handed back through `aloe://auth/callback?token=…&binding=…`. `binding` is the hash
/// the backend sealed into the flow's signed OAuth state, echoed by the web callback page.
struct DeepLinkSignIn {
    token: String,
    binding_hash: String,
}

fn oauth_token_from_url(url: &url::Url) -> Option<DeepLinkSignIn> {
    if url.scheme() != OAUTH_DEEP_LINK_SCHEME
        || url.host_str() != Some("auth")
        || url.path() != "/callback"
    {
        return None;
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
            .filter(|value| !value.is_empty())
    };
    Some(DeepLinkSignIn { token: param("token")?, binding_hash: param("binding")? })
}

/// Whether a deep-link sign-in belongs to the flow this app started. Any web page can open an
/// `aloe://` link, so a token alone proves nothing: without this, a page could sign the app into
/// the attacker's account and pair this computer to it. Only the flow this app began, within its
/// window, carries the matching binding; a match consumes it so a link can't be replayed.
fn claim_pending_sign_in(app: &AppHandle, binding_hash: &str) -> bool {
    let state = app.state::<AppState>();
    let mut pending = state.pending_sign_in.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let matches = pending.as_ref().is_some_and(|flow| {
        flow.started_at.elapsed() <= SIGN_IN_WINDOW && flow.binding_hash.eq_ignore_ascii_case(binding_hash)
    });
    if matches {
        *pending = None;
    }
    matches
}

/// Called by the frontend right before it opens the browser for Google sign-in, with the hash of
/// the binding the backend issued for that flow. Replaces any earlier unfinished attempt.
#[tauri::command]
fn begin_google_sign_in(state: State<AppState>, binding_hash: String) -> Result<(), String> {
    let binding_hash = binding_hash.trim().to_ascii_lowercase();
    if binding_hash.len() != 64 || !binding_hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid sign-in binding.".to_string());
    }
    *state.pending_sign_in.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(config::PendingSignIn {
        binding_hash,
        started_at: std::time::Instant::now(),
    });
    Ok(())
}

/// Accepts a deep-link sign-in only if it finishes the flow this app started (see
/// `claim_pending_sign_in`), then hands the token to the frontend.
fn accept_deep_link_sign_in(app: &AppHandle, sign_in: DeepLinkSignIn) {
    if !claim_pending_sign_in(app, &sign_in.binding_hash) {
        debug_log("auth", "deep_link_rejected", "no matching sign-in in progress".to_string());
        return;
    }
    store_oauth_token(app, sign_in.token);
}

/// Records the signed-in token so the frontend can pick it up, and nudges the frontend if it is
/// already listening. The deep link only ever carries a fresh token, so the latest one wins.
fn store_oauth_token(app: &AppHandle, token: String) {
    {
        let state = app.state::<AppState>();
        let mut pending = state.pending_oauth.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *pending = Some(token.clone());
    }
    let _ = app.emit(OAUTH_TOKEN_EVENT, token);
    desktop::show_main_window(app);
}

/// Drains the pending Google OAuth token, if a deep link arrived before the frontend was ready.
#[tauri::command]
fn take_pending_oauth_token(state: State<AppState>) -> Option<String> {
    state
        .pending_oauth
        .lock()
        .expect("pending oauth mutex")
        .take()
}

#[tauri::command]
fn set_run_on_startup(
    app: AppHandle,
    state: State<AppState>,
    enabled: bool,
) -> Result<AgentConfig, String> {
    if enabled {
        app.autolaunch()
            .enable()
            .map_err(|error| error.to_string())?;
    } else {
        app.autolaunch()
            .disable()
            .map_err(|error| error.to_string())?;
    }
    let next = {
        let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        config.run_on_startup = enabled;
        save_config(&config)?;
        config.clone()
    };
    Ok(next)
}

#[tauri::command]
fn set_start_minimized(state: State<AppState>, enabled: bool) -> Result<AgentConfig, String> {
    let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    config.start_minimized = enabled;
    save_config(&config)?;
    Ok(config.clone())
}

// ── Connection management ─────────────────────────────────────────────────────

#[tauri::command]
fn reset_agent_connection(app: AppHandle, state: State<AppState>) -> Result<AgentConfig, String> {
    let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    clear_agent_credentials(
        &mut config,
        "Signed out. Sign in again to use Aloe on this computer.",
    );
    save_config(&config)?;
    let result = config.clone();
    drop(config);
    desktop::refresh_tray_menu(&app);
    Ok(result)
}

#[tauri::command]
async fn register_agent(
    app: AppHandle,
    state: State<'_, AppState>,
    session_token: String,
) -> Result<AgentConfig, String> {
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let session_token = session_token.trim().to_string();
    if session_token.is_empty() {
        return Err("Sign in to Aloe first.".to_string());
    }
    debug_log(
        "register",
        "start",
        format!(
            "api_url={} sessionFp={}",
            config.api_url,
            secret_fingerprint(&session_token)
        ),
    );

    // The session the browser just signed in with registers this computer directly.
    let response = state
        .client
        .post(format!("{}/api/agent/register", config.api_url))
        .bearer_auth(&session_token)
        .json(&json!({
            "deviceName": config.device_name,
            "platform": config.platform,
        }))
        .send()
        .await
        .map_err(|e| e.to_string())?;

    if !response.status().is_success() {
        let status = response.status();
        let body = response.text().await.unwrap_or_default();
        let message = serde_json::from_str::<ErrorResponse>(&body)
            .ok()
            .and_then(|p| p.error)
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                if body.trim().is_empty() {
                    format!("Registration failed with status {status}.")
                } else {
                    body
                }
            });
        return Err(format!(
            "Registration failed against {}: {message}",
            config.api_url
        ));
    }

    let registered = response
        .json::<RegisterResponse>()
        .await
        .map_err(|e| e.to_string())?;
    debug_log(
        "register",
        "created",
        format!("agent_id={}", registered.agent_id),
    );

    let verify = state
        .client
        .post(format!("{}/api/agent/heartbeat", config.api_url))
        .bearer_auth(&registered.credential)
        .send()
        .await
        .map_err(|e| format!("Registered, but credential verification failed: {e}"))?;

    if !verify.status().is_success() {
        let status = verify.status();
        let body = verify.text().await.unwrap_or_default();
        let message = serde_json::from_str::<ErrorResponse>(&body)
            .ok()
            .and_then(|p| p.error)
            .filter(|v| !v.trim().is_empty())
            .unwrap_or_else(|| {
                format!(
                    "Registered, but backend rejected the new credential: {}",
                    if body.is_empty() {
                        status.to_string()
                    } else {
                        body
                    }
                )
            });
        return Err(format!(
            "Credential verification failed against {}: {message}",
            config.api_url
        ));
    }

    let mut next = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    next.agent_id = Some(registered.agent_id);
    next.user_token = Some(
        registered
            .user_token
            .unwrap_or_else(|| registered.credential.clone()),
    );
    next.user_profile = registered.user;
    next.credential = Some(registered.credential);
    next.socket_status = "reconnecting".to_string();
    next.socket_error = None;
    save_config(&next)?;
    let result = next.clone();
    drop(next);
    desktop::refresh_tray_menu(&app);
    Ok(result)
}

// ── Settings ──────────────────────────────────────────────────────────────────

#[tauri::command]
fn set_command_trust_mode(state: State<AppState>, mode: String) -> Result<AgentConfig, String> {
    if mode != "ask" && mode != "auto" && mode != "all" {
        return Err("Unsupported command trust mode.".to_string());
    }
    let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    config.command_trust_mode = mode.clone();
    config.always_allow_commands = config.command_trust_mode == "all";
    save_config(&config)?;
    let result = config.clone();
    drop(config);

    // Best-effort live push so the backend's tool-card status text (commandStatusLabel in
    // local_agent.ts) reflects the change immediately instead of waiting for the next reconnect's
    // hello. A dropped send here just means that text lags one change behind — see
    // queue_for_approval in executor.rs for the same tradeoff on the same channel.
    if let Some(sender) = state.outbound.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref() {
        let _ = sender.send(Message::Text(json!({ "type": "trust_mode_updated", "mode": mode }).to_string().into()));
    }

    Ok(result)
}

/// Only this app's own UI can turn desktop control on. Nothing on the socket can: the backend
/// never sends this setting down, and the agent refuses to click inside this window (computer.rs).
#[tauri::command]
fn set_desktop_control_enabled(app: AppHandle, state: State<AppState>, enabled: bool) -> Result<AgentConfig, String> {
    let next = {
        let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        config.desktop_control_enabled = enabled;
        save_config(&config)?;
        config.clone()
    };
    if !enabled {
        overlay::close(&app);
    }
    Ok(next)
}

/// The overlay's Stop button.
#[tauri::command]
fn stop_desktop_control(app: AppHandle) {
    computer::disable_desktop_control(&app);
}

/// Lets a freshly created overlay window catch up on an event it was created too late to hear.
#[tauri::command]
fn desktop_control_overlay_active() -> bool {
    overlay::shows_own_windows()
}

// ── Push-to-talk voice ────────────────────────────────────────────────────────

/// The keyboard watcher stays installed either way; switched off, its chord is simply ignored.
#[tauri::command]
fn set_voice_enabled(state: State<AppState>, enabled: bool) -> Result<AgentConfig, String> {
    let next = {
        let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        config.voice_enabled = enabled;
        save_config(&config)?;
        config.clone()
    };
    if !enabled {
        voice::dismiss();
    }
    Ok(next)
}

/// Everything under Settings › Voice except the on/off switch.
#[tauri::command]
fn set_voice_prefs(state: State<AppState>, prefs: models::VoicePrefs) -> Result<AgentConfig, String> {
    let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    config.voice = prefs.normalized();
    save_config(&config)?;
    Ok(config.clone())
}

/// Closes the voice overlay.
#[tauri::command]
fn voice_stop() {
    voice::dismiss();
}

/// Where the voice overlay's island is, so only it takes the cursor.
#[tauri::command]
fn voice_overlay_island(rect: Option<voice::overlay::Rect>) {
    voice::overlay::set_island(rect);
}

/// Where the drawing's clear chip is, so it can take the cursor too.
#[tauri::command]
fn voice_overlay_chip(rect: Option<voice::overlay::Rect>) {
    voice::overlay::set_chip(rect);
}

/// Where a 3D model drawn over the screen is, so it can be rotated, zoomed and clicked.
#[tauri::command]
fn voice_overlay_model(rect: Option<voice::overlay::Rect>) {
    voice::overlay::set_model(rect);
}

/// The clear chip: takes away every mark Aloe drew over the screen.
#[tauri::command]
fn voice_clear_drawing(app: tauri::AppHandle) {
    voice::drawing::clear(&app);
}

/// The marks a freshly loaded voice overlay page should draw.
#[tauri::command]
fn voice_overlay_drawing() -> voice::drawing::Drawing {
    voice::drawing::current()
}

/// What a widget's freshly loaded page (widget.html) should show; `None` once it was closed.
#[tauri::command]
fn widget_state(app: AppHandle, id: String) -> Option<voice::widgets::Widget> {
    voice::widgets::state(&app, &id)
}

/// A click on a widget: `{ op: "pause" | "resume" | "reset" | "check" | "text" | "items", ... }`.
#[tauri::command]
fn widget_action(app: AppHandle, id: String, action: serde_json::Value) -> Result<voice::widgets::Widget, String> {
    if action.get("op").and_then(serde_json::Value::as_str) == Some("move") {
        return Err("Drag the widget to move it.".into());
    }
    voice::widgets::act(&app, &id, &action)
}

/// The widget's own close button.
#[tauri::command]
fn widget_close(app: AppHandle, id: String) {
    voice::widgets::close(&app, &id);
}

/// What a freshly loaded voice overlay page should show.
#[tauri::command]
fn voice_overlay_state() -> voice::overlay::View {
    voice::overlay::current()
}

/// The voice tour (intro.html): a frameless, transparent window centred on the screen, floating
/// over whatever is open. A second call brings the open one forward. It starts hidden and the page
/// shows it once the card is drawn, so a slow load never leaves an invisible window taking clicks.
/// Async because building a window from a synchronous command deadlocks on Windows.
#[tauri::command]
async fn open_voice_intro(app: AppHandle) -> Result<(), String> {
    if let Some(window) = app.get_webview_window(voice::overlay::INTRO_LABEL) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        return Ok(());
    }
    tauri::WebviewWindowBuilder::new(&app, voice::overlay::INTRO_LABEL, tauri::WebviewUrl::App("intro.html".into()))
        .title("Meet Aloe voice")
        .inner_size(716.0, 636.0)
        .center()
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .focused(true)
        .visible(false)
        .build()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Ends the voice tour. Destroys rather than closes, so the main window's hide-to-tray close
/// handling can never keep the transparent window alive.
#[tauri::command]
fn close_voice_intro(app: AppHandle) {
    if let Some(window) = app.get_webview_window(voice::overlay::INTRO_LABEL) {
        let _ = window.destroy();
    }
}

/// False on macOS until Input Monitoring is allowed (and always off Windows and macOS).
#[tauri::command]
fn voice_hotkey_allowed() -> bool {
    voice::hotkey::hotkey_allowed()
}

// ── Folder management ─────────────────────────────────────────────────────────

#[tauri::command]
async fn sync_folders(state: State<'_, AppState>) -> Result<(), String> {
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    sync_folders_with_config(&state.client, &config).await
}

#[tauri::command]
async fn add_folder(app: AppHandle, state: State<'_, AppState>) -> Result<AgentConfig, String> {
    let picked = app
        .dialog()
        .file()
        .blocking_pick_folder()
        .ok_or("No folder selected.")?;
    let canonical = std_fs::canonicalize(picked.to_string()).map_err(|e| e.to_string())?;
    debug_log("folders", "add", format!("path={}", canonical.display()));
    {
        let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let path_str = canonical.to_string_lossy().to_string();
        if !config.folders.iter().any(|f| f.path == path_str) {
            config.folders.push(make_granted_folder(&canonical));
        }
        save_config(&config)?;
    }
    sync_folders(state).await?;
    Ok(app
        .state::<AppState>()
        .config
        .lock()
        .expect("config mutex")
        .clone())
}

#[tauri::command]
async fn remove_folder(state: State<'_, AppState>, path: String) -> Result<AgentConfig, String> {
    debug_log("folders", "remove", format!("path={path}"));
    {
        let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        config.folders.retain(|f| f.path != path);
        save_config(&config)?;
    }
    sync_folders(state).await?;
    Ok(load_config())
}

// ── Command approval ──────────────────────────────────────────────────────────

#[tauri::command]
async fn approve_command(app: AppHandle, job_id: String, approved: bool) -> Result<(), String> {
    executor::resolve_pending_approval(&app, &job_id, approved).await
}

// ── Search commands ───────────────────────────────────────────────────────────

#[tauri::command]
fn search_content(
    state: State<AppState>,
    path: String,
    pattern: String,
    case_sensitive: bool,
) -> Result<Vec<SearchMatch>, String> {
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    search_content_fn(&config, &path, &pattern, case_sensitive)
}

#[tauri::command]
fn search_files(
    state: State<AppState>,
    path: String,
    pattern: String,
    case_sensitive: bool,
) -> Result<Vec<SearchMatch>, String> {
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    search_files_fn(&config, &path, &pattern, case_sensitive)
}

// ── Aloe Code ─────────────────────────────────────────────────────────────────

/// The branch the Aloe Code header shows for a project. Projects are granted folders, and this
/// refuses anything else so the UI can't be used to probe the rest of the disk.
#[tauri::command]
fn project_git_branch(state: State<AppState>, path: String) -> Result<Option<String>, String> {
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    let root = fs::assert_granted(&config, &path)?;
    Ok(project::git_branch(&root))
}

/// The device's own grants, which is what every Aloe Code pane command checks paths against.
fn device_config(state: &AppState) -> AgentConfig {
    state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// Files Aloe changed in one session under one project, with their original and current text.
#[tauri::command]
fn code_session_changes(state: State<AppState>, conversation_id: String, project_path: String) -> Result<serde_json::Value, String> {
    changes::session_changes(&device_config(&state), &conversation_id, &project_path)
}

/// Puts one file back the way it was before the session first changed it.
#[tauri::command]
fn code_revert_file(state: State<AppState>, conversation_id: String, path: String) -> Result<(), String> {
    changes::revert_file(&device_config(&state), &conversation_id, &path)
}

// ── Aloe Code sessions kept on this computer (code_chats.rs) ──────────────────
// Off the main thread: a session file carries every tool result and can run to megabytes.

async fn blocking<T: Send + 'static>(work: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn code_chats_list() -> Result<Vec<serde_json::Value>, String> {
    blocking(code_chats::list).await
}

#[tauri::command]
async fn code_chat_get(id: String) -> Result<Option<serde_json::Value>, String> {
    blocking(move || code_chats::get(&id)).await
}

#[tauri::command]
async fn code_chat_save(chat: serde_json::Value) -> Result<(), String> {
    blocking(move || code_chats::save(&chat)).await
}

#[tauri::command]
async fn code_chat_delete(id: String) -> Result<(), String> {
    blocking(move || code_chats::remove(&id)).await
}

fn assert_terminal_granted(state: &AppState, session_id: &str) -> Result<(), String> {
    let cwd = terminal::session_cwd(state, session_id).ok_or_else(|| format!("Terminal session not found: {session_id}"))?;
    fs::assert_granted(&device_config(state), &cwd).map(|_| ())
}

/// The commands a session ran, newest first, limited to ones that ran inside a granted folder.
#[tauri::command]
async fn code_terminal_sessions(state: State<'_, AppState>, conversation_id: String) -> Result<serde_json::Value, String> {
    let config = device_config(&state);
    let listed = terminal::list_terminal_sessions(&state).await?;
    let mut sessions: Vec<serde_json::Value> = listed["sessions"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|session| session["conversationId"].as_str() == Some(conversation_id.as_str()))
        .filter(|session| session["cwd"].as_str().is_some_and(|cwd| fs::assert_granted(&config, cwd).is_ok()))
        .collect();
    sessions.sort_by(|a, b| b["startedAt"].as_str().cmp(&a["startedAt"].as_str()));
    Ok(json!({ "sessions": sessions }))
}

/// A session's whole retained output (the buffer is capped, so this stays small) and its status.
#[tauri::command]
async fn code_terminal_read(state: State<'_, AppState>, session_id: String) -> Result<serde_json::Value, String> {
    assert_terminal_granted(&state, &session_id)?;
    terminal::read_terminal_session(&state, json!({ "sessionId": session_id, "cursor": 0, "maxBytes": config::MAX_TERMINAL_BUFFER_BYTES })).await
}

#[tauri::command]
async fn code_terminal_stop(state: State<'_, AppState>, session_id: String) -> Result<serde_json::Value, String> {
    assert_terminal_granted(&state, &session_id)?;
    terminal::stop_terminal_session(&state, json!({ "sessionId": session_id })).await
}

#[tauri::command]
fn code_list_dir(state: State<AppState>, path: String) -> Result<serde_json::Value, String> {
    workbench::list_dir(&device_config(&state), &path)
}

#[tauri::command]
fn code_read_file(state: State<AppState>, path: String) -> Result<String, String> {
    workbench::read_text(&device_config(&state), &path)
}

#[tauri::command]
fn code_write_file(state: State<AppState>, path: String, content: String) -> Result<(), String> {
    workbench::write_text(&device_config(&state), &path, &content)
}

// The Graph pane (graph/mod.rs). Off the main thread: a notebook with pictures runs to megabytes.

#[tauri::command]
async fn graph_list(state: State<'_, AppState>, project: String) -> Result<serde_json::Value, String> {
    let config = device_config(&state);
    blocking(move || graph::list(&config, &project)).await
}

#[tauri::command]
async fn graph_create(app: AppHandle, state: State<'_, AppState>, project: String, name: String) -> Result<serde_json::Value, String> {
    let config = device_config(&state);
    blocking(move || graph::create(&app, &config, &project, &name)).await
}

#[tauri::command]
async fn graph_open(state: State<'_, AppState>, path: String) -> Result<serde_json::Value, String> {
    let config = device_config(&state);
    blocking(move || graph::open(&config, &path)).await
}

#[tauri::command]
async fn graph_edit(state: State<'_, AppState>, path: String, operations: serde_json::Value) -> Result<serde_json::Value, String> {
    let config = device_config(&state);
    blocking(move || graph::edit_by_user(&config, &path, operations)).await
}

#[tauri::command]
async fn graph_run(app: AppHandle, state: State<'_, AppState>, path: String, cells: Option<Vec<String>>) -> Result<String, String> {
    graph::run_by_user(&app, &device_config(&state), &path, cells)
}

#[tauri::command]
async fn graph_stop(app: AppHandle, state: State<'_, AppState>, path: String) -> Result<(), String> {
    graph::stop_by_user(&app, &device_config(&state), &path).await
}

/// "Add project" in Aloe Code. A project is a granted folder like any other — it shows up under
/// Folder access and is removed there — but unlike `add_folder` this answers with the path the user
/// picked, including when it was already granted, so the workspace can select it.
#[tauri::command]
async fn add_project_folder(app: AppHandle, state: State<'_, AppState>) -> Result<Option<String>, String> {
    let Some(picked) = app.dialog().file().blocking_pick_folder() else {
        return Ok(None);
    };
    let canonical = std_fs::canonicalize(picked.to_string()).map_err(|e| e.to_string())?;
    let path_str = canonical.to_string_lossy().to_string();
    let added = {
        let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let added = !config.folders.iter().any(|f| f.path == path_str);
        if added {
            debug_log("folders", "add_project", format!("path={path_str}"));
            config.folders.push(make_granted_folder(&canonical));
            save_config(&config)?;
        }
        added
    };
    if added {
        sync_folders(state).await?;
    }
    Ok(Some(path_str))
}

// ── App entry point ───────────────────────────────────────────────────────────

pub fn run() {
    let mut initial_config = load_config();
    // Picks up edits made to a granted folder's MEMORY.md/AGENTS.md/CLAUDE.md while the app was closed,
    // so the very first sync after launch reflects the file's real current content.
    rescan_folder_contexts(&mut initial_config);
    debug_log(
        "app",
        "startup",
        format!(
            "api_url={} agent_id={} folders={} socket_status={}",
            initial_config.api_url,
            initial_config.agent_id.as_deref().unwrap_or("none"),
            initial_config.folders.len(),
            initial_config.socket_status,
        ),
    );

    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, argv, _cwd| {
            // On Windows/Linux a deep link launches a second instance; single-instance forwards
            // the URL argument here. An accepted sign-in also shows the window, so the deep link
            // both lands and brings the app forward.
            //
            // argv[0] is the exe's own path, and on Windows a leading drive letter (`C:\...`)
            // parses as a valid URL with scheme "c" — so this must keep scanning past the first
            // arg that merely parses as *some* URL and find the one that's actually the deep
            // link, rather than stopping at argv[0] and silently dropping the real token.
            match argv
                .iter()
                .filter_map(|arg| url::Url::parse(arg).ok())
                .find_map(|url| oauth_token_from_url(&url))
            {
                Some(sign_in) => {
                    accept_deep_link_sign_in(app, sign_in);
                    desktop::show_main_window(app);
                }
                None => desktop::show_main_window(app),
            }
        }))
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(updater::PendingUpdate::default())
        .manage(AppState {
            config: Mutex::new(initial_config),
            pending: Mutex::new(Vec::new()),
            pending_oauth: Mutex::new(None),
            pending_sign_in: Mutex::new(None),
            terminals: Mutex::new(HashMap::new()),
            client: reqwest::Client::new(),
            outbound: Mutex::new(None),
            started_jobs: Mutex::new(HashSet::new()),
        })
        .invoke_handler(tauri::generate_handler![
            get_config,
            get_pending_approvals,
            take_pending_oauth_token,
            begin_google_sign_in,
            hide_main_window,
            open_external_url,
            set_run_on_startup,
            set_start_minimized,
            reset_agent_connection,
            register_agent,
            set_command_trust_mode,
            set_desktop_control_enabled,
            stop_desktop_control,
            desktop_control_overlay_active,
            set_voice_enabled,
            set_voice_prefs,
            voice_stop,
            voice_overlay_state,
            voice_overlay_island,
            voice_overlay_chip,
            voice_overlay_model,
            voice_clear_drawing,
            voice_overlay_drawing,
            voice_hotkey_allowed,
            open_voice_intro,
            close_voice_intro,
            widget_state,
            widget_action,
            widget_close,
            sync_folders,
            add_folder,
            remove_folder,
            approve_command,
            search_content,
            search_files,
            project_git_branch,
            add_project_folder,
            code_session_changes,
            code_revert_file,
            code_chats_list,
            code_chat_get,
            code_chat_save,
            code_chat_delete,
            code_terminal_sessions,
            code_terminal_read,
            code_terminal_stop,
            code_list_dir,
            code_read_file,
            code_write_file,
            graph_list,
            graph_create,
            graph_open,
            graph_edit,
            graph_run,
            graph_stop,
            local_skills::local_skills_list,
            local_skills::local_skills_refresh,
            local_skills::local_skills_open_folder,
            shared_files::shared_file_open,
            updater::download_update,
            updater::install_update,
        ])
        .setup(|app| {
            // A green pointer a crashed desktop-control run never put back.
            cursor::restore_left_over();
            scratchpad::cleanup_in_background();
            desktop::install_tray(app)?;

            // Dev builds and portable bundles are not registered by an installer, so claim the
            // `aloe://` scheme from the app itself. Best-effort — an installed app that already
            // registered it is left untouched (registry writes are idempotent).
            #[cfg(any(windows, target_os = "linux"))]
            let _ = app.deep_link().register_all();

            let handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    if let Some(sign_in) = oauth_token_from_url(&url) {
                        accept_deep_link_sign_in(&handle, sign_in);
                    }
                }
            });

            // Cold start: the app was launched BY a deep link. No sign-in can be in flight in a
            // process that just started, so the token is refused (see claim_pending_sign_in) —
            // this still runs so the refusal is logged rather than the link silently ignored.
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    if let Some(sign_in) = oauth_token_from_url(&url) {
                        accept_deep_link_sign_in(app.handle(), sign_in);
                    }
                }
            }

            let launched_by_autostart = std::env::args().any(|arg| arg == "--autostart");
            let preferences = app
                .state::<AppState>()
                .config
                .lock()
                .expect("config mutex")
                .clone();
            if preferences.run_on_startup {
                let _ = app.autolaunch().enable();
            } else {
                let _ = app.autolaunch().disable();
            }
            #[cfg(target_os = "linux")]
            if std::env::var_os(SOFTWARE_RENDERING_ALERT_ENV).is_some() {
                app.dialog()
                    .message(
                        "Aloe detected Wayland and is starting with software rendering to avoid known WebKitGTK graphics issues. Other display servers continue to use hardware acceleration.",
                    )
                    .title("Software rendering enabled")
                    .kind(MessageDialogKind::Warning)
                    .show(|_| {});
            }
            if !(launched_by_autostart && preferences.start_minimized) {
                desktop::show_main_window(app.handle());
            }
            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                socket::socket_loop(handle).await;
            });
            voice::start(app.handle());
            voice::widgets::start(app.handle());
            Ok(())
        })
        .on_menu_event(|app, event| desktop::handle_menu_event(app, event.id().as_ref()))
        .on_tray_icon_event(desktop::handle_tray_event)
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Moved(position) = event {
                if window.label().starts_with(voice::widgets::LABEL_PREFIX) {
                    voice::widgets::moved(window.app_handle(), window.label(), *position);
                }
            }
            // Only the main window hides to the tray; every other window closes for real.
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if let Some(id) = window.label().strip_prefix(voice::widgets::LABEL_PREFIX) {
                    voice::widgets::forget(window.app_handle(), id);
                }
                if window.label() != "main" {
                    return;
                }
                api.prevent_close();
                desktop::hide_main_window(window.app_handle());
            }
        })
        .build(tauri::generate_context!())
        .expect("error while running Aloe Desktop")
        .run(|_app, event| {
            // Quitting mid-run must not leave the user with Aloe's green pointer.
            if let tauri::RunEvent::Exit = event {
                cursor::restore();
                graph::stop_everything();
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_link_needs_both_token_and_binding() {
        let url = url::Url::parse("aloe://auth/callback?token=abc&binding=def").unwrap();
        let sign_in = oauth_token_from_url(&url).expect("parsed");
        assert_eq!(sign_in.token, "abc");
        assert_eq!(sign_in.binding_hash, "def");

        for raw in [
            "aloe://auth/callback?token=abc",
            "aloe://auth/callback?binding=def",
            "aloe://auth/callback?token=&binding=def",
            "aloe://other/callback?token=abc&binding=def",
            "https://auth/callback?token=abc&binding=def",
        ] {
            assert!(oauth_token_from_url(&url::Url::parse(raw).unwrap()).is_none(), "should reject {raw}");
        }
    }
}
