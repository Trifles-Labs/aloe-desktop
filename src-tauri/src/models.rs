use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrantedFolder {
    pub path: String,
    pub label: Option<String>,
    pub indexed_at: Option<String>,
    /// The folder's own MEMORY.md / AGENTS.md / CLAUDE.md content, if present — see fs::scan_folder_context.
    /// `default` keeps deserialization of a config.json saved before this field existed working.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_updated_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DesktopUserProfile {
    pub id: String,
    pub name: String,
    pub email: String,
    pub picture: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default, rename_all = "camelCase")]
pub struct AgentConfig {
    pub api_url: String,
    pub agent_id: Option<String>,
    pub credential: Option<String>,
    pub user_token: Option<String>,
    pub user_profile: Option<DesktopUserProfile>,
    pub device_name: String,
    pub platform: String,
    pub socket_status: String,
    pub socket_error: Option<String>,
    pub always_allow_commands: bool,
    pub command_trust_mode: String,
    /// Lets Aloe move the mouse and type on this computer (computer.rs). Off unless the user turns
    /// it on, and switched back off by the corner failsafe.
    pub desktop_control_enabled: bool,
    /// Hold Left Ctrl + Left Alt to talk to Aloe (voice/). On unless the user turns it off; a
    /// config.json saved before this field existed reads as on, not as the struct's `false`.
    #[serde(default = "default_true")]
    pub voice_enabled: bool,
    /// The one conversation every push-to-talk turn joins. Minted here as a client id on first use;
    /// the backend creates the conversation under it and answers to it from then on.
    pub voice_conversation_id: Option<String>,
    /// How voice sounds and looks. Missing from older config.json files, which get the defaults.
    pub voice: VoicePrefs,
    pub run_on_startup: bool,
    pub start_minimized: bool,
    pub has_shown_tray_notification: bool,
    pub folders: Vec<GrantedFolder>,
    /// Skill id → the bundle hash whose scripts the user approved (skills.rs). Any other version of
    /// the bundle asks again before its first run.
    pub trusted_skill_bundles: HashMap<String, String>,
    pub recent_actions: Vec<RecentAction>,
    pub terminal_sessions: Vec<PersistedTerminalSession>,
    /// Files Aloe handed the user in chat (shared_files.rs), newest first. A chat card carries only
    /// the id; opening it looks the path up here.
    pub shared_files: Vec<SharedFile>,
    /// Timers, clocks and notes voice left on the screen (voice/widgets.rs), with where they sit.
    pub widgets: Vec<crate::voice::widgets::Widget>,
    /// The scratch folder of the conversation the current job belongs to (scratchpad.rs). Set only
    /// on the per-job copy `executor::dispatch_tool` checks paths against, never saved.
    #[serde(skip)]
    pub scratchpad_session: Option<std::path::PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SharedFile {
    pub id: String,
    pub path: String,
    pub shared_at: String,
}

fn default_true() -> bool {
    true
}

/// Push-to-talk preferences (Settings › Desktop app › Voice). The defaults suit someone who
/// can't see the screen well: everything spoken, with sound cues, and no need to hold keys.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct VoicePrefs {
    /// Read Aloe's replies and progress aloud. Questions and approvals are always spoken.
    pub read_aloud: bool,
    /// "slow", "normal" or "fast".
    pub pace: String,
    /// Short tones for listening, thinking, your turn, error.
    pub sound_cues: bool,
    /// 0–1.
    pub cue_volume: f32,
    /// A quick tap of the chord starts listening, and listening ends by itself when you stop.
    pub tap_to_talk: bool,
    /// After Aloe asks something, listen for the answer without a key press.
    pub follow_ups: bool,
    /// "s", "m", "l" or "xl".
    pub text_size: String,
    pub high_contrast: bool,
    /// "short" (6s), "long" (20s) or "until_dismissed".
    pub linger: String,
    /// Send the text selected when talking starts along with what was said (desk.rs).
    pub share_selection: bool,
    /// Send what is on the clipboard too. Off unless the user turns it on: passwords get copied.
    pub share_clipboard: bool,
    /// Experimental: a quick tap opens a spoken conversation (a full-duplex gpt-live session that
    /// Aloe's backend relays) instead of one push-to-talk question. Off by default; it bills per open
    /// minute and the audio passes through Aloe's servers (voice/duplex.rs).
    pub conversation_mode: bool,
    /// Conversation mode is being heard on headphones, so Aloe can be interrupted while it talks.
    /// Off, the microphone is muted while Aloe speaks, so it can't hear itself on the speakers.
    pub conversation_headphones: bool,
}

impl Default for VoicePrefs {
    fn default() -> Self {
        Self {
            read_aloud: true,
            pace: "normal".to_string(),
            sound_cues: true,
            cue_volume: 0.6,
            tap_to_talk: true,
            follow_ups: true,
            text_size: "l".to_string(),
            high_contrast: false,
            linger: "long".to_string(),
            share_selection: true,
            share_clipboard: false,
            conversation_mode: false,
            conversation_headphones: false,
        }
    }
}

impl VoicePrefs {
    /// Coerces anything unknown (a hand-edited config.json) back to a default.
    pub fn normalized(mut self) -> Self {
        let defaults = VoicePrefs::default();
        if !matches!(self.pace.as_str(), "slow" | "normal" | "fast") {
            self.pace = defaults.pace;
        }
        if !matches!(self.text_size.as_str(), "s" | "m" | "l" | "xl") {
            self.text_size = defaults.text_size;
        }
        if !matches!(self.linger.as_str(), "short" | "long" | "until_dismissed") {
            self.linger = defaults.linger;
        }
        self.cue_volume = if self.cue_volume.is_finite() { self.cue_volume.clamp(0.0, 1.0) } else { defaults.cue_volume };
        self
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedTerminalSession {
    pub session_id: String,
    pub command: String,
    pub cwd: String,
    pub started_at: String,
    pub status: String,
    pub exit_code: Option<i32>,
    /// Missing on sessions saved before Aloe Code listed them per conversation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentAction {
    pub job_id: String,
    pub kind: String,
    pub status: String,
    pub detail: String,
    pub timestamp: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingApproval {
    pub job_id: String,
    #[serde(skip)]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    pub job_kind: String,
    /// Conversation the job came from, carried through the approval queue so the command runs
    /// against the same folder scope it was validated against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub conversation_id: Option<String>,
    pub command: String,
    pub cwd: String,
    pub reason: String,
    pub requested_at: String,
    pub input: Value,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterResponse {
    pub agent_id: String,
    pub credential: String,
    pub user_token: Option<String>,
    pub user: Option<DesktopUserProfile>,
}

#[derive(Debug, Deserialize)]
pub struct ErrorResponse {
    pub error: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct JobList {
    pub jobs: Vec<AgentJob>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentJob {
    pub id: String,
    #[serde(default, rename = "expiresAt")]
    pub expires_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(rename = "type")]
    pub kind: String,
    pub input: Value,
    /// Set for jobs dispatched from a chat. Selects which per-conversation folder grants apply —
    /// `None` means device grants only. `default` keeps the HTTP drain path (which predates this
    /// field) deserializing.
    #[serde(default, rename = "conversationId")]
    pub conversation_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SocketJobMessage {
    #[serde(rename = "type")]
    pub kind: String,
    pub job: Option<AgentJob>,
}

/// Backend relaying a web/desktop-queue approval decision back down to this agent —
/// see `job_decision` in aloe-backend's agent_connections.ts.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobDecisionMessage {
    pub job_id: String,
    pub approved: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchMatch {
    pub path: String,
    pub match_type: String,
    pub line: Option<u32>,
    pub preview: Option<String>,
}
