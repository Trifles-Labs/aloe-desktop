//! The Aloe backend calls push-to-talk makes, as the signed-in user from this device.
//!
//! The OpenAI and Sarvam keys live on the backend. All this side ever holds is a one-minute key for
//! opening the transcription socket (`live_session`); speech is fetched through the backend too.

use std::time::Duration;

use reqwest::{Client, RequestBuilder, Response, StatusCode};
use serde_json::{json, Value};

use super::prompts::Choice;
use crate::models::AgentConfig;

/// The person is waiting in silence while this runs; past this, just ask them again.
const INTERPRET_TIMEOUT: Duration = Duration::from_millis(1_500);

/// What a backend that doesn't name its model is assumed to use — the same default as the
/// backend's VOICE_LIVE_MODEL. Only reached by a backend older than the field.
const DEFAULT_LIVE_MODEL: &str = "gpt-live-transcribe";

/// The realtime transcription model the backend minted the key for. The backend owns the name, so
/// swapping voice models is its env change and this side never carries a stale copy.
fn live_model(body: &Value) -> String {
    body.get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(DEFAULT_LIVE_MODEL)
        .to_string()
}

pub enum LiveSession {
    /// Straight to OpenAI's realtime socket, with the model the backend minted the key for.
    OpenAI { key: String, model: String },
    /// Through the backend, which holds the Sarvam key.
    Relay(String),
}

/// What the backend hands out for one conversation-mode session.
pub struct DuplexTicket {
    pub key: String,
    pub max_seconds: u64,
    pub idle_seconds: u64,
    pub usage: DuplexUsage,
}

/// How far along the limits are, for the usage ring around the orb: this month's conversation time
/// against the plan's allowance (seconds), and how much of the 5-hour and weekly allowances are used
/// (percent, 0 to 100). All zero when an older backend doesn't say.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct DuplexUsage {
    pub used_seconds: u64,
    pub allowance_seconds: u64,
    pub five_hour_percent: f32,
    pub weekly_percent: f32,
}

impl DuplexUsage {
    fn from_body(body: &Value) -> DuplexUsage {
        let count = |name: &str| body.get(name).and_then(Value::as_u64).unwrap_or(0);
        let percent = |name: &str| body.get(name).and_then(Value::as_f64).unwrap_or(0.0).clamp(0.0, 100.0) as f32;
        DuplexUsage {
            used_seconds: count("usedSeconds"),
            allowance_seconds: count("allowanceSeconds"),
            five_hour_percent: percent("fiveHourPercent"),
            weekly_percent: percent("weeklyPercent"),
        }
    }
}

#[derive(Clone)]
pub struct Backend {
    client: Client,
    api_url: String,
    user_token: String,
    /// The device credential. Sent as `X-Aloe-Agent` on chat turns, exactly as the main window's
    /// requests do (platform.tsx), so a voice turn can use this computer's local tools.
    credential: String,
}

impl Backend {
    /// `None` when the app isn't signed in and paired.
    pub fn from_config(client: Client, config: &AgentConfig) -> Option<Backend> {
        Some(Backend {
            client,
            api_url: config.api_url.trim_end_matches('/').to_string(),
            user_token: config.user_token.clone().filter(|t| !t.is_empty())?,
            credential: config.credential.clone().filter(|c| !c.is_empty())?,
        })
    }

    fn post(&self, path: &str) -> RequestBuilder {
        self.client.post(format!("{}{}", self.api_url, path)).bearer_auth(&self.user_token)
    }

    /// A second opinion on a spoken answer the word matcher couldn't settle (backend asks Jev).
    /// `None` on any failure or slow reply: the caller asks again, exactly as without it.
    pub async fn interpret_answer(&self, prompt: &str, heard: &str, options: Option<&[Choice]>) -> Option<Value> {
        let mut body = json!({ "prompt": prompt, "heard": heard });
        if let Some(options) = options {
            body["options"] = options.iter().map(|o| json!({ "label": o.label, "value": o.value })).collect();
        }
        let response = self
            .post("/api/voice/interpret-answer")
            .timeout(INTERPRET_TIMEOUT)
            .json(&body)
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        response.json().await.ok()
    }

    /// The key for one transcription socket: an ephemeral OpenAI key, or, when the backend uses
    /// Sarvam, a one-use ticket for the backend's own relay at `relay_url`.
    pub async fn live_session(&self) -> Result<LiveSession, String> {
        let response = self.post("/api/voice/live-session").timeout(Duration::from_secs(15)).send().await.map_err(network)?;
        let body: Value = ok_json(response, "Couldn't start listening").await?;
        let key = body.get("key").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "Couldn't start listening: no key in the reply.".to_string())?;
        Ok(match body.get("provider").and_then(Value::as_str) {
            Some("sarvam") => LiveSession::Relay(key),
            _ => LiveSession::OpenAI { key, model: live_model(&body) },
        })
    }

    /// The backend's push-to-talk relay socket, on the same host as the API.
    pub fn relay_url(&self) -> String {
        relay_url_for(&self.api_url)
    }

    /// A one-use ticket for a conversation-mode session (experimental), and how long it may run.
    /// The backend checks the plan's minutes, its budget and the credit limits before it mints one.
    pub async fn duplex_session(&self) -> Result<DuplexTicket, String> {
        let response = self.post("/api/voice/duplex-session").timeout(Duration::from_secs(15)).send().await.map_err(network)?;
        let body: Value = ok_json(response, "Couldn't start the conversation").await?;
        let key = body.get("key").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "Couldn't start the conversation: no key in the reply.".to_string())?;
        let seconds = |name: &str, fallback: u64| body.get(name).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(fallback);
        Ok(DuplexTicket { key, max_seconds: seconds("maxSeconds", 600), idle_seconds: seconds("idleSeconds", 25), usage: DuplexUsage::from_body(&body) })
    }

    /// The usage figures alone, to keep the ring current while a conversation is open. `None` on any
    /// failure: the ring just keeps what it has.
    pub async fn duplex_usage(&self) -> Option<DuplexUsage> {
        let response = self
            .client
            .get(format!("{}/api/voice/duplex-usage", self.api_url))
            .bearer_auth(&self.user_token)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        Some(DuplexUsage::from_body(&response.json().await.ok()?))
    }

    /// The backend's conversation-mode socket, on the same host as the API.
    pub fn duplex_url(&self) -> String {
        socket_url_for(&self.api_url, "/api/voice/duplex")
    }

    /// One sentence of Aloe's reply as 24 kHz mono PCM16, streamed. `pace` is "slow", "normal" or
    /// "fast"; a backend that doesn't know it yet ignores it.
    pub async fn speak(&self, text: &str, pace: &str) -> Result<Response, String> {
        let response = self.post("/api/voice/speak").timeout(Duration::from_secs(60)).json(&json!({ "text": text, "pace": pace })).send().await.map_err(network)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(error_of(response, "Couldn't speak the reply").await)
        }
    }

    /// Uploads one user attachment, returning the id to send with the next chat turn.
    pub async fn upload_attachment(&self, bytes: Vec<u8>, filename: &str, mime_type: &str) -> Result<String, String> {
        let part = reqwest::multipart::Part::bytes(bytes)
            .file_name(filename.to_string())
            .mime_str(mime_type)
            .map_err(|e| format!("Couldn't prepare the attachment: {e}"))?;
        let form = reqwest::multipart::Form::new().part("file", part);
        let response = self.post("/api/chat/attachments").multipart(form).send().await.map_err(network)?;
        let body: Value = ok_json(response, "Couldn't attach the screenshot").await?;
        body.get("id").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "Couldn't attach the screenshot: no id in the reply.".to_string())
    }

    /// Sends a chat turn. The caller reads the event stream off the response. `desk` is the
    /// snapshot of the computer taken when listening began (desk.rs); a backend that doesn't know
    /// it yet ignores it.
    pub async fn chat(&self, conversation_id: &str, message: &str, attachment_ids: &[String], desk: Option<&Value>) -> Result<Response, String> {
        let mut body = json!({ "message": message, "conversationId": conversation_id, "origin": "desktop_voice" });
        if !attachment_ids.is_empty() {
            body["attachmentIds"] = json!(attachment_ids);
        }
        if let Some(desk) = desk.filter(|desk| desk.as_object().is_some_and(|fields| !fields.is_empty())) {
            body["deviceContext"] = desk.clone();
        }
        let response = self
            .post("/api/chat")
            .header("X-Aloe-Agent", &self.credential)
            .json(&body)
            .send()
            .await
            .map_err(network)?;
        if response.status().is_success() {
            Ok(response)
        } else {
            Err(error_of(response, "Couldn't send that to Aloe").await)
        }
    }

    /// Answers an `ask_question` card the turn is waiting on.
    pub async fn answer_question(&self, id: &str, answer: &str) -> Result<(), String> {
        let response = self.post(&format!("/api/questions/{id}/answer")).json(&json!({ "answer": answer })).send().await.map_err(network)?;
        ok_json(response, "Couldn't send your answer").await.map(drop)
    }

    /// Declines an `ask_question` card, which the model reads as "the user cancelled".
    pub async fn cancel_question(&self, id: &str) -> Result<(), String> {
        let response = self.post(&format!("/api/questions/{id}/cancel")).send().await.map_err(network)?;
        ok_json(response, "Couldn't cancel the question").await.map(drop)
    }

    /// Approves or rejects a proposed email, calendar or GitHub action.
    pub async fn decide_approval(&self, id: &str, approve: bool) -> Result<(), String> {
        let decision = if approve { "approve" } else { "reject" };
        let response = self.post(&format!("/api/approvals/{id}/{decision}")).send().await.map_err(network)?;
        ok_json(response, "Couldn't record your decision").await.map(drop)
    }

    /// Stops a turn still running server-side, so the next voice turn isn't refused as busy. Turns
    /// are tracked by the conversation's database id, which the client id is resolved to first.
    pub async fn stop_turn(&self, conversation_id: &str) {
        let Ok(response) = self.client.get(format!("{}/api/conversations/{}", self.api_url, conversation_id)).bearer_auth(&self.user_token).send().await else {
            return;
        };
        let Ok(body) = response.json::<Value>().await else { return };
        let Some(id) = body.get("id").and_then(Value::as_str) else { return };
        let _ = self.post(&format!("/api/chat/{id}/stop")).send().await;
    }
}

/// `https://api…` + `/api/voice/live` → `wss://api…/api/voice/live`; plain http (local dev) gets plain ws.
fn socket_url_for(api_url: &str, path: &str) -> String {
    let socket_base = match api_url.split_once("://") {
        Some(("https", rest)) => format!("wss://{rest}"),
        Some((_, rest)) => format!("ws://{rest}"),
        None => format!("ws://{api_url}"),
    };
    format!("{socket_base}{path}")
}

fn relay_url_for(api_url: &str) -> String {
    socket_url_for(api_url, "/api/voice/live")
}

#[cfg(test)]
mod tests {
    use super::{relay_url_for, socket_url_for};

    #[test]
    fn relay_url_follows_the_api_scheme() {
        assert_eq!(relay_url_for("https://api.aloe.example"), "wss://api.aloe.example/api/voice/live");
        assert_eq!(relay_url_for("http://localhost:3000"), "ws://localhost:3000/api/voice/live");
    }

    #[test]
    fn the_conversation_socket_sits_beside_the_relay() {
        assert_eq!(socket_url_for("https://api.aloe.example", "/api/voice/duplex"), "wss://api.aloe.example/api/voice/duplex");
        assert_eq!(socket_url_for("http://localhost:8080", "/api/voice/duplex"), "ws://localhost:8080/api/voice/duplex");
    }
}

fn network(error: reqwest::Error) -> String {
    format!("Couldn't reach Aloe: {error}")
}

async fn ok_json(response: Response, failure: &str) -> Result<Value, String> {
    if !response.status().is_success() {
        return Err(error_of(response, failure).await);
    }
    response.json().await.map_err(|e| format!("{failure}: {e}"))
}

/// The backend's own message where it gave one; these are written for the user.
async fn error_of(response: Response, failure: &str) -> String {
    let status = response.status();
    let message = response.json::<Value>().await.ok().and_then(|body| body.get("error").and_then(Value::as_str).map(str::to_string));
    match (status, message) {
        (StatusCode::UNAUTHORIZED, _) => "Your Aloe session was not accepted. Sign out and sign in again.".to_string(),
        (StatusCode::NOT_FOUND, _) => "This Aloe server doesn't support voice yet.".to_string(),
        (_, Some(message)) => message,
        (status, None) => format!("{failure} ({status})."),
    }
}
