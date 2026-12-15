//! Experimental conversation mode: one spoken conversation instead of one push-to-talk question.
//!
//! A tap opens a full-duplex gpt-live session that the backend relays (lib/voice/live_duplex.ts):
//! the microphone streams up continuously and Live's voice streams back into the speaker, with
//! live transcripts for the overlay. Live handles turn-taking and being interrupted. It does not do
//! the work. When it needs help it says so (`delegation`), and that request goes through the same
//! chat turn as push-to-talk: the same conversation, screenshot, desk snapshot, local tools and
//! prompts (mod.rs `reply`). What the turn answers is handed back for Live to say.
//!
//! Where it differs from push-to-talk, on purpose:
//! - Approvals and questions are still read by the local speaker and answered by hand
//!   (mod.rs `ask`): Live paraphrases what it is given, and a yes must be to the exact words. Live
//!   hears nothing while one is open (`PROMPTING`).
//! - Without headphones the microphone is replaced by silence while Aloe is speaking (and a moment
//!   after), because there is no echo cancellation: Live would hear itself. That costs interrupting
//!   it; headphones (Settings › Voice) turn it back on.
//! - It bills for every open minute, so the backend closes it after a quiet spell, and a tap, Esc
//!   or a push-to-talk hold ends it at once.
//!
//! Wire protocol: see lib/voice/live_duplex.ts. Audio is 24 kHz s16le mono both ways.

use std::{
    collections::VecDeque,
    fmt::Display,
    sync::{atomic::{AtomicBool, Ordering}, Arc, Mutex},
    time::Duration,
};

use futures_util::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use serde_json::{json, Value};
use tauri::{async_runtime::JoinHandle, AppHandle};
use tokio::{
    net::TcpStream,
    sync::{
        mpsc::{unbounded_channel, UnboundedSender},
        oneshot,
    },
    time::Instant,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::HeaderValue, Message},
    MaybeTlsStream, WebSocketStream,
};

use super::{
    audio::{read_level, Capture, Earcon, Pcm16Decoder},
    backend::{Backend, DuplexTicket, DuplexUsage},
    overlay::{self, Phase, View},
    realtime::{APPEND_SAMPLES, CONNECT_TIMEOUT},
    speaker::Speaker,
    Command, GENERATION, PROMPTING,
};
use crate::config::debug_log;

const SEND_TIMEOUT: Duration = Duration::from_secs(10);
/// How long after the last spoken word a request waits for its transcript to stop growing.
const SETTLE: Duration = Duration::from_millis(350);
/// A request is never held longer than this for its transcript.
const SETTLE_MAX: Duration = Duration::from_millis(1_500);
/// Live's own speaker audio keeps arriving at the microphone for a moment after the last sample.
const ECHO_TAIL: Duration = Duration::from_millis(500);

/// A conversation is open. Read by the end_voice_conversation job, which runs on another task.
static OPEN: AtomicBool = AtomicBool::new(false);
/// Aloe asked to close the conversation (it was told to go away): done once its goodbye has been said.
static END_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Marks a conversation open for as long as it lives, even if its task is aborted.
struct Open;

impl Open {
    fn new() -> Open {
        OPEN.store(true, Ordering::SeqCst);
        END_REQUESTED.store(false, Ordering::SeqCst);
        Open
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        OPEN.store(false, Ordering::SeqCst);
        END_REQUESTED.store(false, Ordering::SeqCst);
    }
}

/// Asks the open conversation to close after the current answer has been spoken. False if none is open.
pub(super) fn request_end() -> bool {
    if !OPEN.load(Ordering::SeqCst) {
        return false;
    }
    END_REQUESTED.store(true, Ordering::SeqCst);
    true
}

/// How long a conversation may sit quiet before Aloe hangs up the paid Live connection and sleeps.
/// The orb stays up and the microphone stays open (that costs nothing); speaking wakes it again.
const SLEEP_AFTER: Duration = Duration::from_secs(8);
/// A connection that was only a noise lets go this much sooner than a real conversation would.
/// Must stay shorter than SLEEP_AFTER (the difference is how long the last-activity clock is wound back).
const FALSE_WAKE_GRACE: Duration = Duration::from_secs(4);
const _: () = assert!(FALSE_WAKE_GRACE.as_secs() < SLEEP_AFTER.as_secs());
/// Just after going to sleep the speaker's own tail is still in the room; nothing wakes it yet.
const WAKE_COOLDOWN: Duration = Duration::from_millis(1_500);
/// How much of the microphone is kept while asleep and sent on waking, so the first words aren't lost
/// to the second or so it takes to reconnect.
const PREROLL_SAMPLES: usize = 36_000;

type Link = WebSocketStream<MaybeTlsStream<TcpStream>>;
type Sink = SplitSink<Link, Message>;
type Stream = SplitStream<Link>;

/// Connects to the backend's conversation socket with a fresh one-use ticket.
async fn open_link(backend: &Backend, ticket: &DuplexTicket) -> Result<(Sink, Stream), String> {
    let mut request = backend.duplex_url().into_client_request().map_err(|e| e.to_string())?;
    request.headers_mut().insert("Authorization", HeaderValue::from_str(&format!("Bearer {}", ticket.key)).map_err(|e| e.to_string())?);
    let (socket, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect_async(request))
        .await
        .map_err(|_| "Timed out starting the conversation.".to_string())?
        .map_err(|e| format!("Couldn't start the conversation: {e}"))?;
    debug_log("voice", "duplex_open", format!("max={}s idle={}s", ticket.max_seconds, ticket.idle_seconds));
    Ok(socket.split())
}

/// The next frame from the backend, or never while asleep (there is no connection to hear from).
async fn next_message(stream: &mut Option<Stream>) -> Option<Result<Message, tokio_tungstenite::tungstenite::Error>> {
    match stream {
        Some(stream) => stream.next().await,
        None => std::future::pending().await,
    }
}

/// Sends an event, or quietly nothing while asleep.
async fn send_json(sink: &mut Option<Sink>, event: Value) -> Result<(), String> {
    match sink {
        Some(sink) => put(sink, event).await,
        None => Ok(()),
    }
}

/// Microphone samples as binary frames of about 100 ms, the way the backend takes them.
async fn send_audio(sink: &mut Sink, samples: &[i16]) -> Result<(), String> {
    for frame in samples.chunks(APPEND_SAMPLES) {
        let bytes: Vec<u8> = frame.iter().flat_map(|sample| sample.to_le_bytes()).collect();
        put_frame(sink, Message::Binary(bytes.into())).await?;
    }
    Ok(())
}

/// Tells the backend the session is over, so it books it, and closes the socket. Never fails: it is
/// only ever cleaning up.
async fn hang_up(sink: &mut Sink) {
    let _ = put(sink, json!({ "type": "end" })).await;
    let _ = tokio::time::timeout(Duration::from_secs(1), sink.send(Message::Close(None))).await;
}

/// Hears whether someone has started talking in a stream of microphone chunks, for waking a sleeping
/// conversation. Energy only: it knows loud from quiet in this room, not speech from a door slamming,
/// and a wrong guess costs one short connection.
struct SpeechGate {
    /// The room's quiet level: follows it down at once, and up only slowly, so speech doesn't raise it.
    floor: f32,
    /// Milliseconds of recent loudness, falling back faster than it builds.
    loud_ms: f32,
}

impl SpeechGate {
    fn new() -> SpeechGate {
        SpeechGate { floor: 0.003, loud_ms: 0.0 }
    }

    fn reset(&mut self) {
        self.loud_ms = 0.0;
    }

    /// Feeds one chunk of 24 kHz samples; true once about 150 ms of speech has been heard.
    fn hears(&mut self, chunk: &[i16]) -> bool {
        if chunk.is_empty() {
            return false;
        }
        let ms = chunk.len() as f32 / 24.0;
        let energy: f32 = chunk.iter().map(|&sample| (f32::from(sample) / 32_768.0).powi(2)).sum::<f32>() / chunk.len() as f32;
        let rms = energy.sqrt();
        if rms < self.floor {
            self.floor = rms.max(0.0005);
        } else {
            self.floor += (rms - self.floor) * (ms / 20_000.0).min(1.0);
        }
        let loud = rms > (self.floor * 3.0).max(0.012);
        self.loud_ms = if loud { self.loud_ms + ms } else { (self.loud_ms - ms * 2.0).max(0.0) };
        self.loud_ms >= 150.0
    }
}

/// A running conversation, owned by the session in mod.rs.
pub(super) struct Handle {
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
    speaker: Speaker,
}

impl Handle {
    /// Asks the session to hang up and tidy away. It is aborted outright if it hasn't within a few seconds.
    pub(super) fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        let (task, speaker) = (self.task, self.speaker);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_secs(4)).await;
            task.abort();
            // An aborted session never reaches its own tidying.
            speaker.keep_open(false);
        });
    }
}

pub(super) fn start(app: &AppHandle, speaker: &Speaker, generation: u64, backend: Backend) -> Handle {
    let (stop_tx, stop_rx) = oneshot::channel();
    let task = tauri::async_runtime::spawn(run(app.clone(), speaker.clone(), generation, backend, stop_rx));
    Handle { stop: Some(stop_tx), task, speaker: speaker.clone() }
}

async fn run(app: AppHandle, speaker: Speaker, generation: u64, backend: Backend, stop: oneshot::Receiver<()>) {
    if let Err(message) = conversation(&app, &speaker, generation, &backend, stop).await {
        speaker.keep_open(false);
        super::fail(&app, &speaker, generation, message);
    }
    super::send(Command::DuplexEnded(generation));
}

/// A request for help from Live, waiting for what was said to finish arriving.
struct Waiting {
    id: String,
    since: Instant,
    /// Taken when the request came, like push-to-talk takes them when listening begins.
    screen: Option<JoinHandle<Option<Vec<u8>>>>,
    desk: Option<JoinHandle<Value>>,
}

/// The chat turn working on a request.
struct Running {
    id: String,
    task: JoinHandle<()>,
    finished: Arc<AtomicBool>,
    conversation: Arc<Mutex<Option<String>>>,
}

struct Done {
    id: String,
    outcome: Result<(String, bool), String>,
}

/// Drops a turn that is no longer wanted, and stops it on the backend so the next one isn't refused as busy.
fn cancel(turn: Running, backend: &Backend) {
    turn.task.abort();
    if turn.finished.load(Ordering::SeqCst) {
        return;
    }
    let conversation = turn.conversation.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    if let Some(conversation) = conversation {
        let backend = backend.clone();
        tauri::async_runtime::spawn(async move { backend.stop_turn(&conversation).await });
    }
}

/// What the usage ring around the orb shows: whichever limit is closest to running out, so the ring
/// always answers "how close am I to being stopped?". Three candidates: this month's conversation
/// minutes (which grow live while the paid connection is open), and the 5-hour and weekly allowances
/// (refreshed from the backend).
struct Ring {
    /// Conversation seconds used this month, not counting the connection that is open right now.
    used_base: f32,
    allowance: f32,
    five_hour: f32,
    weekly: f32,
}

type Figure = (f32, &'static str);

impl Ring {
    fn new(usage: DuplexUsage) -> Ring {
        let mut ring = Ring { used_base: 0.0, allowance: 0.0, five_hour: 0.0, weekly: 0.0 };
        ring.merge(usage, false);
        ring
    }

    /// Takes fresh figures. While the connection is open the backend's conversation count lacks the
    /// session in progress (it is recorded when the session closes), so it is only taken while asleep,
    /// and never allowed to go backwards.
    fn merge(&mut self, usage: DuplexUsage, awake: bool) {
        if !awake {
            self.used_base = self.used_base.max(usage.used_seconds as f32);
        }
        self.allowance = usage.allowance_seconds as f32;
        self.five_hour = usage.five_hour_percent / 100.0;
        self.weekly = usage.weekly_percent / 100.0;
    }

    /// The closest limit as a 0 to 1 fill and its name, or `None` when the backend sent nothing at
    /// all (an older backend). `awake_since` is when the paid connection last opened, if it is open.
    fn figure(&self, awake_since: Option<Instant>) -> Option<Figure> {
        if self.allowance <= 0.0 && self.five_hour <= 0.0 && self.weekly <= 0.0 {
            return None;
        }
        let used = self.used_base + awake_since.map_or(0.0, |since| since.elapsed().as_secs_f32());
        let conversation = if self.allowance > 0.0 { used / self.allowance } else { 0.0 };
        let mut best: Figure = (conversation, "conversation");
        for candidate in [(self.five_hour, "five_hour"), (self.weekly, "weekly")] {
            if candidate.0 > best.0 {
                best = candidate;
            }
        }
        Some((best.0.clamp(0.0, 1.0), best.1))
    }
}

/// What changes on screen: the fill in half-percent steps, and which limit it is.
fn figure_key(figure: Option<Figure>) -> Option<(i32, &'static str)> {
    figure.map(|(fill, kind)| ((fill * 200.0).round() as i32, kind))
}

/// Aborts a background task when the conversation ends, however it ends.
struct AbortOnDrop(tauri::async_runtime::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// How often the ring's 5-hour and weekly figures are re-read while a conversation is up.
const USAGE_REFRESH: Duration = Duration::from_secs(60);

async fn conversation(app: &AppHandle, speaker: &Speaker, generation: u64, backend: &Backend, mut stop: oneshot::Receiver<()>) -> Result<(), String> {
    super::place_overlay(app).await;
    let ticket = backend.duplex_session().await?;
    if generation != GENERATION.load(Ordering::SeqCst) {
        return Ok(());
    }
    let prefs = super::prefs(app);
    let headphones = prefs.conversation_headphones;
    let _open = Open::new();

    speaker.tone(Earcon::Listening);
    let (chunks, mut audio) = unbounded_channel::<Vec<i16>>();
    let capture = tauri::async_runtime::spawn_blocking(move || Capture::start(chunks, None))
        .await
        .map_err(|e| e.to_string())??;
    // The usage ring: the limit closest to running out (see Ring). Conversation time counts the time
    // this session has been awake, since only an open connection bills.
    let mut ring = Ring::new(ticket.usage);
    let mut awake_since: Option<Instant> = Some(Instant::now());
    let mut shown = ring.figure(awake_since);
    super::update(app, generation, |view| {
        *view = View {
            phase: Phase::Listening,
            status: Some("Connecting…".to_string()),
            compact: true,
            usage: shown.map(|figure| figure.0),
            usage_kind: shown.map(|figure| figure.1),
            ..View::default()
        };
    });
    // The 5-hour and weekly figures move as Aloe works, so they are re-read now and then. The reader
    // only leaves its latest answer here; the loop below picks it up.
    let fresh_usage: Arc<Mutex<Option<DuplexUsage>>> = Arc::new(Mutex::new(None));
    let _usage_reader = AbortOnDrop({
        let (backend, fresh) = (backend.clone(), fresh_usage.clone());
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(USAGE_REFRESH).await;
                if let Some(usage) = backend.duplex_usage().await {
                    *fresh.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(usage);
                }
            }
        })
    });
    let meter = {
        let (app, level) = (app.clone(), capture.meter());
        tauri::async_runtime::spawn(async move {
            loop {
                overlay::level(&app, read_level(&level));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };

    // Live streams digital silence while it has nothing to say; play_live drops it, and the device
    // stays open between turns so the next sentence isn't clipped by it reopening.
    speaker.keep_open(true);
    let (first_sink, first_stream) = match open_link(backend, &ticket).await {
        Ok(link) => link,
        Err(error) => {
            meter.abort();
            return Err(error);
        }
    };
    let mut sink: Option<Sink> = Some(first_sink);
    let mut stream: Option<Stream> = Some(first_stream);
    debug_log("voice", "duplex_start", format!("headphones={headphones} sleeps_after={}s", SLEEP_AFTER.as_secs()));

    let mut decoder = Pcm16Decoder::default();
    let mut samples: Vec<f32> = Vec::new();
    let mut pending: Vec<i16> = Vec::with_capacity(APPEND_SAMPLES * 2);
    // What they have said this turn, and what Live has said back. A new utterance after Live spoke starts both over.
    let mut heard = String::new();
    let mut assistant = String::new();
    let mut heard_closed = false;
    // Just the sentence being said now (a pause of UTTERANCE_GAP starts a new one), for "go away".
    let mut utterance = String::new();
    let mut last_user_delta = Instant::now();
    // The panel shows the chat turn's own text once there is one, rather than Live's paraphrase of it.
    let mut chat_shown = false;
    let mut echo_until = Instant::now();
    let mut muted_for_prompt = false;
    let mut waiting: Option<Waiting> = None;
    let mut current: Option<Running> = None;
    let (done_tx, mut done_rx) = unbounded_channel::<Done>();
    let mut closed_reason: Option<String> = None;
    // Aloe asked to close the conversation: when, whether its goodbye has started, and since when it has been quiet.
    let mut ending: Option<(Instant, bool, Option<Instant>)> = None;
    // Asleep: the Live connection is closed (it bills only while open), but the orb, the microphone and
    // the chat conversation carry on, and the first speech wakes it.
    let mut slept_at = Instant::now();
    let mut last_activity = Instant::now();
    let mut gate = SpeechGate::new();
    let mut preroll: VecDeque<Vec<i16>> = VecDeque::new();
    let mut preroll_samples = 0usize;
    macro_rules! fall_asleep {
        ($why:expr) => {{
            debug_log("voice", "duplex_sleep", $why);
            if let Some(mut link) = sink.take() {
                hang_up(&mut link).await;
            }
            stream = None;
            slept_at = Instant::now();
            if let Some(since) = awake_since.take() {
                ring.used_base += since.elapsed().as_secs_f32();
            }
            muted_for_prompt = false;
            preroll.clear();
            preroll_samples = 0;
            gate.reset();
            super::update(app, generation, |view| view.asleep = true);
        }};
    }
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let result: Result<(), String> = loop {
        tokio::select! {
            biased;
            _ = &mut stop => break Ok(()),
            chunk = audio.recv() => {
                let Some(chunk) = chunk else { break Err("The microphone stopped.".to_string()) };
                let prompting = PROMPTING.load(Ordering::SeqCst) > 0;
                if sink.is_none() {
                    // Asleep. Keep the last second or so, and listen for someone starting to talk.
                    preroll_samples += chunk.len();
                    preroll.push_back(chunk.clone());
                    while preroll_samples > PREROLL_SAMPLES {
                        match preroll.pop_front() {
                            Some(old) => preroll_samples -= old.len(),
                            None => break,
                        }
                    }
                    if prompting || !gate.hears(&chunk) || Instant::now() < slept_at + WAKE_COOLDOWN {
                        continue;
                    }
                    debug_log("voice", "duplex_wake", "speech heard");
                    super::update(app, generation, |view| {
                        view.asleep = false;
                        view.status = Some("Listening".to_string());
                    });
                    let woken = match backend.duplex_session().await {
                        Ok(ticket) => {
                            // The backend's count may not include the session that just closed yet, so never go back.
                            ring.merge(ticket.usage, false);
                            open_link(backend, &ticket).await
                        }
                        Err(error) => Err(error),
                    };
                    let (mut new_sink, new_stream) = match woken {
                        Ok(link) => link,
                        Err(error) => break Err(error),
                    };
                    // What was said while it connected goes first, so the start of the sentence isn't lost.
                    let backlog: Vec<i16> = preroll.drain(..).flatten().collect();
                    preroll_samples = 0;
                    if let Err(error) = send_audio(&mut new_sink, &backlog).await {
                        break Err(error);
                    }
                    sink = Some(new_sink);
                    stream = Some(new_stream);
                    awake_since = Some(Instant::now());
                    gate.reset();
                    pending.clear();
                    muted_for_prompt = false;
                    // A wake that turns out to be a noise lets go after FALSE_WAKE_GRACE; real talk resets this.
                    last_activity = Instant::now().checked_sub(SLEEP_AFTER - FALSE_WAKE_GRACE).unwrap_or_else(Instant::now);
                    continue;
                }
                if speaker.live_speaking() {
                    echo_until = Instant::now() + ECHO_TAIL;
                }
                if prompting {
                    // Whatever is said now answers the prompt; Live hears nothing of it.
                    pending.clear();
                    continue;
                }
                if !headphones && Instant::now() < echo_until {
                    // Silence of the same length keeps Live's clock running without letting it hear itself.
                    pending.extend(std::iter::repeat(0i16).take(chunk.len()));
                } else {
                    pending.extend(chunk);
                }
                if pending.len() >= APPEND_SAMPLES {
                    let frame: Vec<i16> = pending.drain(..).collect();
                    if let Some(link) = sink.as_mut() {
                        if let Err(error) = send_audio(link, &frame).await {
                            break Err(error);
                        }
                    }
                }
            },
            message = next_message(&mut stream) => {
                let raw = match message {
                    Some(Ok(Message::Text(raw))) => raw,
                    Some(Ok(Message::Binary(bytes))) => {
                        samples.clear();
                        decoder.push(&bytes, &mut samples);
                        speaker.play_live(&samples).await;
                        continue;
                    }
                    // The connection went (the backend closed it, or the network did): sleep, and the next
                    // thing said opens a new one. Only a failure to open that one ends the conversation.
                    Some(Ok(Message::Close(_))) | None => {
                        fall_asleep!("connection closed");
                        continue;
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(error)) => {
                        fall_asleep!(format!("connection error: {error}"));
                        continue;
                    }
                };
                let Ok(event) = serde_json::from_str::<Value>(raw.as_str()) else { continue };
                let delta = event.get("delta").and_then(Value::as_str).unwrap_or_default().to_string();
                match event.get("type").and_then(Value::as_str).unwrap_or_default() {
                    "ready" => {
                        super::update(app, generation, |view| view.status = Some("Listening".to_string()));
                    }
                    "user_transcript" => {
                        if delta.is_empty() {
                            continue;
                        }
                        let now = Instant::now();
                        let gap = now.duration_since(last_user_delta);
                        // A new thought after a quiet spell, with nothing being worked on, starts the request
                        // over. Live saying "mm-hm" in the middle of a sentence must not: that used to drop
                        // everything said before it, and the backend got "is this" for "what is this".
                        if gap > STALE_REQUEST && waiting.is_none() && current.is_none() {
                            heard.clear();
                        }
                        if gap > UTTERANCE_GAP {
                            utterance.clear();
                        }
                        let fresh = heard_closed;
                        if fresh {
                            debug_log("voice", "duplex_exchange", format!("they said {heard:?}; Live said {assistant:?}"));
                            assistant.clear();
                            heard_closed = false;
                            chat_shown = false;
                        }
                        heard.push_str(&delta);
                        utterance.push_str(&delta);
                        last_user_delta = now;
                        last_activity = now;
                        if headphones && speaker.live_speaking() {
                            // Talking over Aloe: it stops, as a person would.
                            speaker.cut_audio();
                        }
                        let said = heard.clone();
                        super::update(app, generation, |view| {
                            view.phase = Phase::Listening;
                            view.transcript = said;
                            view.status = None;
                            if fresh {
                                view.reply.clear();
                            }
                        });
                    }
                    "assistant_transcript" => {
                        if delta.is_empty() {
                            continue;
                        }
                        heard_closed = true;
                        last_activity = Instant::now();
                        assistant.push_str(&delta);
                        // While the backend is working, Live's "one moment" isn't the answer to show.
                        if !chat_shown && waiting.is_none() && current.is_none() {
                            let spoken = assistant.clone();
                            super::update(app, generation, |view| {
                                view.phase = Phase::Speaking;
                                view.reply = spoken;
                                view.status = None;
                            });
                        }
                    }
                    "delegation" => {
                        let id = event.get("id").and_then(Value::as_str).unwrap_or_default().to_string();
                        if id.is_empty() {
                            continue;
                        }
                        last_activity = Instant::now();
                        debug_log("voice", "duplex_delegation", format!("id={id} heard so far={heard:?}"));
                        // A newer request replaces whatever was being worked on, as speaking over Aloe does in push-to-talk.
                        if let Some(old) = current.take() {
                            let old_id = old.id.clone();
                            cancel(old, backend);
                            let _ = send_json(&mut sink, json!({ "type": "delegation_done", "delegationId": old_id })).await;
                        }
                        if let Some(old) = waiting.take() {
                            abort_waiting(old);
                        }
                        let screen = Some({
                            let app = app.clone();
                            tauri::async_runtime::spawn(async move { super::capture_screen(&app).await })
                        });
                        let desk = Some(tauri::async_runtime::spawn(crate::desk::snapshot(prefs.share_selection, prefs.share_clipboard)));
                        waiting = Some(Waiting { id, since: Instant::now(), screen, desk });
                        super::update(app, generation, |view| {
                            view.phase = Phase::Thinking;
                            view.status = Some("Working on it…".to_string());
                        });
                    }
                    "warning" => {
                        debug_log("voice", "duplex_warning", event.get("message").and_then(Value::as_str).unwrap_or_default());
                    }
                    "state" => {
                        debug_log("voice", "duplex_state", event.get("state").and_then(Value::as_str).unwrap_or_default());
                    }
                    "closed" => {
                        // Quiet too long, or out of time on this connection: sleep rather than end, so a
                        // conversation outlives any one connection.
                        let reason = event.get("reason").and_then(Value::as_str).unwrap_or("closed").to_string();
                        fall_asleep!(format!("backend closed it ({reason})"));
                        continue;
                    }
                    "error" => {
                        let message = event.get("message").and_then(Value::as_str).unwrap_or("The conversation failed.");
                        break Err(message.to_string());
                    }
                    _ => {}
                }
            },
            Some(done) = done_rx.recv() => {
                if !current.as_ref().is_some_and(|turn| turn.id == done.id) {
                    // Answer to a request that has since been replaced.
                    continue;
                }
                current = None;
                let (text, _asked) = match done.outcome {
                    Ok(answer) => answer,
                    Err(error) => {
                        debug_log("voice", "duplex_turn_error", &error);
                        (format!("I couldn't do that. {error}"), false)
                    }
                };
                chat_shown = true;
                last_activity = Instant::now();
                if END_REQUESTED.swap(false, Ordering::SeqCst) && ending.is_none() {
                    ending = Some((Instant::now(), false, None));
                }
                debug_log("voice", "duplex_answer", format!("id={} commentary={text:?}", done.id));
                super::update(app, generation, |view| {
                    view.phase = Phase::Listening;
                    view.status = None;
                });
                if let Err(error) = send_json(&mut sink, json!({ "type": "commentary", "delegationId": done.id, "text": text })).await {
                    break Err(error);
                }
            },
            _ = ticker.tick() => {
                let prompting = PROMPTING.load(Ordering::SeqCst) > 0;
                // The usage ring: take the backend's latest 5-hour and weekly figures, and let the
                // conversation time creep up while the connection is open. Pushed when it visibly moves.
                if let Some(latest) = fresh_usage.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                    ring.merge(latest, awake_since.is_some());
                }
                let figure = ring.figure(awake_since);
                if figure_key(figure) != figure_key(shown) {
                    shown = figure;
                    super::update(app, generation, |view| {
                        view.usage = figure.map(|f| f.0);
                        view.usage_kind = figure.map(|f| f.1);
                    });
                }
                // Quiet for a while with nothing in flight: hang up the paid connection and sleep.
                if speaker.live_speaking() {
                    last_activity = Instant::now();
                }
                if sink.is_some() && waiting.is_none() && current.is_none() && ending.is_none() && !prompting && Instant::now() >= last_activity + SLEEP_AFTER {
                    fall_asleep!("quiet for a while");
                    continue;
                }
                // "Go away", once they have finished saying it (so "go away from this file…" isn't cut short).
                if !utterance.is_empty() && Instant::now() >= last_user_delta + DISMISS_SETTLE && is_dismissal(&utterance) {
                    closed_reason = Some("dismissed".to_string());
                    break Ok(());
                }
                // Aloe was told to go away: let its goodbye be said, then close. Not forever if Live never speaks.
                if let Some((since, spoke, quiet_since)) = ending.as_mut() {
                    let now = Instant::now();
                    if speaker.live_speaking() {
                        *spoke = true;
                        *quiet_since = None;
                    } else if quiet_since.is_none() {
                        *quiet_since = Some(now);
                    }
                    let goodbye_done = *spoke && quiet_since.is_some_and(|quiet| now >= quiet + GOODBYE_TAIL);
                    if goodbye_done || now >= *since + GOODBYE_MAX {
                        closed_reason = Some("dismissed".to_string());
                        break Ok(());
                    }
                }
                // The orb shows what is happening now: working, Aloe talking, or just listening. The chat
                // turn sets phases of its own as its text streams in; this is what is true to the ear.
                if !prompting {
                    let wanted = if waiting.is_some() || current.is_some() {
                        Phase::Thinking
                    } else if speaker.live_speaking() {
                        Phase::Speaking
                    } else {
                        Phase::Listening
                    };
                    if overlay::current().phase != wanted {
                        super::update(app, generation, |view| {
                            view.phase = wanted;
                            if wanted != Phase::Thinking {
                                view.status = None;
                            }
                        });
                    }
                }
                if prompting != muted_for_prompt {
                    muted_for_prompt = prompting;
                    if let Err(error) = send_json(&mut sink, json!({ "type": "mute", "on": prompting })).await {
                        break Err(error);
                    }
                }
                let ready = waiting.as_ref().is_some_and(|request| {
                    let now = Instant::now();
                    now >= request.since + Duration::from_millis(250) && (now >= last_user_delta + SETTLE || now >= request.since + SETTLE_MAX)
                });
                if !ready {
                    continue;
                }
                let request = waiting.take().expect("checked above");
                // Taken whole: the next request starts from what is said after this one.
                let said = std::mem::take(&mut heard).trim().to_string();
                debug_log("voice", "duplex_turn", format!("id={} request={said:?}", request.id));
                if said.is_empty() {
                    abort_waiting_handles(request.screen, request.desk);
                    let text = "I didn't catch what they asked. Ask them to say it again.";
                    if let Err(error) = send_json(&mut sink, json!({ "type": "commentary", "delegationId": request.id, "text": text })).await {
                        break Err(error);
                    }
                    continue;
                }
                super::update(app, generation, |view| {
                    view.phase = Phase::Thinking;
                    view.transcript = said.clone();
                });
                let finished = Arc::new(AtomicBool::new(false));
                let conversation = Arc::new(Mutex::new(None));
                let task = tauri::async_runtime::spawn(run_turn(TurnArgs {
                    app: app.clone(),
                    speaker: speaker.clone(),
                    generation,
                    backend: backend.clone(),
                    said,
                    screen: request.screen,
                    desk: request.desk,
                    finished: finished.clone(),
                    conversation: conversation.clone(),
                    id: request.id.clone(),
                    done: done_tx.clone(),
                }));
                current = Some(Running { id: request.id, task, finished, conversation });
            },
        }
    };

    // Tidy away, whichever way it ended.
    speaker.keep_open(false);
    meter.abort();
    capture.stop();
    if let Some(turn) = current.take() {
        cancel(turn, backend);
    }
    if let Some(request) = waiting.take() {
        abort_waiting(request);
    }
    if let Some(mut link) = sink.take() {
        hang_up(&mut link).await;
    }
    super::overlay::level(app, 0.0);
    debug_log("voice", "duplex_close", format!("reason={closed_reason:?} result={result:?}"));

    result?;
    // It ended on its own (told to go away, quiet for too long, or out of time). Someone who tapped
    // or pressed Esc is gone from here: their generation has moved on, and this does nothing.
    if generation == GENERATION.load(Ordering::SeqCst) {
        // Whatever Live was still saying stops with the orb.
        speaker.cut_audio();
        match closed_reason.as_deref() {
            Some("limit") => speaker.say_always("That's all the conversation time for now. Tap to start again."),
            _ => speaker.tone(Earcon::Stopped),
        }
    }
    // The orb goes away; there is nothing to read once a conversation is over.
    super::update(app, generation, |view| *view = View::default());
    Ok(())
}

/// How long Aloe must have been quiet after its goodbye before the conversation closes.
const GOODBYE_TAIL: Duration = Duration::from_millis(900);
/// The longest a requested close waits for a goodbye that never comes.
const GOODBYE_MAX: Duration = Duration::from_secs(10);
/// How long after their last word a request to go away is acted on.
const DISMISS_SETTLE: Duration = Duration::from_millis(700);
/// Words said this long after the last are a new sentence, for telling whether it was only "go away".
const UTTERANCE_GAP: Duration = Duration::from_millis(1_500);
/// A request left untouched this long, with nothing being worked on, is small talk, not the start of one.
const STALE_REQUEST: Duration = Duration::from_secs(8);

/// Words around a request to dismiss Aloe that don't change what it means.
const DISMISS_FILLER: &[&str] = &["ok", "okay", "alright", "so", "please", "now", "aloe", "hey", "thanks", "thank", "you"];

/// What they said was only a request for Aloe to go away: "go away", "that's all", "goodbye", "stop
/// listening", with or without "okay", "please", "thanks". Anything longer is a request about
/// something else that happens to start the same way.
fn is_dismissal(said: &str) -> bool {
    const PHRASES: &[&str] = &[
        "go away", "goodbye", "good bye", "bye", "bye bye", "thats all", "that is all", "that will be all", "stop listening",
        "dismiss", "dismiss yourself", "end conversation", "end the conversation", "stop the conversation", "go to sleep",
        "you can go", "you can go away", "you can leave", "we are done", "were done", "go away now",
    ];
    let text: String = said.to_lowercase().chars().filter(|c| c.is_alphanumeric() || c.is_whitespace()).collect();
    // "Thank you" is one filler word: left as two, its "you" would pass for the start of "you can go".
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ").replace("thank you", "thanks");
    let mut words: Vec<&str> = text.split_whitespace().collect();
    // "Thank you" / "thanks" on either side; "you" is only filler there, so "you can go" keeps its own.
    while words.first().is_some_and(|w| DISMISS_FILLER.contains(w) && *w != "you") {
        words.remove(0);
    }
    while words.last().is_some_and(|w| DISMISS_FILLER.contains(w)) && words.len() > 1 {
        words.pop();
    }
    let core = words.join(" ");
    PHRASES.contains(&core.as_str())
}

#[cfg(test)]
mod tests {
    use super::{is_dismissal, figure_key, DuplexUsage, Ring, SpeechGate};

    fn usage(used: u64, allowance: u64, five_hour: f32, weekly: f32) -> DuplexUsage {
        DuplexUsage { used_seconds: used, allowance_seconds: allowance, five_hour_percent: five_hour, weekly_percent: weekly }
    }

    #[test]
    fn the_ring_shows_whichever_limit_is_closest() {
        // 6 of 30 minutes this month (20%), 5-hour at 70%, weekly at 40%: the 5-hour limit is closest.
        let ring = Ring::new(usage(360, 1800, 70.0, 40.0));
        let (fill, kind) = ring.figure(None).expect("a figure");
        assert_eq!(kind, "five_hour");
        assert!((fill - 0.7).abs() < 1e-4);
        // The weekly limit takes over once it is further along.
        let ring = Ring::new(usage(360, 1800, 70.0, 91.5));
        assert_eq!(ring.figure(None).map(|f| f.1), Some("weekly"));
        // And conversation minutes when those are.
        let ring = Ring::new(usage(1500, 1800, 10.0, 20.0));
        let (fill, kind) = ring.figure(None).expect("a figure");
        assert_eq!(kind, "conversation");
        assert!((fill - 1500.0 / 1800.0).abs() < 1e-4);
    }

    #[test]
    fn the_ring_is_empty_for_a_backend_that_sends_nothing_and_never_overfills() {
        assert!(Ring::new(DuplexUsage::default()).figure(None).is_none());
        let full = Ring::new(usage(9999, 600, 0.0, 0.0)).figure(None).expect("a figure");
        assert_eq!(full.0, 1.0);
        // A fresh account still gets a (empty) ring once the allowance is known.
        assert_eq!(figure_key(Ring::new(usage(0, 600, 0.0, 0.0)).figure(None)), Some((0, "conversation")));
    }

    #[test]
    fn merging_never_takes_conversation_time_back_and_only_trusts_it_while_asleep() {
        let mut ring = Ring::new(usage(600, 1800, 0.0, 0.0));
        ring.merge(usage(300, 1800, 50.0, 0.0), false);
        assert_eq!(ring.used_base, 600.0);
        ring.merge(usage(900, 1800, 50.0, 0.0), true);
        assert_eq!(ring.used_base, 600.0);
        assert_eq!(ring.figure(None).map(|f| f.1), Some("five_hour"));
        ring.merge(usage(900, 1800, 50.0, 0.0), false);
        assert_eq!(ring.used_base, 900.0);
    }

    /// 10 ms chunks at 24 kHz of a tone at `amplitude` (0–1), `ms` long.
    fn tone(amplitude: f32, ms: usize) -> Vec<Vec<i16>> {
        (0..ms / 10)
            .map(|chunk| (0..240).map(|i| ((((chunk * 240 + i) as f32) * 0.35).sin() * amplitude * 32_767.0) as i16).collect())
            .collect()
    }

    /// Whether any chunk woke it. Every chunk is fed: it learns the room from all of them, not just up to the first hit.
    fn heard(gate: &mut SpeechGate, chunks: &[Vec<i16>]) -> bool {
        let mut any = false;
        for chunk in chunks {
            any |= gate.hears(chunk);
        }
        any
    }

    #[test]
    fn a_quiet_room_never_wakes_it() {
        let mut gate = SpeechGate::new();
        assert!(!heard(&mut gate, &tone(0.004, 5_000)));
    }

    #[test]
    fn talking_after_a_quiet_spell_wakes_it_within_a_fraction_of_a_second() {
        let mut gate = SpeechGate::new();
        assert!(!heard(&mut gate, &tone(0.004, 3_000)));
        assert!(heard(&mut gate, &tone(0.2, 300)));
    }

    #[test]
    fn a_click_is_not_speech() {
        let mut gate = SpeechGate::new();
        heard(&mut gate, &tone(0.004, 2_000));
        assert!(!heard(&mut gate, &tone(0.5, 30)));
        assert!(!heard(&mut gate, &tone(0.004, 1_000)));
    }

    #[test]
    fn a_steady_hum_is_learned_as_the_room_and_stops_counting() {
        let mut gate = SpeechGate::new();
        // Loud at first, but it never changes, so after a while it is just what the room sounds like.
        heard(&mut gate, &tone(0.05, 60_000));
        assert!(!heard(&mut gate, &tone(0.05, 2_000)));
    }


    #[test]
    fn going_away_is_understood_with_its_usual_padding() {
        for said in ["Go away.", "okay, go away", "That's all, thanks.", "Goodbye!", "ok bye", "stop listening please", "Aloe, go away now", "that's all thank you", "You can go now.", "Okay, thank you, you can go away", "you can go away"] {
            assert!(is_dismissal(said), "{said}");
        }
    }

    #[test]
    fn a_request_about_something_else_is_not_a_dismissal() {
        for said in ["go away from this file and open the other one", "close the window", "what's the time", "that's all the files in the folder", "", "say goodbye to Sam for me"] {
            assert!(!is_dismissal(said), "{said}");
        }
    }
}

fn abort_waiting(request: Waiting) {
    abort_waiting_handles(request.screen, request.desk);
}

fn abort_waiting_handles(screen: Option<JoinHandle<Option<Vec<u8>>>>, desk: Option<JoinHandle<Value>>) {
    if let Some(screen) = screen {
        screen.abort();
    }
    if let Some(desk) = desk {
        desk.abort();
    }
}

struct TurnArgs {
    app: AppHandle,
    speaker: Speaker,
    generation: u64,
    backend: Backend,
    said: String,
    screen: Option<JoinHandle<Option<Vec<u8>>>>,
    desk: Option<JoinHandle<Value>>,
    finished: Arc<AtomicBool>,
    conversation: Arc<Mutex<Option<String>>>,
    id: String,
    done: UnboundedSender<Done>,
}


async fn run_turn(args: TurnArgs) {
    let TurnArgs { app, speaker, generation, backend, said, screen, desk, finished, conversation, id, done } = args;
    let outcome = turn(&app, &speaker, generation, &backend, &said, screen, desk, &finished, &conversation).await;
    finished.store(true, Ordering::SeqCst);
    let _ = done.send(Done { id, outcome });
}

/// One request through the chat engine, as a spoken push-to-talk turn would run it, minus the
/// speaker. Returns what Live should say about it, and whether the answer ended by asking something.
#[allow(clippy::too_many_arguments)]
async fn turn(
    app: &AppHandle,
    speaker: &Speaker,
    generation: u64,
    backend: &Backend,
    said: &str,
    screen: Option<JoinHandle<Option<Vec<u8>>>>,
    desk: Option<JoinHandle<Value>>,
    finished: &Arc<AtomicBool>,
    conversation: &Arc<Mutex<Option<String>>>,
) -> Result<(String, bool), String> {
    let conversation_id = super::voice_conversation(app)?;
    *conversation.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(conversation_id.clone());

    // The screen as it was when Live asked for help, if it came in time; the turn is worth having without it.
    let attachment_ids = match super::screen_bytes(screen).await {
        Some(bytes) => match tokio::time::timeout(Duration::from_secs(5), backend.upload_attachment(bytes, "screen.jpg", "image/jpeg")).await {
            Ok(Ok(id)) => vec![id],
            Ok(Err(error)) => {
                debug_log("voice", "screenshot_upload", error);
                Vec::new()
            }
            Err(_) => {
                debug_log("voice", "screenshot_upload", "timed out");
                Vec::new()
            }
        },
        None => Vec::new(),
    };
    let desk = super::desk_snapshot(desk).await;

    let sentences = Arc::new(Mutex::new(Vec::<String>::new()));
    let asked = super::reply(app, speaker, generation, backend, &conversation_id, said, &attachment_ids, desk.as_ref(), finished, Some(&sentences)).await?;
    let text = sentences.lock().unwrap_or_else(std::sync::PoisonError::into_inner).join(" ");
    // A turn that only did something (and said nothing speakable) still owes them a word.
    Ok((if text.trim().is_empty() { "Done.".to_string() } else { text }, asked))
}

async fn put<S>(sink: &mut S, event: Value) -> Result<(), String>
where
    S: SinkExt<Message> + Unpin,
    S::Error: Display,
{
    put_frame(sink, Message::Text(event.to_string().into())).await
}

async fn put_frame<S>(sink: &mut S, message: Message) -> Result<(), String>
where
    S: SinkExt<Message> + Unpin,
    S::Error: Display,
{
    tokio::time::timeout(SEND_TIMEOUT, sink.send(message))
        .await
        .map_err(|_| "Timed out talking to Aloe's servers.".to_string())?
        .map_err(|e| format!("The conversation disconnected: {e}"))
}
