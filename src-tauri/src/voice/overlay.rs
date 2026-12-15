//! The push-to-talk overlay: one window of voice.html over the whole display the pointer is on.
//! It draws a glow around the edge and an island that drops down from the top centre, with the
//! live transcript and Aloe's reply. While Aloe uses the computer during a voice turn, the island
//! also carries the desktop-control status and its Stop, in place of overlay.rs's own pill.
//!
//! The same rules as the desktop-control overlay (overlay.rs) apply, for the same reasons: created
//! unfocused and never `show()`n again (that would activate it on Windows and steal the keyboard
//! from the app the user is talking over), faded in and out by the page, and fed by `eval` rather
//! than app events. Unlike that pill it shows on screen shares and screenshots, so marks can be
//! shown to others; only Aloe's own screenshots leave it out (`own_capture`).
//!
//! The window covers the display but is click-through everywhere except the island: the page
//! reports the island's rectangle, and a watcher lets the window take the cursor only while the
//! pointer is over it. Marks Aloe draws over the screen (drawing.rs) go on the same page, with a
//! small chip to clear them that is clickable the same way, and they keep the watcher running
//! after the island has gone.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder};

use crate::config::{debug_log, AppState};

pub(crate) const STAGE_LABEL: &str = "voice-stage";
/// The floating voice tour window (open_voice_intro in lib.rs), told about each phase change.
pub(crate) const INTRO_LABEL: &str = "voice-intro";
/// How often the pointer is checked against the island while the overlay shows.
const HIT_INTERVAL: Duration = Duration::from_millis(30);

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    #[default]
    Idle,
    Listening,
    Transcribing,
    Thinking,
    Speaking,
    /// Aloe asked something (a question, an approval) and is waiting for a spoken answer.
    Asking,
    Done,
    Error,
}

/// What Aloe is waiting on, shown large while it is read out.
#[derive(Debug, Clone, Serialize, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PromptView {
    pub text: String,
    /// Numbered choices, empty for yes/no and free answers.
    pub options: Vec<String>,
    /// What to say, as a reminder: "Say yes or no", "Say the number".
    pub hint: String,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct View {
    pub phase: Phase,
    /// What the user said, live while listening.
    pub transcript: String,
    /// Aloe's reply so far, as markdown.
    pub reply: String,
    /// What Aloe is doing right now ("Searching the web…"), between bursts of text.
    pub status: Option<String>,
    pub error: Option<String>,
    pub prompt: Option<PromptView>,
    /// From the voice preferences, filled in by `show`.
    pub text_size: String,
    pub high_contrast: bool,
    /// Aloe is using the computer (overlay.rs), shown in the island while voice is up.
    pub control: bool,
    /// Conversation mode (duplex.rs): the island is just the orb, with no glow, label or text, and
    /// stays up until the conversation ends. The page shows the full island anyway while there is
    /// something to read or answer (a question, an approval, an error).
    pub compact: bool,
    /// Conversation mode is asleep: the paid connection is closed to save money, the orb stays up
    /// dimmed, and the first thing said wakes it (duplex.rs).
    pub asleep: bool,
    /// Conversation mode: how much of the closest limit is used, 0 to 1, drawn as a ring filling around
    /// the orb. `None` (an older backend) draws no ring.
    pub usage: Option<f32>,
    /// Which limit the ring shows, whichever is closest to running out: "conversation" (this month's
    /// conversation minutes), "five_hour" or "weekly".
    pub usage_kind: Option<&'static str>,
}

/// The island's rectangle, in logical pixels relative to the stage.
#[derive(Debug, Clone, Copy, serde::Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Where the stage sits, in physical pixels, so the pointer can be made relative to it.
#[derive(Debug, Clone, Copy)]
struct Stage {
    x: f64,
    y: f64,
    scale: f64,
}

static VIEW: Mutex<Option<View>> = Mutex::new(None);
static STAGE: Mutex<Option<Stage>> = Mutex::new(None);
static WATCHING: AtomicBool = AtomicBool::new(false);
static ISLAND: Mutex<Option<Rect>> = Mutex::new(None);
/// The drawing's clear chip, while there are marks on screen.
static CHIP: Mutex<Option<Rect>> = Mutex::new(None);
/// A 3D model among the marks, which takes the cursor so it can be turned, zoomed and clicked.
static MODEL: Mutex<Option<Rect>> = Mutex::new(None);
/// Cleared while Aloe itself clicks, so a synthetic click at the top of the screen reaches the
/// app beneath rather than the island.
static CLICKABLE: AtomicBool = AtomicBool::new(true);

/// The overlay is up: overlay.rs then leaves the desktop-control status to the island.
pub fn is_showing() -> bool {
    VIEW.lock().unwrap_or_else(std::sync::PoisonError::into_inner).as_ref().is_some_and(|view| view.phase != Phase::Idle)
}

/// Desktop control started or stopped: re-render with the new status.
pub fn sync_control(app: &AppHandle) {
    if is_showing() {
        render(app, current());
    }
}

/// See `CLICKABLE`.
pub fn set_clickable(clickable: bool) {
    CLICKABLE.store(clickable, Ordering::SeqCst);
}

/// The page's island moved or resized; `None` once it has gone.
pub fn set_island(rect: Option<Rect>) {
    *ISLAND.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = rect;
}

/// Room left around the island and chip for their glow and shadow, in page pixels.
const CHROME_PAD: f64 = 28.0;

/// Where the island and the clear chip are, in physical pixels from the stage's top-left (the
/// primary display's, while marks are up): what a screenshot that keeps the marks must still
/// leave out. As `(x, y, width, height)`, padded for the glow.
pub fn chrome_in_pixels() -> Vec<(i64, i64, i64, i64)> {
    let scale = STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner).map_or(1.0, |stage| stage.scale);
    let rects = [*ISLAND.lock().unwrap_or_else(std::sync::PoisonError::into_inner), *CHIP.lock().unwrap_or_else(std::sync::PoisonError::into_inner)];
    rects
        .into_iter()
        .flatten()
        .map(|rect| {
            let px = |n: f64| (n * scale).round() as i64;
            (px(rect.x - CHROME_PAD), px(rect.y - CHROME_PAD), px(rect.width + 2.0 * CHROME_PAD), px(rect.height + 2.0 * CHROME_PAD))
        })
        .collect()
}

/// The page's clear chip moved, appeared or went (`None`).
pub fn set_chip(rect: Option<Rect>) {
    *CHIP.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = rect;
}

/// The page's 3D model moved, appeared or went (`None`).
pub fn set_model(rect: Option<Rect>) {
    *MODEL.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = rect;
}

/// Marks went up or all came down: keep the pointer watcher running for the chip while they show,
/// and once neither they nor the island are up, hand every click back to the apps beneath.
pub fn drawing_changed(app: &AppHandle, showing: bool) {
    if showing {
        if !WATCHING.swap(true, Ordering::SeqCst) {
            watch_pointer(app.clone());
        }
    } else {
        set_chip(None);
        set_model(None);
        if !is_showing() {
            release_pointer(app);
        }
    }
}

fn release_pointer(app: &AppHandle) {
    WATCHING.store(false, Ordering::SeqCst);
    if let Some(window) = app.get_webview_window(STAGE_LABEL) {
        let _ = window.set_ignore_cursor_events(true);
    }
}

/// The current view, for a page that loaded after it was last pushed.
pub fn current() -> View {
    VIEW.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone().unwrap_or_default()
}

pub fn show(app: &AppHandle, view: View) {
    let was_showing = is_showing();
    render(app, view);
    if was_showing != is_showing() {
        // The island takes over (or hands back) the desktop-control pill.
        crate::overlay::sync_windows(app);
    }
    // Marks outlive the answer they were drawn for: they stay until the user clears them
    // (drawing.rs).
}

fn render(app: &AppHandle, mut view: View) {
    view.control = crate::overlay::is_active();
    {
        let config = app.state::<AppState>().config.lock().unwrap_or_else(std::sync::PoisonError::into_inner).voice.clone();
        view.text_size = config.text_size;
        view.high_contrast = config.high_contrast;
    }
    let json = serde_json::to_string(&view).unwrap_or_else(|_| "{}".to_string());
    let idle = view.phase == Phase::Idle;
    let phase = view.phase;
    let previous = VIEW.lock().unwrap_or_else(std::sync::PoisonError::into_inner).replace(view).map(|last| last.phase);
    if previous != Some(phase) {
        // The voice tour's last step (VoiceIntro.tsx) waits for a real "listening" to say well done.
        let _ = app.emit_to(INTRO_LABEL, "voice-phase", phase);
    }
    if let Some(window) = app.get_webview_window(STAGE_LABEL) {
        let _ = window.eval(&format!("window.__aloeVoice?.({json})"));
    }
    if idle {
        set_island(None);
        if !super::drawing::is_showing() {
            release_pointer(app);
        }
    } else if !WATCHING.swap(true, Ordering::SeqCst) {
        watch_pointer(app.clone());
    }
}

/// Microphone loudness, 0–1, for the glow and the companion. Sent on its own, as one number, so
/// it never re-renders the text.
pub fn level(app: &AppHandle, level: f32) {
    if let Some(window) = app.get_webview_window(STAGE_LABEL) {
        let _ = window.eval(&format!("window.__aloeVoiceLevel?.({:.3})", level.clamp(0.0, 1.0)));
    }
}

/// What the voice is saying right now and how far into it, 0–1, so the page can light up the
/// words as they are heard; `None` between sentences. On its own, like `level`.
pub fn spoken(app: &AppHandle, now: Option<(&str, f32)>) {
    if let Some(window) = app.get_webview_window(STAGE_LABEL) {
        let json = match now {
            Some((text, at)) => serde_json::json!({ "text": text, "at": at }).to_string(),
            None => "null".to_string(),
        };
        let _ = window.eval(&format!("window.__aloeVoiceSpoken?.({json})"));
    }
}

/// Lets the stage take the cursor only while the pointer is over the island, the drawing's clear
/// chip or a 3D model, until the overlay goes idle with nothing drawn. A thread of its own: reading the pointer waits on the event loop, so it must not run
/// on it or on the async workers.
fn watch_pointer(app: AppHandle) {
    std::thread::spawn(move || {
        let mut taking = false;
        while WATCHING.load(Ordering::SeqCst) {
            let island = *ISLAND.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let chip = *CHIP.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let model = *MODEL.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let over = match (app.cursor_position(), *STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)) {
                (Ok(pointer), Some(stage)) => {
                    let x = (pointer.x - stage.x) / stage.scale;
                    let y = (pointer.y - stage.y) / stage.scale;
                    let inside = |r: Rect| x >= r.x && y >= r.y && x < r.x + r.width && y < r.y + r.height;
                    island.is_some_and(inside) || chip.is_some_and(inside) || model.is_some_and(inside)
                }
                _ => false,
            };
            let take = over && CLICKABLE.load(Ordering::SeqCst);
            if take != taking {
                if let Some(window) = app.get_webview_window(STAGE_LABEL) {
                    if window.set_ignore_cursor_events(!take).is_ok() {
                        taking = take;
                    }
                }
            }
            std::thread::sleep(HIT_INTERVAL);
        }
    });
}

/// Creates the window on first use and moves it to the display the pointer is on. Blocking:
/// reading the pointer position waits on the event loop, so this must not run on it.
pub fn prepare(app: &AppHandle) {
    if let Err(error) = place_window(app) {
        // The overlay is a courtesy: listening goes on without it.
        debug_log("voice", "overlay_error", error);
    }
}

/// Like `prepare`, but on the primary display: the one the voice turn's screenshot shows, which
/// marks drawn over the screen must line up with. Blocking, like `prepare`.
pub fn prepare_primary(app: &AppHandle) {
    let placed = app
        .primary_monitor()
        .map_err(|e| e.to_string())
        .and_then(|monitor| monitor.ok_or_else(|| "No display.".to_string()))
        .and_then(|monitor| place_on(app, &monitor));
    if let Err(error) = placed {
        debug_log("voice", "overlay_error", error);
    }
}

fn place_window(app: &AppHandle) -> Result<(), String> {
    // Marks on screen pin the overlay to the display they were drawn for.
    if super::drawing::is_showing() {
        let primary = app.primary_monitor().map_err(|e| e.to_string())?.ok_or_else(|| "No display.".to_string())?;
        return place_on(app, &primary);
    }
    place_on(app, &monitor_under_pointer(app)?)
}

fn place_on(app: &AppHandle, monitor: &tauri::Monitor) -> Result<(), String> {
    let scale = monitor.scale_factor();
    let (position, size) = (monitor.position(), monitor.size());
    *STAGE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
        Some(Stage { x: position.x as f64, y: position.y as f64, scale });
    let x = position.x as f64 / scale;
    let y = position.y as f64 / scale;
    let width = size.width as f64 / scale;
    let height = size.height as f64 / scale;

    match app.get_webview_window(STAGE_LABEL) {
        Some(stage) => reposition(&stage, x, y, width, height),
        None => {
            let stage = overlay_window(app, x, y, width, height)?;
            stage.set_ignore_cursor_events(true).map_err(|e| e.to_string())
        }
    }
}

fn monitor_under_pointer(app: &AppHandle) -> Result<tauri::Monitor, String> {
    let primary = || app.primary_monitor().map_err(|e| e.to_string())?.ok_or_else(|| "No display.".to_string());
    let Ok(pointer) = app.cursor_position() else { return primary() };
    let monitors = app.available_monitors().map_err(|e| e.to_string())?;
    let found = monitors.into_iter().find(|monitor| {
        let (origin, size) = (monitor.position(), monitor.size());
        pointer.x >= origin.x as f64
            && pointer.y >= origin.y as f64
            && pointer.x < origin.x as f64 + size.width as f64
            && pointer.y < origin.y as f64 + size.height as f64
    });
    match found {
        Some(monitor) => Ok(monitor),
        None => primary(),
    }
}

/// Moving and resizing a window doesn't activate it, unlike showing one.
fn reposition(window: &WebviewWindow, x: f64, y: f64, width: f64, height: f64) -> Result<(), String> {
    window.set_position(tauri::LogicalPosition::new(x, y)).map_err(|e| e.to_string())?;
    window.set_size(tauri::LogicalSize::new(width, height)).map_err(|e| e.to_string())?;
    Ok(())
}

fn overlay_window(app: &AppHandle, x: f64, y: f64, width: f64, height: f64) -> Result<WebviewWindow, String> {
    WebviewWindowBuilder::new(app, STAGE_LABEL, WebviewUrl::App("voice.html".into()))
        .title("Aloe is listening")
        .position(x, y)
        .inner_size(width, height)
        .transparent(true)
        .decorations(false)
        .shadow(false)
        .resizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        // Shown in screen shares and screenshots, except Aloe's own (see `own_capture`).
        .content_protected(captures_running())
        .focused(false)
        .visible(true)
        .build()
        .map_err(|e| e.to_string())
}

/// Aloe's own screen captures running, and when the overlay was last taken out of captures.
static OWN_CAPTURES: Mutex<(usize, Option<Instant>)> = Mutex::new((0, None));
/// How long the system may take to stop drawing a window into captures once told to.
pub(crate) const CAPTURE_SETTLE: Duration = Duration::from_millis(80);

/// Whether one of Aloe's own captures has the overlay out of captures right now.
pub(crate) fn captures_running() -> bool {
    OWN_CAPTURES.lock().unwrap_or_else(std::sync::PoisonError::into_inner).0 > 0
}

fn set_protected(app: &AppHandle, protected: bool) {
    if let Some(window) = app.get_webview_window(STAGE_LABEL) {
        let _ = window.set_content_protected(protected);
    }
}

/// While held, the overlay is kept out of screen captures; dropping it puts the overlay back.
pub struct OwnCapture(AppHandle);

impl Drop for OwnCapture {
    fn drop(&mut self) {
        let mut captures = OWN_CAPTURES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        captures.0 = captures.0.saturating_sub(1);
        if captures.0 == 0 {
            captures.1 = None;
            set_protected(&self.0, false);
        }
    }
}

/// For Aloe's own screenshots (a voice turn's picture, placing marks, computer use): the overlay
/// shows on screen shares and the user's screenshots, but Aloe must see the screen beneath it, not
/// its own marks or island. Hold the guard for the length of the capture. Overlapping captures
/// share one hiding; each waits until it has taken effect.
pub async fn own_capture(app: &AppHandle) -> OwnCapture {
    let wait = {
        let mut captures = OWN_CAPTURES.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        captures.0 += 1;
        let since = *captures.1.get_or_insert_with(|| {
            set_protected(app, true);
            Instant::now()
        });
        CAPTURE_SETTLE.saturating_sub(since.elapsed())
    };
    // Cancellation during the settle delay must release this capture's reference too.
    let capture = OwnCapture(app.clone());
    if !wait.is_zero() {
        tokio::time::sleep(wait).await;
    }
    capture
}
