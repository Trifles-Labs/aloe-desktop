//! Voice: talk to Aloe and hear it answer, without needing to see the screen or use the mouse.
//!
//! 1. hotkey.rs watches Left Ctrl + Left Alt. Hold it to talk, or tap it to talk hands-free:
//!    then listening ends by itself when you stop speaking (audio.rs `Endpointer`). The microphone
//!    opens at once and realtime.rs streams it to OpenAI's live transcriber through a short-lived
//!    key from the backend. The overlay glows and shows the words as they are heard.
//! 2. What was said goes to Aloe as a chat turn from this device, in one standing conversation, so
//!    it has the same local tools as a chat typed here. The screen as it was when listening began
//!    is attached to that turn, so Aloe can see whatever the person is talking about. A few short
//!    phrases are handled here instead ("say that again", "stop", "slower": prompts.rs
//!    `local_command`).
//! 3. The reply streams into the overlay and out of the speaker (speaker.rs), a sentence at a time.
//! 4. When the turn stops for the user (a question, an email to approve, a command to allow),
//!    the prompt is read out and answered by voice (prompts.rs). If the reply ends by asking
//!    something, Aloe listens for the answer without a key press.
//!
//! 5. Aloe can draw over the screen while it answers (drawing.rs): highlights, circles, arrows
//!    and labels, which stay until the next thing said, Esc or the ✕.
//!
//! Experimental conversation mode (duplex.rs) replaces steps 1–3 for a whole conversation: a tap
//! opens one full-duplex session that listens and talks continuously, and each thing it asks the
//! backend for runs through the same chat turn, tools and prompts below.
//!
//! Earcons mark each step for someone who can't see the glow. One session at a time: talking
//! again interrupts whatever Aloe is saying or doing, except while it is waiting for an answer,
//! when talking *is* the answer. Every async piece belongs to a generation, and a piece from an
//! older one can no longer touch the overlay.

pub mod audio;
mod backend;
pub mod drawing;
mod duplex;
mod latency;
pub mod hotkey;
pub mod overlay;
pub mod widgets;
mod prompts;
mod realtime;
mod relay;
mod speaker;
mod speech;

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use futures_util::StreamExt;
use serde_json::Value;
use tauri::{async_runtime::JoinHandle, AppHandle, Manager};
use tokio::sync::{
    mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
    oneshot,
};

use crate::computer::capture_voice_screenshot;
use crate::config::{debug_log, save_config, AppState, VOICE_MAX_SECONDS};
use crate::models::PendingApproval;
use audio::{Capture, Earcon, Ended};
use backend::Backend;
use hotkey::HotkeyEvent;
use overlay::{Phase, PromptView, View};
use prompts::{local_command, Answer, LocalCommand, MediaCommand, Prompt};
use speaker::Speaker;
use speech::SpeechStream;

enum Command {
    Hotkey(HotkeyEvent),
    /// The panel's ✕, Esc, or voice switched off.
    Dismiss,
    /// The longest allowed recording ran out, for the listen with this id.
    TimeUp(u64),
    /// Hands-free listening heard the speaker finish, or nobody spoke.
    Ended(u64, Ended),
    /// A prompt is about to be read out: the next thing said answers it.
    Expect { generation: u64, answer: oneshot::Sender<String> },
    /// The prompt has been read out: open the microphone for the answer.
    ListenNow(u64),
    /// The reply ended by asking something: listen for the reply hands-free.
    FollowUp(u64),
    /// The conversation-mode session of this generation is over (the backend closed it, or it failed).
    DuplexEnded(u64),
}

/// How many prompts (questions, approvals) are being read out and answered right now. Conversation
/// mode stops hearing the microphone while any is, so the answer goes to the prompt and not to Live.
static PROMPTING: AtomicUsize = AtomicUsize::new(0);

struct Prompting;

impl Prompting {
    fn enter() -> Prompting {
        PROMPTING.fetch_add(1, Ordering::SeqCst);
        Prompting
    }
}

impl Drop for Prompting {
    fn drop(&mut self) {
        PROMPTING.fetch_sub(1, Ordering::SeqCst);
    }
}

static COMMANDS: OnceLock<UnboundedSender<Command>> = OnceLock::new();
static GENERATION: AtomicU64 = AtomicU64::new(0);
static LISTEN_ID: AtomicU64 = AtomicU64::new(0);
/// Where a command waiting for approval goes while a voice reply is running, with that reply's
/// generation. Approvals arriving with no voice reply in progress are left to the usual UI.
static PROMPTS: Mutex<Option<(u64, UnboundedSender<Prompt>)>> = Mutex::new(None);
/// The last reply's sentences, for "say that again".
static LAST_REPLY: Mutex<Vec<String>> = Mutex::new(Vec::new());
/// How long a finished sentence waits before it is spoken, in case a tool call follows it.
const SPEECH_HOLD: Duration = Duration::from_millis(350);
/// Said once when a tool starts before Aloe has said anything. A few of them, in turn: the same
/// two words before every task is what makes a voice sound like a machine.
const TOOL_FILLERS: [&str; 4] = ["One moment.", "On it.", "One sec.", "Okay, give me a moment."];
static FILLER_TURN: AtomicU64 = AtomicU64::new(0);

fn tool_filler() -> &'static str {
    TOOL_FILLERS[(FILLER_TURN.fetch_add(1, Ordering::Relaxed) % TOOL_FILLERS.len() as u64) as usize]
}

/// Installs the keyboard watcher and starts the session loop. Called once, from setup.
pub fn start(app: &AppHandle) {
    let (commands, receiver) = unbounded_channel();
    if COMMANDS.set(commands.clone()).is_err() {
        return;
    }
    let (hotkeys, mut hotkey_events) = unbounded_channel();
    hotkey::spawn(hotkeys);
    tauri::async_runtime::spawn(async move {
        while let Some(event) = hotkey_events.recv().await {
            if commands.send(Command::Hotkey(event)).is_err() {
                return;
            }
        }
    });
    tauri::async_runtime::spawn(run(app.clone(), receiver));
}

/// Aloe's own request to close the conversation (the end_voice_conversation tool): the person said
/// they are done. It hangs up after whatever Aloe is saying has been said, not mid-goodbye.
pub fn end_conversation() -> Result<Value, String> {
    if duplex::request_end() {
        Ok(serde_json::json!({ "ending": true, "note": "The conversation closes once your goodbye has been said." }))
    } else {
        Ok(serde_json::json!({ "ending": false, "note": "There is no open conversation to close; this was push-to-talk. Just answer." }))
    }
}

/// Ends whatever voice is doing and hides the overlay.
pub fn dismiss() {
    send(Command::Dismiss);
}

fn send(command: Command) {
    if let Some(commands) = COMMANDS.get() {
        let _ = commands.send(command);
    }
}

/// A command just went into the approval queue (executor.rs). During a voice reply it is read out
/// and approved or denied by voice; otherwise this does nothing.
pub fn approval_queued(approval: &PendingApproval) {
    let prompts = PROMPTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((generation, sender)) = prompts.as_ref() {
        if *generation == GENERATION.load(Ordering::SeqCst) {
            let _ = sender.send(Prompt::CommandApproval { job_id: approval.job_id.clone(), command: approval.command.clone(), reason: approval.reason.clone() });
        }
    }
}

#[derive(Debug)]
enum Purpose {
    /// A new message to Aloe. `follow_up`: Aloe asked something and is listening for the reply, so
    /// silence just ends it quietly.
    Chat { follow_up: bool },
    /// The answer to a prompt the reply is waiting on.
    Answer(oneshot::Sender<String>),
}

struct Listening {
    id: u64,
    generation: u64,
    capture: Capture,
    transcribe: JoinHandle<Result<String, String>>,
    meter: JoinHandle<()>,
    /// The screen at the moment this session began, for the chat turn it becomes.
    screen: Option<JoinHandle<Option<Vec<u8>>>>,
    /// What was on the computer at that moment (desk.rs): the app in front, the selection.
    desk: Option<JoinHandle<Value>>,
    backend: Backend,
    purpose: Purpose,
    hands_free: bool,
}

struct Replying {
    task: JoinHandle<()>,
    /// Set once the backend has finished the turn; until then interrupting must stop it there too.
    finished: Arc<AtomicBool>,
    backend: Backend,
    /// The conversation the turn went to, once known.
    conversation: Arc<Mutex<Option<String>>>,
}

#[derive(Default)]
struct Session {
    listening: Option<Listening>,
    replying: Option<Replying>,
    /// A prompt is being read out and the next thing said answers it.
    expecting: Option<(u64, oneshot::Sender<String>)>,
    /// An open conversation-mode session (experimental), with the generation it belongs to.
    duplex: Option<(u64, duplex::Handle)>,
}

fn voice_on(app: &AppHandle) -> bool {
    app.state::<AppState>().config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).voice_enabled
}

fn prefs(app: &AppHandle) -> crate::models::VoicePrefs {
    app.state::<AppState>().config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).voice.clone()
}

async fn run(app: AppHandle, mut commands: UnboundedReceiver<Command>) {
    let speaker = Speaker::start(&app);
    {
        let app = app.clone();
        speaker.on_error(move |error| update(&app, GENERATION.load(Ordering::SeqCst), |view| view.error = Some(error)));
    }
    let mut session = Session::default();

    while let Some(command) = commands.recv().await {
        handle(&app, &speaker, &mut session, command).await;
    }
}

/// One command, start to finish. The next is not read until this returns.
async fn handle(app: &AppHandle, speaker: &Speaker, session: &mut Session, command: Command) {
    let app = app.clone();
    {
        match command {
            Command::Hotkey(HotkeyEvent::Start) => {
                if let Some((generation, answer)) = session.expecting.take() {
                    // Talking over a question being read out answers it.
                    speaker.mute();
                    session.listening = listen(&app, speaker, generation, Purpose::Answer(answer), false).await;
                } else if session.listening.is_some() {
                    // Already listening (hands-free): holding just carries on, and letting go ends it.
                } else if voice_on(&app) {
                    let generation = new_generation(session, speaker);
                    session.listening = listen(&app, speaker, generation, Purpose::Chat { follow_up: false }, false).await;
                }
            }
            Command::Hotkey(HotkeyEvent::Stop) => {
                if let Some(listening) = session.listening.take() {
                    finish(&app, speaker, session, listening);
                }
            }
            Command::Hotkey(HotkeyEvent::Tap) => {
                let prefs = prefs(&app);
                let tap_to_talk = prefs.tap_to_talk;
                if let Some((generation, answer)) = session.expecting.take() {
                    speaker.mute();
                    session.listening = listen(&app, speaker, generation, Purpose::Answer(answer), true).await;
                } else if let Some(listening) = session.listening.take() {
                    // A second tap ends hands-free listening early.
                    if listening.hands_free {
                        finish(&app, speaker, session, listening);
                    } else {
                        session.listening = Some(listening);
                    }
                } else if session.duplex.is_some() {
                    // With nothing being answered by hand, a tap ends the conversation.
                    new_generation(session, speaker);
                    speaker.tone(Earcon::Stopped);
                    overlay::show(&app, View::default());
                } else if speaker.is_busy() {
                    speaker.mute();
                } else if prefs.conversation_mode && voice_on(&app) {
                    // Experimental: a tap opens a conversation instead of one question.
                    let generation = new_generation(session, speaker);
                    match backend_for(&app) {
                        Some(backend) => session.duplex = Some((generation, duplex::start(&app, speaker, generation, backend))),
                        None => {
                            place_overlay(&app).await;
                            fail(&app, speaker, generation, "Sign in to Aloe Desktop to talk to Aloe.".to_string());
                        }
                    }
                } else if tap_to_talk && voice_on(&app) {
                    let generation = new_generation(session, speaker);
                    session.listening = listen(&app, speaker, generation, Purpose::Chat { follow_up: false }, true).await;
                } else if overlay::current().phase != Phase::Idle {
                    new_generation(session, speaker);
                    overlay::show(&app, View::default());
                }
            }
            Command::TimeUp(id) => {
                if session.listening.as_ref().is_some_and(|l| l.id == id) {
                    let listening = session.listening.take().expect("checked");
                    finish(&app, speaker, session, listening);
                }
            }
            Command::Ended(id, reason) => {
                if !session.listening.as_ref().is_some_and(|l| l.id == id) {
                    return;
                }
                let listening = session.listening.take().expect("checked");
                if reason == Ended::NoSpeech {
                    give_up(&app, speaker, listening);
                } else {
                    finish(&app, speaker, session, listening);
                }
            }
            Command::Hotkey(HotkeyEvent::Cancel) => {
                // Another key joined the chord: it was a shortcut, not speech.
                if let Some(listening) = session.listening.take() {
                    let fresh = matches!(listening.purpose, Purpose::Chat { follow_up: false });
                    let generation = listening.generation;
                    discard(listening);
                    overlay::level(&app, 0.0);
                    if fresh {
                        update(&app, generation, |view| *view = View::default());
                    }
                }
            }
            Command::Expect { generation, answer } if generation == GENERATION.load(Ordering::SeqCst) => {
                session.expecting = Some((generation, answer));
            }
            Command::Expect { .. } => {}
            Command::ListenNow(generation) => {
                if session.listening.is_none() {
                    if let Some((_, answer)) = session.expecting.take_if(|(expected, _)| *expected == generation) {
                        session.listening = listen(&app, speaker, generation, Purpose::Answer(answer), true).await;
                    }
                }
            }
            Command::FollowUp(generation) => {
                if generation == GENERATION.load(Ordering::SeqCst) && session.listening.is_none() && session.expecting.is_none() && voice_on(&app) {
                    // A new generation, so the finished reply's fade-out can't hide this listen.
                    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
                    session.listening = listen(&app, speaker, generation, Purpose::Chat { follow_up: true }, true).await;
                }
            }
            Command::DuplexEnded(generation) => {
                if session.duplex.as_ref().is_some_and(|(g, _)| *g == generation) {
                    session.duplex = None;
                }
            }
            Command::Hotkey(HotkeyEvent::Escape) => {
                // The first Esc closes the answer; with nothing else up, Esc clears the marks.
                if overlay::current().phase != Phase::Idle || speaker.is_busy() {
                    dismiss_all(&app, speaker, session);
                } else {
                    drawing::clear(&app);
                }
            }
            Command::Dismiss => dismiss_all(&app, speaker, session),
        }
    }
}

/// Closes the answer and stops Aloe talking. Marks stay: only the user takes them away (Esc with
/// nothing else up, or the Clear marks chip), or Aloe replaces or clears them.
fn dismiss_all(app: &AppHandle, speaker: &Speaker, session: &mut Session) {
    new_generation(session, speaker);
    overlay::show(app, View::default());
}

/// Ends the current session outright and starts a new generation for whatever comes next.
fn new_generation(session: &mut Session, speaker: &Speaker) -> u64 {
    let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    speaker.mute();
    // Dropping the sender ends a prompt waiting for an answer, which then declines it.
    session.expecting = None;
    if let Some((_, duplex)) = session.duplex.take() {
        // It hangs up, stops the chat turn it was running and is gone within a moment.
        duplex.stop();
    }
    if let Some(listening) = session.listening.take() {
        discard(listening);
    }
    if let Some(reply) = session.replying.take() {
        reply.task.abort();
        let conversation = reply.conversation.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        if let (false, Some(conversation)) = (reply.finished.load(Ordering::SeqCst), conversation) {
            // Or the next voice turn would be refused as "still working on your last message".
            let backend = reply.backend;
            tauri::async_runtime::spawn(async move { backend.stop_turn(&conversation).await });
        }
    }
    generation
}

/// Drops a recording without sending it anywhere. A prompt waiting on it hears silence.
fn discard(listening: Listening) {
    listening.transcribe.abort();
    listening.meter.abort();
    listening.capture.stop();
    if let Some(screen) = listening.screen {
        screen.abort();
    }
    if let Some(desk) = listening.desk {
        desk.abort();
    }
    if let Purpose::Answer(answer) = listening.purpose {
        let _ = answer.send(String::new());
    }
}

/// Hands-free listening where nobody said anything. A prompt hears the silence and asks again; a
/// follow-up nobody answered leaves the reply up to read; a tap with no words just ends.
fn give_up(app: &AppHandle, speaker: &Speaker, listening: Listening) {
    let generation = listening.generation;
    let follow_up = matches!(listening.purpose, Purpose::Chat { follow_up: true });
    let chat = matches!(listening.purpose, Purpose::Chat { .. });
    discard(listening);
    overlay::level(app, 0.0);
    if !chat {
        return;
    }
    speaker.tone(Earcon::Stopped);
    if follow_up {
        update(app, generation, |view| view.phase = Phase::Done);
        linger(app, generation);
    } else {
        update(app, generation, |view| *view = View::default());
    }
}

/// Pushes a change to the overlay, unless a newer session has taken it over.
fn update(app: &AppHandle, generation: u64, change: impl FnOnce(&mut View)) {
    if generation != GENERATION.load(Ordering::SeqCst) {
        return;
    }
    let mut view = overlay::current();
    change(&mut view);
    overlay::show(app, view);
}

/// Shows and says an error, then fades out.
fn fail(app: &AppHandle, speaker: &Speaker, generation: u64, message: String) {
    debug_log("voice", "error", &message);
    if generation == GENERATION.load(Ordering::SeqCst) {
        speaker.tone(Earcon::Error);
        speaker.say_always(message.clone());
    }
    update(app, generation, |view| {
        view.phase = Phase::Error;
        view.error = Some(message);
        view.status = None;
        view.prompt = None;
    });
    linger(app, generation);
}

/// Fades the overlay out once it has been up as long as the user asked for.
fn linger(app: &AppHandle, generation: u64) {
    let seconds = match prefs(app).linger.as_str() {
        "short" => 6,
        "until_dismissed" => return,
        _ => 20,
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(seconds)).await;
        update(&app, generation, |view| *view = View::default());
    });
}

fn backend_for(app: &AppHandle) -> Option<Backend> {
    let state = app.state::<AppState>();
    let config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    Backend::from_config(state.client.clone(), &config)
}

/// The screen as it is right now, as JPEG bytes. Best-effort: a voice turn is still worth having
/// without it, so every failure only reaches the debug log.
async fn capture_screen(app: &AppHandle) -> Option<Vec<u8>> {
    let shot = match capture_voice_screenshot(app).await {
        Ok(shot) => shot,
        Err(error) => {
            debug_log("voice", "screenshot_error", error);
            return None;
        }
    };
    let encoded = shot.get("base64").and_then(Value::as_str)?;
    match BASE64.decode(encoded) {
        Ok(bytes) => Some(bytes),
        Err(error) => {
            debug_log("voice", "screenshot_error", error.to_string());
            None
        }
    }
}

/// Waits for the capture taken when listening began, but never long enough to delay the turn.
async fn screen_bytes(screen: Option<JoinHandle<Option<Vec<u8>>>>) -> Option<Vec<u8>> {
    let screen = screen?;
    match tokio::time::timeout(Duration::from_secs(3), screen).await {
        Ok(result) => result.ok().flatten(),
        Err(_) => None,
    }
}

/// Waits for the snapshot taken when listening began. It has had the whole of what was said to
/// finish in, so this only ever waits on a computer that is struggling.
async fn desk_snapshot(desk: Option<JoinHandle<Value>>) -> Option<Value> {
    tokio::time::timeout(Duration::from_millis(400), desk?).await.ok()?.ok()
}

/// Opens the microphone for one thing said. `hands_free` listens until the speaker stops (or never
/// starts); otherwise until the chord is let go.
async fn listen(app: &AppHandle, speaker: &Speaker, generation: u64, purpose: Purpose, hands_free: bool) -> Option<Listening> {
    let Some(backend) = backend_for(app) else {
        let _ = place_overlay(app).await;
        fail(app, speaker, generation, "Sign in to Aloe Desktop to talk to Aloe.".to_string());
        if let Purpose::Answer(answer) = purpose {
            let _ = answer.send(String::new());
        }
        return None;
    };
    let id = LISTEN_ID.fetch_add(1, Ordering::SeqCst) + 1;
    // Taken before the mic and the overlay: this is the screen the person was looking at when
    // they called for Aloe, not whatever the reply has changed by the time they stop talking.
    let screen = matches!(purpose, Purpose::Chat { follow_up: false }).then(|| {
        let app = app.clone();
        tauri::async_runtime::spawn(async move { capture_screen(&app).await })
    });
    // Read now for the same reason, and on a follow-up too, which has no picture to go by: what is
    // in front and what is selected are what "this" means.
    let desk = matches!(purpose, Purpose::Chat { .. }).then(|| {
        let prefs = prefs(app);
        tauri::async_runtime::spawn(crate::desk::snapshot(prefs.share_selection, prefs.share_clipboard))
    });

    // Hands-free, the cue plays before the microphone opens, so the transcriber never hears it and
    // the end-of-speech detector doesn't mistake it for talking. Holding, the person is already
    // talking: open at once and play the cue alongside.
    speaker.tone(Earcon::Listening);
    if hands_free {
        speaker.flush().await;
    }

    let (chunks, audio) = unbounded_channel();
    let (ended_tx, ended_rx) = oneshot::channel();
    let ended = hands_free.then_some(ended_tx);
    let capture = tauri::async_runtime::spawn_blocking(move || Capture::start(chunks, ended));
    let placing = {
        let app = app.clone();
        tauri::async_runtime::spawn_blocking(move || overlay::prepare(&app))
    };
    let capture = capture.await.map_err(|e| e.to_string()).and_then(|started| started);
    let _ = placing.await;

    let capture = match capture {
        Ok(capture) => capture,
        Err(error) => {
            fail(app, speaker, generation, error);
            if let Purpose::Answer(answer) = purpose {
                let _ = answer.send(String::new());
            }
            return None;
        }
    };
    // Marks from earlier answers stay while the user talks again; they may be asking about them.
    let fresh = matches!(purpose, Purpose::Chat { follow_up: false });
    let answering = matches!(purpose, Purpose::Answer(_));
    update(app, generation, |view| {
        if fresh {
            *view = View { phase: Phase::Listening, ..View::default() };
        } else {
            // An answer or a follow-up: what Aloe just said stays on screen to read.
            view.phase = if answering { Phase::Asking } else { Phase::Listening };
            view.transcript.clear();
            view.error = None;
        }
    });

    if hands_free {
        tauri::async_runtime::spawn(async move {
            if let Ok(reason) = ended_rx.await {
                send(Command::Ended(id, reason));
            }
        });
    }
    let transcribe = {
        let (app, backend) = (app.clone(), backend.clone());
        tauri::async_runtime::spawn(async move {
            realtime::transcribe(&backend, audio, |text| {
                let text = text.to_string();
                update(&app, generation, |view| view.transcript = text);
            })
            .await
        })
    };
    let meter = {
        let (app, meter) = (app.clone(), capture.meter());
        tauri::async_runtime::spawn(async move {
            loop {
                overlay::level(&app, audio::read_level(&meter));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
    };
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(VOICE_MAX_SECONDS)).await;
        send(Command::TimeUp(id));
    });
    Some(Listening { id, generation, capture, transcribe, meter, screen, desk, backend, purpose, hands_free })
}

/// Creates or moves the overlay windows (blocking work, so off the async threads).
async fn place_overlay(app: &AppHandle) {
    let app = app.clone();
    let _ = tauri::async_runtime::spawn_blocking(move || overlay::prepare(&app)).await;
}

/// Listening is over: close the microphone, wait for the final words, and act on them.
fn finish(app: &AppHandle, speaker: &Speaker, session: &mut Session, listening: Listening) {
    let Listening { generation, capture, transcribe, meter, backend, purpose, screen, desk, .. } = listening;
    meter.abort();
    latency::start();
    overlay::level(app, 0.0);
    // Stopping the capture closes the audio channel, which is the transcriber's cue to commit.
    capture.stop();

    match purpose {
        Purpose::Answer(answer) => {
            if let Some(screen) = screen {
                screen.abort();
            }
            if let Some(desk) = desk {
                desk.abort();
            }
            // The prompt that asked is waiting on this inside the reply task.
            update(app, generation, |view| view.status = Some("Got it…".to_string()));
            tauri::async_runtime::spawn(async move {
                let heard = transcribe.await.ok().and_then(Result::ok).unwrap_or_default();
                let _ = answer.send(heard);
            });
        }
        Purpose::Chat { follow_up } => {
            update(app, generation, |view| view.phase = Phase::Transcribing);
            speaker.tone(Earcon::Thinking);
            let finished = Arc::new(AtomicBool::new(false));
            let conversation = Arc::new(Mutex::new(None));
            let task = {
                let (app, speaker, backend, finished, conversation) = (app.clone(), speaker.clone(), backend.clone(), finished.clone(), conversation.clone());
                tauri::async_runtime::spawn(async move {
                    let said = match transcribe.await {
                        Ok(Ok(text)) => {
                            latency::mark("transcript_final");
                            text
                        }
                        Ok(Err(error)) => return fail(&app, &speaker, generation, error),
                        Err(error) => return fail(&app, &speaker, generation, format!("Transcription stopped unexpectedly: {error}")),
                    };
                    if said.trim().is_empty() {
                        if follow_up {
                            speaker.tone(Earcon::Stopped);
                            update(&app, generation, |view| *view = View::default());
                            return;
                        }
                        return fail(&app, &speaker, generation, "I didn't catch that. Please try again.".to_string());
                    }
                    if let Some(command) = local_command(&said) {
                        return run_local_command(&app, &speaker, generation, command).await;
                    }
                    let conversation_id = match voice_conversation(&app) {
                        Ok(id) => id,
                        Err(error) => return fail(&app, &speaker, generation, error),
                    };
                    *conversation.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(conversation_id.clone());
                    update(&app, generation, |view| {
                        view.phase = Phase::Thinking;
                        view.transcript = said.clone();
                    });
                    let attachment_ids = match screen_bytes(screen).await {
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
                    latency::mark("screenshot_ready");
                    let desk = desk_snapshot(desk).await;
                    match reply(&app, &speaker, generation, &backend, &conversation_id, &said, &attachment_ids, desk.as_ref(), &finished, None).await {
                        Ok(asked) => {
                            update(&app, generation, |view| {
                                view.phase = Phase::Done;
                                view.status = None;
                                view.prompt = None;
                            });
                            if asked && prefs(&app).follow_ups {
                                send(Command::FollowUp(generation));
                            } else {
                                linger(&app, generation);
                            }
                        }
                        Err(error) => {
                            finished.store(true, Ordering::SeqCst);
                            fail(&app, &speaker, generation, error);
                        }
                    }
                })
            };
            session.replying = Some(Replying { task, finished, backend, conversation });
        }
    }
}

/// "Say that again", "stop", "slower", "faster", and "pause", "next", "louder": answered here,
/// never sent to Aloe.
async fn run_local_command(app: &AppHandle, speaker: &Speaker, generation: u64, command: LocalCommand) {
    debug_log("voice", "local_command", format!("{command:?}"));
    match command {
        LocalCommand::Media(media) => {
            // No words: Aloe talking over the music it was asked to pause would be the wrong answer.
            // The "got it" tone has already played; the label on the panel says what was done.
            let done = match media {
                MediaCommand::Pause => crate::media::set_playing(false).await,
                MediaCommand::Play => crate::media::set_playing(true).await,
                MediaCommand::Mute | MediaCommand::Unmute => {
                    let muted = media == MediaCommand::Mute;
                    match tauri::async_runtime::spawn_blocking(move || crate::desk::set_mute(muted)).await {
                        Ok(Ok(())) => Ok(()),
                        // Where the speakers can't be told outright, the mute key toggles them.
                        _ => crate::media::press_media_key(&serde_json::json!({ "action": "mute" })).await.map(drop),
                    }
                }
                other => crate::media::press_media_key(&serde_json::json!({ "action": other.key(), "repeat": other.presses() })).await.map(drop),
            };
            if let Err(error) = done {
                return fail(app, speaker, generation, error);
            }
            update(app, generation, |view| {
                view.phase = Phase::Done;
                view.transcript = media.label().to_string();
                view.status = None;
            });
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1_500)).await;
                update(&app, generation, |view| *view = View::default());
            });
            return;
        }
        LocalCommand::Repeat => {
            let sentences = LAST_REPLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            if sentences.is_empty() {
                speaker.say_always("I haven't said anything yet.");
            }
            update(app, generation, |view| {
                view.phase = Phase::Speaking;
                view.transcript = "Say that again".to_string();
            });
            for sentence in sentences {
                speaker.say_always(sentence);
            }
        }
        LocalCommand::Quiet => {
            speaker.mute();
            update(app, generation, |view| *view = View::default());
            return;
        }
        LocalCommand::Slower | LocalCommand::Faster => {
            let slower = command == LocalCommand::Slower;
            let pace = {
                let state = app.state::<AppState>();
                let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                let next = match (config.voice.pace.as_str(), slower) {
                    ("fast", true) => "normal",
                    (_, true) => "slow",
                    ("slow", false) => "normal",
                    (_, false) => "fast",
                };
                config.voice.pace = next.to_string();
                let _ = save_config(&config);
                next
            };
            update(app, generation, |view| view.status = Some(format!("Speaking {pace}")));
            speaker.say_always(if slower { "Okay, I'll speak more slowly." } else { "Okay, I'll speak faster." });
        }
    }
    let (app, speaker) = (app.clone(), speaker.clone());
    tauri::async_runtime::spawn(async move {
        speaker.flush().await;
        update(&app, generation, |view| view.phase = Phase::Done);
        linger(&app, generation);
    });
}

/// The standing Voice conversation's id, minted (as a client id the backend adopts) on first use.
fn voice_conversation(app: &AppHandle) -> Result<String, String> {
    let state = app.state::<AppState>();
    let mut config = state.config.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(id) = config.voice_conversation_id.clone().filter(|id| !id.is_empty()) {
        return Ok(id);
    }
    let id = uuid::Uuid::new_v4().to_string();
    config.voice_conversation_id = Some(id.clone());
    save_config(&config)?;
    Ok(id)
}

/// While a voice reply runs, commands waiting for approval come to it. Cleared when the reply ends
/// or is dropped, whichever way.
struct PromptRoute(u64);

impl PromptRoute {
    fn open(generation: u64) -> (PromptRoute, UnboundedReceiver<Prompt>) {
        let (sender, receiver) = unbounded_channel();
        *PROMPTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some((generation, sender));
        (PromptRoute(generation), receiver)
    }
}

impl Drop for PromptRoute {
    fn drop(&mut self) {
        let mut prompts = PROMPTS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if prompts.as_ref().is_some_and(|(generation, _)| *generation == self.0) {
            *prompts = None;
        }
    }
}

/// Streams Aloe's answer into the overlay and out of the speaker, stopping for prompts along the
/// way. Returns once everything has been said, with whether the reply ended by asking something.
///
/// With `capture` (conversation mode) the sentences are collected there instead of spoken, for the
/// live voice to say: it is the same turn, text and prompts, minus the local speaker.
#[allow(clippy::too_many_arguments)]
async fn reply(app: &AppHandle, speaker: &Speaker, generation: u64, backend: &Backend, conversation_id: &str, message: &str, attachment_ids: &[String], desk: Option<&Value>, finished: &Arc<AtomicBool>, capture: Option<&Arc<Mutex<Vec<String>>>>) -> Result<bool, String> {
    latency::mark("chat_sent");
    let response = backend.chat(conversation_id, message, attachment_ids, desk).await?;
    latency::mark("chat_headers");
    let (_route, mut queued_commands) = PromptRoute::open(generation);
    LAST_REPLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();

    let mut stream = response.bytes_stream();
    let mut pending: Vec<u8> = Vec::new();
    let mut text = String::new();
    let mut deferred: Vec<Prompt> = Vec::new();
    let say = |sentence: String| {
        LAST_REPLY.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(sentence.clone());
        match capture {
            Some(sink) => sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).push(sentence),
            None => speaker.say(sentence),
        }
    };
    // Sentences are spoken as they complete, so Aloe starts talking while the rest streams in.
    // Each waits SPEECH_HOLD first: text that is followed straight away by a tool call or a
    // progress line was narration ("Let me look that up."), and is dropped unsaid.
    let mut speech = SpeechStream::default();
    let mut held: Vec<String> = Vec::new();
    let mut release_at: Option<tokio::time::Instant> = None;
    let mut spoke = false;

    'stream: loop {
        let chunk = tokio::select! {
            chunk = stream.next() => chunk,
            Some(prompt) = queued_commands.recv() => {
                ask(app, speaker, generation, backend, prompt).await;
                continue;
            }
            _ = tokio::time::sleep_until(release_at.unwrap_or_else(tokio::time::Instant::now)), if release_at.is_some() => {
                release_at = None;
                for sentence in held.drain(..) {
                    spoke = true;
                    say(sentence);
                }
                continue;
            }
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|e| format!("Lost the connection to Aloe: {e}"))?;
        pending.extend_from_slice(&chunk);
        while let Some(end) = pending.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(data) = line.trim().strip_prefix("data: ") else { continue };
            let Ok(event) = serde_json::from_str::<Value>(data) else { continue };
            latency::mark("first_event");
            let field = |name: &str| event.get(name).and_then(Value::as_str).unwrap_or_default().to_string();
            match event.get("type").and_then(Value::as_str).unwrap_or_default() {
                "text" => {
                    latency::mark("first_text");
                    let content = field("content");
                    text.push_str(&content);
                    held.extend(speech.push(&content));
                    if !held.is_empty() && release_at.is_none() {
                        release_at = Some(tokio::time::Instant::now() + SPEECH_HOLD);
                    }
                    let shown = text.clone();
                    let in_conversation = capture.is_some();
                    update(app, generation, |view| {
                        // A conversation-mode turn leaves the phase to the conversation loop (duplex.rs), which
                        // sets it from what is audible. Setting it here too made the island flip between
                        // working and speaking on every streamed word.
                        if !in_conversation {
                            view.phase = Phase::Speaking;
                            view.status = None;
                        }
                        view.reply = shown;
                    });
                }
                kind @ ("status" | "notice" | "tool_start") => {
                    latency::mark("first_status_or_tool");
                    let status = if kind == "tool_start" { field("label") } else { field("content") };
                    if status.is_empty() {
                        continue;
                    }
                    // Anything before a tool call or progress line was setup, not the answer.
                    // Drop what hasn't been said so the speaker reads only the answer.
                    text.clear();
                    held.clear();
                    release_at = None;
                    speech = SpeechStream::default();
                    if let Some(sink) = capture {
                        sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                    }
                    // Something to hear while a tool works, once, if Aloe hasn't spoken yet. The
                    // tool's own label is only shown: it can be long or technical. In conversation
                    // mode the live voice says its own "one moment" instead.
                    if kind == "tool_start" && !spoke {
                        spoke = true;
                        if capture.is_none() {
                            // Not part of the reply, so "say that again" skips it.
                            speaker.say(tool_filler());
                        }
                    }
                    update(app, generation, |view| {
                        view.reply.clear();
                        view.status = Some(status);
                    });
                }
                "widget" => match event.get("widget").and_then(Prompt::from_widget) {
                    // The turn is blocked on this card until it is answered.
                    Some(prompt @ Prompt::Question { .. }) => ask(app, speaker, generation, backend, prompt).await,
                    // Approvals don't block the turn; Aloe will say what it is waiting for first.
                    Some(prompt) => deferred.push(prompt),
                    None => {}
                },
                // The backend restarted the answer (a model fallback); what was shown is void.
                "reset_assistant" => {
                    text.clear();
                    held.clear();
                    release_at = None;
                    speech = SpeechStream::default();
                    if let Some(sink) = capture {
                        sink.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
                    }
                    update(app, generation, |view| view.reply.clear());
                }
                "reply_complete" | "done" => break 'stream,
                _ => {}
            }
        }
    }
    finished.store(true, Ordering::SeqCst);
    latency::mark("reply_complete");
    // The turn is over: whatever was held back, and the last unfinished sentence.
    for sentence in held.drain(..) {
        say(sentence);
    }
    for sentence in speech.flush() {
        say(sentence);
    }
    for prompt in deferred {
        ask(app, speaker, generation, backend, prompt).await;
    }
    // In conversation mode nothing of the reply was queued here, and the live voice may be mid-sentence.
    if capture.is_none() {
        speaker.flush().await;
    }
    let asked = text.trim_end().trim_end_matches(['"', '\'', ')', '*']).ends_with('?');
    Ok(asked)
}

/// Reads a prompt out, takes the answer by voice (asking once more if it wasn't clear), and sends
/// the decision. Anything short of a clear answer declines: a question is cancelled, an approval
/// is refused.
async fn ask(app: &AppHandle, speaker: &Speaker, generation: u64, backend: &Backend, prompt: Prompt) {
    debug_log("voice", "prompt", format!("{prompt:?}"));
    // Conversation mode stops hearing the microphone until the answer is in.
    let _prompting = Prompting::enter();
    speaker.flush().await;
    if prompt.needs_visual_review() {
        speaker.say_always("Review the full command in Aloe’s approvals before deciding.");
        return;
    }
    let view = match &prompt {
        Prompt::Question { question, options, .. } => PromptView {
            text: question.clone(),
            options: options.iter().map(|o| o.label.clone()).collect(),
            hint: if options.is_empty() { "Say your answer".to_string() } else { "Say the number or the name".to_string() },
        },
        Prompt::ConnectorApproval { summary, .. } => PromptView { text: summary.clone(), options: Vec::new(), hint: "Say yes or no".to_string() },
        Prompt::CommandApproval { command, reason, .. } => PromptView {
            text: if reason.trim().is_empty() { format!("Run: {command}") } else { format!("{reason}\n\nRun: {command}") },
            options: Vec::new(),
            hint: "Say yes or no".to_string(),
        },
    };
    update(app, generation, |v| {
        v.phase = Phase::Asking;
        v.prompt = Some(view);
        v.transcript.clear();
        v.status = None;
    });

    let mut answer = Answer::Unclear;
    for attempt in 0..2 {
        let (answer_tx, heard) = oneshot::channel();
        send(Command::Expect { generation, answer: answer_tx });
        speaker.tone(Earcon::YourTurn);
        speaker.say_always(if attempt == 0 { prompt.read_back() } else { prompt.ask_again().to_string() });
        speaker.flush().await;
        send(Command::ListenNow(generation));
        let Ok(heard) = heard.await else { break };
        debug_log("voice", "prompt_answer", format!("heard={heard:?}"));
        answer = prompt.understand(&heard);
        // A loosely worded option can use a second opinion. Approvals require an exact answer.
        if answer == Answer::Unclear && prompt.wants_second_opinion(&heard) {
            if let Some(reply) = backend.interpret_answer(&prompt.read_back(), &heard, prompt.interpret_options()).await {
                answer = prompt.answer_from_interpretation(&reply);
                debug_log("voice", "prompt_second_opinion", format!("answer={answer:?}"));
            }
        }
        if answer != Answer::Unclear {
            break;
        }
    }

    let unclear = answer == Answer::Unclear;
    let (outcome, said) = match (&prompt, answer) {
        (Prompt::Question { id, .. }, Answer::Text(value)) => (backend.answer_question(id, &value).await, "Okay.".to_string()),
        (Prompt::Question { id, .. }, _) => (
            backend.cancel_question(id).await,
            if unclear { "I didn't get an answer, so I'll skip that question." } else { "Okay, I'll skip that." }.to_string(),
        ),
        (Prompt::ConnectorApproval { id, .. }, Answer::Yes) => (backend.decide_approval(id, true).await, "Okay, done.".to_string()),
        (Prompt::ConnectorApproval { id, .. }, _) => (
            backend.decide_approval(id, false).await,
            if unclear { "I didn't hear a yes, so I won't do it." } else { "Okay, I won't." }.to_string(),
        ),
        (Prompt::CommandApproval { job_id, .. }, Answer::Yes) => (crate::executor::resolve_pending_approval(app, job_id, true).await, "Okay, running it.".to_string()),
        (Prompt::CommandApproval { job_id, .. }, _) => (
            crate::executor::resolve_pending_approval(app, job_id, false).await,
            if unclear { "I didn't hear a yes, so I won't run it." } else { "Okay, I won't run it." }.to_string(),
        ),
    };
    match outcome {
        Ok(()) => speaker.say_always(said),
        Err(error) => {
            debug_log("voice", "prompt_error", &error);
            speaker.tone(Earcon::Error);
            speaker.say_always(error);
        }
    }
    update(app, generation, |v| {
        v.phase = Phase::Thinking;
        v.prompt = None;
        v.status = None;
    });
}
