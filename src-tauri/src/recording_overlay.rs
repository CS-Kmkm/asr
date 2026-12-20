use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::Duration;

use serde::Serialize;
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder,
};

use crate::types::AppPhase;

const WINDOW_LABEL: &str = "recording-overlay";
/// Wide enough for the label, the waveform, and the cancel button.
const RECORDING_WIDTH: f64 = 244.0;
/// Adds Voice Translate's target-language control.
const TRANSLATION_WIDTH: f64 = 344.0;
const RECORDING_HEIGHT: f64 = 48.0;
const NOTICE_WIDTH: f64 = 380.0;
const NOTICE_HEIGHT: f64 = 72.0;
const NOTICE_DURATION: Duration = Duration::from_secs(5);
const CONFIRMATION_DURATION: Duration = Duration::from_millis(1_200);
pub(crate) const DICTATION_INSERTED: &str = "dictation_inserted";
/// Failure and warning sentences are longer than insertion outcomes; the
/// overlay wraps them over up to three lines.
const MESSAGE_NOTICE_WIDTH: f64 = 420.0;
const MESSAGE_NOTICE_HEIGHT: f64 = 92.0;
/// Transparent gutter on all four sides so the floating drop shadow renders
/// unclipped inside the window. Matches `.recording-overlay-body` padding.
const SHADOW_PAD: f64 = 12.0;
/// Distance from the visible HUD card's bottom edge to the work area bottom.
const BOTTOM_MARGIN: f64 = 24.0;
/// A refused hotkey press is flashed inside the live view this long.
const HINT_DURATION: Duration = Duration::from_secs(3);
/// A live notice (for example the microphone fallback) widens the live view
/// so its sentence is readable next to the waveform, for this long.
const LIVE_NOTICE_WIDTH: f64 = MESSAGE_NOTICE_WIDTH;
const LIVE_NOTICE_DURATION: Duration = Duration::from_secs(6);
/// The Smart Dictate/Edit route label (for example "copy only (IME
/// conversion open)") is longer than the recording label, so the live view
/// is widened while the overlay shows it. Matches `SMART_ROUTE_MS` in
/// `RecordingOverlay.tsx`.
pub(crate) const SMART_ROUTE_DURATION: Duration = Duration::from_millis(2_500);
/// A take with live recognition shows its partial text as a two-line
/// subtitle under the recording controls. The size holds from recording
/// start through processing, so the window never grows when text arrives.
const SUBTITLE_WIDTH: f64 = 360.0;
const SUBTITLE_HEIGHT: f64 = 88.0;

/// Advanced by every phase change and notice. A notice timer hides the window
/// only if nothing replaced its notice, so it never hides a later recording.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// The failed take offered by the current notice, or zero when unavailable.
static RECOVERY_OPERATION: AtomicU64 = AtomicU64::new(0);
/// Whether the live view shows Voice Translate's target-language control.
static TRANSLATION_CONTROL: AtomicBool = AtomicBool::new(false);
/// Whether the live view (not a notice) is showing.
static LIVE: AtomicBool = AtomicBool::new(false);
/// Whether the live view is widened for a live notice. Every phase change
/// ends it.
static LIVE_NOTICE: AtomicBool = AtomicBool::new(false);
/// Advanced by every widening, so only the latest widening's timer shrinks
/// the live view back (a shorter Smart label never cuts a live notice short).
static WIDENING: AtomicU64 = AtomicU64::new(0);
/// The next live phase opens widened for the Smart route label, so the
/// window appears at that size instead of growing right after it is shown.
static SMART_ROUTE_RESERVED: AtomicBool = AtomicBool::new(false);
/// Whether this take's live view reserves room for live subtitles. A new
/// recording or the end of a take clears it.
static SUBTITLES: AtomicBool = AtomicBool::new(false);
/// The window handle of the session's captured target (0 for none). The
/// overlay is placed on that window's monitor.
static ANCHOR: AtomicI64 = AtomicI64::new(0);
type PhysicalPlacement = ((i32, i32), (u32, u32));

/// Last applied physical `(position, size)` while the overlay is visible.
/// Cleared on hide so display changes always re-apply cleanly.
static LAST_PLACEMENT: std::sync::Mutex<Option<PhysicalPlacement>> = std::sync::Mutex::new(None);
/// Monotonic epoch incremented on hide so a concurrent background `place()`
/// never repopulates the cache after the overlay was hidden.
static PLACEMENT_EPOCH: AtomicU64 = AtomicU64::new(0);

fn clear_placement_cache() {
    PLACEMENT_EPOCH.fetch_add(1, Ordering::AcqRel);
    if let Ok(mut guard) = LAST_PLACEMENT.lock() {
        *guard = None;
    }
}

/// Places the overlay on the monitor of the window a session targets.
pub(crate) fn set_anchor(window_handle: isize) {
    ANCHOR.store(window_handle as i64, Ordering::Release);
}

/// Anchors to the foreground window (or the primary monitor when there is
/// none) until a session captures its own target, so a press that fails
/// early, a take without a target, or a History Retry started from the main
/// window reports on the monitor the user is working on. The overlay is
/// never focusable, so it is never the foreground window.
pub(crate) fn anchor_to_foreground() {
    ANCHOR.store(foreground_window().unwrap_or(0) as i64, Ordering::Release);
}

#[cfg(target_os = "windows")]
fn foreground_window() -> Option<isize> {
    let window = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
    (!window.is_invalid()).then_some(window.0 as isize)
}

#[cfg(not(target_os = "windows"))]
fn foreground_window() -> Option<isize> {
    None
}

pub(crate) fn create(app: &AppHandle) -> tauri::Result<()> {
    let (initial_width, initial_height) = window_size((RECORDING_WIDTH, RECORDING_HEIGHT));
    let window = WebviewWindowBuilder::new(app, WINDOW_LABEL, WebviewUrl::App("index.html".into()))
        .title("Recording")
        .inner_size(initial_width, initial_height)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .closable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focusable(false)
        .visible(false)
        .build()?;

    // Notices are click-through. The live view takes pointer events for its
    // cancel button (and Voice Translate's language control); the window is
    // never focusable, so a click does not activate it.
    window.set_ignore_cursor_events(true)?;
    place(&window, (RECORDING_WIDTH, RECORDING_HEIGHT))
}

/// How the overlay presents a published phase.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PhaseView {
    /// The live recording or processing view.
    Live,
    /// The phase's message as a notice: an Error must not just disappear,
    /// since the overlay is often the only visible surface.
    Notice(NoticeSeverity),
    Hidden,
}

pub(crate) fn phase_view(phase: &AppPhase) -> PhaseView {
    match phase {
        AppPhase::Recording | AppPhase::Processing | AppPhase::Injecting => PhaseView::Live,
        AppPhase::Error => PhaseView::Notice(NoticeSeverity::Failure),
        AppPhase::Idle | AppPhase::Completed => PhaseView::Hidden,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum NoticeSeverity {
    /// The operation failed; nothing was inserted.
    Failure,
    /// The operation completed with a degraded result.
    Warning,
}

/// How long a message notice stays up. Failures explain what to do next, so
/// they stay longer than an insertion outcome.
pub(crate) fn notice_duration(severity: NoticeSeverity) -> Duration {
    match severity {
        NoticeSeverity::Failure => Duration::from_secs(8),
        NoticeSeverity::Warning => Duration::from_secs(6),
    }
}

/// Presents a published phase and its message (see `phase_view`).
pub(crate) fn publish(app: &AppHandle, phase: &AppPhase, message: &str) {
    match phase_view(phase) {
        PhaseView::Notice(severity) => show_message_notice(app, severity, message),
        PhaseView::Live | PhaseView::Hidden => set_phase(app, phase),
    }
}

pub(crate) fn set_phase(app: &AppHandle, phase: &AppPhase) {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    RECOVERY_OPERATION.store(0, Ordering::Release);
    let Some(window) = app.get_webview_window(WINDOW_LABEL) else {
        return;
    };

    let live = phase_view(phase) == PhaseView::Live;
    LIVE.store(live, Ordering::Release);
    let smart_route = SMART_ROUTE_RESERVED.swap(false, Ordering::AcqRel) && live;
    LIVE_NOTICE.store(smart_route, Ordering::Release);
    if !keeps_subtitles(phase) {
        SUBTITLES.store(false, Ordering::Release);
    }
    if live {
        let _ = window.set_ignore_cursor_events(click_through(phase));
        // Recalculate whenever shown in case display layout, DPI, or the
        // recording/processing window size changed.
        let _ = place(&window, current_live_size());
        let _ = window.show();
        if smart_route {
            shrink_after(app, SMART_ROUTE_DURATION);
        }
    } else {
        let _ = window.hide();
        clear_placement_cache();
    }
}

/// Only the phases of the take whose recording reserved subtitles keep their
/// room; a finished take never passes them on.
fn keeps_subtitles(phase: &AppPhase) -> bool {
    matches!(
        phase,
        AppPhase::Recording | AppPhase::Processing | AppPhase::Injecting
    )
}

/// Decides, before a recording is shown, whether its live view has room for
/// subtitles, so the window appears at its final size instead of growing
/// right after it is shown. Every recording start sets it explicitly.
pub(crate) fn reserve_live_subtitles(reserved: bool) {
    SUBTITLES.store(reserved, Ordering::Release);
}

/// Gives the showing recording view room for live subtitles for the rest of
/// the take and clears any subtitle left in the overlay.
pub(crate) fn enable_live_subtitles(app: &AppHandle) {
    SUBTITLES.store(true, Ordering::Release);
    show_live_subtitle(app, "");
    if !LIVE.load(Ordering::Acquire) {
        return;
    }
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = place(&window, current_live_size());
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct LiveSubtitle<'a> {
    text: &'a str,
}

/// Sends the current live text, possibly empty after a retraction, to the
/// overlay window only. It is recognized speech: never log or broadcast it.
pub(crate) fn show_live_subtitle(app: &AppHandle, text: &str) {
    let _ = app.emit_to(WINDOW_LABEL, "live-subtitle", LiveSubtitle { text });
}

/// Whether the overlay lets clicks through to the window below. Only views
/// with a control (the cancel button while recording or processing, and
/// Voice Translate's language control) take pointer events.
pub(crate) fn click_through(phase: &AppPhase) -> bool {
    !matches!(phase, AppPhase::Recording | AppPhase::Processing)
}

/// How a hotkey press refused while a session runs is reported.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BusyPresentation {
    /// Flashed inside the live view, which keeps its size and controls.
    Inline,
    /// A warning notice, when no live view is showing.
    Notice,
}

pub(crate) fn busy_presentation(live_view_showing: bool) -> BusyPresentation {
    if live_view_showing {
        BusyPresentation::Inline
    } else {
        BusyPresentation::Notice
    }
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Hint<'a> {
    message: &'a str,
    duration_ms: u64,
}

/// Reports a refused hotkey press (another mode is recording) without
/// replacing the recording's live view: a notice would hide it once its
/// timer ends while the recording continues.
pub(crate) fn show_busy(app: &AppHandle, message: &str) {
    match busy_presentation(LIVE.load(Ordering::Acquire)) {
        BusyPresentation::Inline => {
            let _ = app.emit_to(
                WINDOW_LABEL,
                "overlay-hint",
                Hint {
                    message,
                    duration_ms: HINT_DURATION.as_millis() as u64,
                },
            );
        }
        BusyPresentation::Notice => show_message_notice(app, NoticeSeverity::Warning, message),
    }
}

/// Shows a sentence inside the showing live view for `LIVE_NOTICE_DURATION`
/// without replacing it, widening the view so the sentence is readable. The
/// recording (and its cancel button) stays as is; the next phase change
/// restores the normal size. Without a live view it is a warning notice.
pub(crate) fn show_live_notice(app: &AppHandle, message: &str) {
    if busy_presentation(LIVE.load(Ordering::Acquire)) == BusyPresentation::Notice {
        show_message_notice(app, NoticeSeverity::Warning, message);
        return;
    }
    let Some(window) = app.get_webview_window(WINDOW_LABEL) else {
        return;
    };
    widen_live_view(app, &window, LIVE_NOTICE_DURATION);
    let _ = app.emit_to(
        WINDOW_LABEL,
        "overlay-hint",
        Hint {
            message,
            duration_ms: LIVE_NOTICE_DURATION.as_millis() as u64,
        },
    );
}

/// Opens the next live phase widened while the overlay names the Smart
/// Dictate/Edit route, so the label is readable next to the waveform. Call
/// it before the recording phase is published.
pub(crate) fn reserve_smart_route() {
    SMART_ROUTE_RESERVED.store(true, Ordering::Release);
}

/// Widens the live view for `duration`. The next phase change, or the
/// timer of the latest widening within the same phase, restores its size.
fn widen_live_view(app: &AppHandle, window: &tauri::WebviewWindow, duration: Duration) {
    LIVE_NOTICE.store(true, Ordering::Release);
    let _ = place(window, current_live_size());
    shrink_after(app, duration);
}

/// Restores the normal live size after `duration`, unless the phase changed
/// or a later widening took over.
fn shrink_after(app: &AppHandle, duration: Duration) {
    let generation = GENERATION.load(Ordering::Acquire);
    let widening = WIDENING.fetch_add(1, Ordering::AcqRel) + 1;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(duration).await;
        let handle = app.clone();
        // Like a notice timer: only the same live phase is shrunk back.
        let _ = app.run_on_main_thread(move || {
            if is_latest_widening(generation, widening) && LIVE_NOTICE.swap(false, Ordering::AcqRel)
            {
                if let Some(window) = handle.get_webview_window(WINDOW_LABEL) {
                    let _ = place(&window, current_live_size());
                }
            }
        });
    });
}

fn is_latest_widening(generation: u64, widening: u64) -> bool {
    GENERATION.load(Ordering::Acquire) == generation && WIDENING.load(Ordering::Acquire) == widening
}

/// The live view's logical size.
fn live_size(translation_control: bool, live_notice: bool, subtitles: bool) -> (f64, f64) {
    let width = if translation_control {
        TRANSLATION_WIDTH
    } else {
        RECORDING_WIDTH
    };
    let width = if subtitles {
        width.max(SUBTITLE_WIDTH)
    } else {
        width
    };
    let width = if live_notice {
        width.max(LIVE_NOTICE_WIDTH)
    } else {
        width
    };
    let height = if subtitles {
        SUBTITLE_HEIGHT
    } else {
        RECORDING_HEIGHT
    };
    (width, height)
}

fn current_live_size() -> (f64, f64) {
    live_size(
        TRANSLATION_CONTROL.load(Ordering::Acquire),
        LIVE_NOTICE.load(Ordering::Acquire),
        SUBTITLES.load(Ordering::Acquire),
    )
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct InsertionNotice<'a> {
    outcome: &'a str,
    detail: Option<&'a str>,
    duration_ms: u64,
    recovery_operation_id: Option<u64>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct MessageNotice<'a> {
    severity: NoticeSeverity,
    /// A fixed backend sentence; the overlay localizes known ones.
    message: &'a str,
    duration_ms: u64,
}

/// Shows an insertion outcome without taking the target's focus. A confirmed
/// dictation uses the same footprint as the compact recording view.
pub(crate) fn show_insertion_notice(app: &AppHandle, outcome: &str, detail: Option<&str>) {
    insertion_notice(app, outcome, detail, None);
}

pub(crate) fn show_failed_insertion(
    app: &AppHandle,
    detail: Option<&str>,
    clipboard_lost: bool,
    operation_id: u64,
) {
    insertion_notice(
        app,
        crate::injection::notice_outcome("insertion_failed", clipboard_lost),
        detail,
        Some(operation_id),
    );
}

pub(crate) fn offers_recovery(operation_id: u64) -> bool {
    operation_id != 0 && RECOVERY_OPERATION.load(Ordering::Acquire) == operation_id
}

fn insertion_notice(
    app: &AppHandle,
    outcome: &str,
    detail: Option<&str>,
    recovery_operation_id: Option<u64>,
) {
    let (size, duration) = if recovery_operation_id.is_some() {
        (
            (MESSAGE_NOTICE_WIDTH, MESSAGE_NOTICE_HEIGHT),
            notice_duration(NoticeSeverity::Failure),
        )
    } else if outcome == DICTATION_INSERTED {
        ((RECORDING_WIDTH, RECORDING_HEIGHT), CONFIRMATION_DURATION)
    } else {
        ((NOTICE_WIDTH, NOTICE_HEIGHT), NOTICE_DURATION)
    };
    show_notice(app, size, duration, recovery_operation_id, |app| {
        let _ = app.emit_to(
            WINDOW_LABEL,
            "insertion-notice",
            InsertionNotice {
                outcome,
                detail,
                duration_ms: duration.as_millis() as u64,
                recovery_operation_id,
            },
        );
    });
}

/// Shows a failure or warning sentence for `notice_duration`, so hotkey
/// workflows report their outcome while the main window stays hidden.
pub(crate) fn show_message_notice(app: &AppHandle, severity: NoticeSeverity, message: &str) {
    let duration = notice_duration(severity);
    show_notice(
        app,
        (MESSAGE_NOTICE_WIDTH, MESSAGE_NOTICE_HEIGHT),
        duration,
        None,
        |app| {
            let _ = app.emit_to(
                WINDOW_LABEL,
                "overlay-message",
                MessageNotice {
                    severity,
                    message,
                    duration_ms: duration.as_millis() as u64,
                },
            );
        },
    );
}

fn show_notice(
    app: &AppHandle,
    (width, height): (f64, f64),
    duration: Duration,
    recovery_operation_id: Option<u64>,
    emit: impl FnOnce(&AppHandle),
) {
    let Some(window) = app.get_webview_window(WINDOW_LABEL) else {
        return;
    };
    let generation = GENERATION.fetch_add(1, Ordering::AcqRel) + 1;
    RECOVERY_OPERATION.store(recovery_operation_id.unwrap_or(0), Ordering::Release);
    LIVE.store(false, Ordering::Release);
    // A notice ends the take's live view; a later retry starts compact.
    SUBTITLES.store(false, Ordering::Release);
    emit(app);
    let _ = window.set_ignore_cursor_events(recovery_operation_id.is_none());
    let _ = place(&window, (width, height));
    let _ = window.show();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(duration).await;
        let handle = app.clone();
        // Window commands run in order on the main thread. Checking there
        // means a phase change either precedes this check (no hide) or its
        // show is queued after this hide.
        let _ = app.run_on_main_thread(move || {
            if GENERATION.load(Ordering::Acquire) == generation {
                if let Some(operation_id) = recovery_operation_id {
                    let _ = RECOVERY_OPERATION.compare_exchange(
                        operation_id,
                        0,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    );
                }
                if let Some(window) = handle.get_webview_window(WINDOW_LABEL) {
                    let _ = window.hide();
                    clear_placement_cache();
                }
            }
        });
    });
}

/// Shows or hides Voice Translate's target-language control in the live
/// view. A notice or hidden overlay keeps its size until the next live phase.
pub(crate) fn set_interactive(app: &AppHandle, translation_control: bool) {
    TRANSLATION_CONTROL.store(translation_control, Ordering::Release);
    if !LIVE.load(Ordering::Acquire) {
        return;
    }
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = place(&window, current_live_size());
    }
}

/// Sizes and moves the overlay to the bottom center of the anchor's monitor.
/// The size is converted with that monitor's scale and applied after the
/// move, so a first show on a monitor with a different DPI does not keep the
/// previous monitor's scale (and drift off center).
fn place(window: &WebviewWindow, logical_size: (f64, f64)) -> tauri::Result<()> {
    let target = match ANCHOR.load(Ordering::Acquire) {
        0 => None,
        handle => monitor_of_window(handle as isize),
    };
    let monitor = match target {
        Some(target) => {
            let mut monitors = window.available_monitors()?;
            let bounds: Vec<Rect> = monitors
                .iter()
                .map(|monitor| Rect {
                    x: monitor.position().x,
                    y: monitor.position().y,
                    width: monitor.size().width,
                    height: monitor.size().height,
                })
                .collect();
            select_monitor(&bounds, target).map(|index| monitors.swap_remove(index))
        }
        None => None,
    };
    let Some(monitor) =
        monitor.map_or_else(|| window.primary_monitor(), |monitor| Ok(Some(monitor)))?
    else {
        return Ok(());
    };
    let work_area = monitor.work_area();
    let (position, size) = placement(
        Rect {
            x: work_area.position.x,
            y: work_area.position.y,
            width: work_area.size.width,
            height: work_area.size.height,
        },
        monitor.scale_factor(),
        logical_size,
    );
    let epoch = PLACEMENT_EPOCH.load(Ordering::Acquire);
    if LAST_PLACEMENT
        .lock()
        .is_ok_and(|guard| *guard == Some((position, size)))
    {
        return Ok(());
    }
    // Never hold `LAST_PLACEMENT` across Win32/Tauri window calls: they
    // dispatch synchronously to the main UI thread, which also calls
    // `place()` and `clear_placement_cache()`.
    window.set_position(PhysicalPosition::new(position.0, position.1))?;
    window.set_size(PhysicalSize::new(size.0, size.1))?;
    if let Ok(mut guard) = LAST_PLACEMENT.lock() {
        if PLACEMENT_EPOCH.load(Ordering::Acquire) == epoch {
            *guard = Some((position, size));
        }
    }
    Ok(())
}

/// Adds the transparent shadow gutter on all four sides of a HUD size.
fn window_size((width, height): (f64, f64)) -> (f64, f64) {
    (width + SHADOW_PAD * 2.0, height + SHADOW_PAD * 2.0)
}

/// The physical position and size of a `logical_size` HUD card (padded by
/// `SHADOW_PAD` on all four sides for its drop shadow) centered at the bottom
/// of `work_area`, with the visible card `BOTTOM_MARGIN` above its edge. The
/// overlay never leaves the work area: on a narrow or short one (high DPI, a
/// large taskbar) it is shrunk to fit and, when the margin does not fit,
/// pinned to the work area's top. An invalid scale factor counts as 100%.
fn placement(
    work_area: Rect,
    scale_factor: f64,
    hud_size: (f64, f64),
) -> ((i32, i32), (u32, u32)) {
    let scale_factor = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let (width, height) = window_size(hud_size);
    // At least one pixel, unless the work area itself is empty.
    let physical = |length: f64, limit: u32| {
        ((length * scale_factor).round() as u32).clamp(limit.min(1), limit)
    };
    let width = physical(width, work_area.width);
    let height = physical(height, work_area.height);
    let bottom_margin = ((BOTTOM_MARGIN - SHADOW_PAD).max(0.0) * scale_factor).round() as i64;
    let x = i64::from(work_area.x) + i64::from((work_area.width - width) / 2);
    let bottom = i64::from(work_area.y) + i64::from(work_area.height);
    let y = bottom
        .saturating_sub(i64::from(height))
        .saturating_sub(bottom_margin)
        .max(i64::from(work_area.y));
    let to_i32 = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    ((to_i32(x), to_i32(y)), (width, height))
}

/// A physical-pixel rectangle in virtual-screen coordinates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Rect {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

impl Rect {
    fn overlap_area(&self, other: &Rect) -> i64 {
        let overlap = |start: i32, length: u32, other_start: i32, other_length: u32| {
            let end = (i64::from(start) + i64::from(length))
                .min(i64::from(other_start) + i64::from(other_length));
            (end - i64::from(start.max(other_start))).max(0)
        };
        overlap(self.x, self.width, other.x, other.width)
            * overlap(self.y, self.height, other.y, other.height)
    }
}

impl Rect {
    /// Squared distance between the closest points of two rectangles.
    fn gap(&self, other: &Rect) -> i64 {
        let axis = |start: i32, length: u32, other_start: i32, other_length: u32| {
            let end = i64::from(start) + i64::from(length);
            let other_end = i64::from(other_start) + i64::from(other_length);
            (i64::from(other_start) - end)
                .max(i64::from(start) - other_end)
                .max(0)
        };
        let dx = axis(self.x, self.width, other.x, other.width);
        let dy = axis(self.y, self.height, other.y, other.height);
        dx * dx + dy * dy
    }
}

/// The monitor that shows most of `target`, or the nearest one when it shows
/// none of it, like `MonitorFromWindow(MONITOR_DEFAULTTONEAREST)`. `None`
/// only when there is no monitor.
fn select_monitor(monitors: &[Rect], target: Rect) -> Option<usize> {
    let overlapping = monitors
        .iter()
        .enumerate()
        .map(|(index, monitor)| (index, monitor.overlap_area(&target)))
        .filter(|(_, area)| *area > 0)
        .max_by_key(|(index, area)| (*area, std::cmp::Reverse(*index)))
        .map(|(index, _)| index);
    overlapping.or_else(|| {
        monitors
            .iter()
            .enumerate()
            .min_by_key(|(index, monitor)| (monitor.gap(&target), *index))
            .map(|(index, _)| index)
    })
}

/// The bounds of the monitor Windows associates with the window: the one
/// showing most of it, or the nearest one. A minimized window uses its
/// restored position, so it is not sent to the primary monitor.
#[cfg(target_os = "windows")]
fn monitor_of_window(handle: isize) -> Option<Rect> {
    use windows::Win32::{
        Foundation::HWND,
        Graphics::Gdi::{
            GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
        },
    };
    let monitor = unsafe {
        MonitorFromWindow(
            HWND(handle as *mut core::ffi::c_void),
            MONITOR_DEFAULTTONEAREST,
        )
    };
    if monitor.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return None;
    }
    let bounds = info.rcMonitor;
    Some(Rect {
        x: bounds.left,
        y: bounds.top,
        width: u32::try_from(bounds.right - bounds.left).ok()?,
        height: u32::try_from(bounds.bottom - bounds.top).ok()?,
    })
}

#[cfg(not(target_os = "windows"))]
fn monitor_of_window(_: isize) -> Option<Rect> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_error_phase_is_shown_as_a_failure_notice_instead_of_hiding() {
        assert_eq!(
            phase_view(&AppPhase::Error),
            PhaseView::Notice(NoticeSeverity::Failure)
        );
        for live in [
            AppPhase::Recording,
            AppPhase::Processing,
            AppPhase::Injecting,
        ] {
            assert_eq!(phase_view(&live), PhaseView::Live);
        }
        // Success and cancellation need no notice: the text appeared, or the
        // user asked for nothing to happen.
        assert_eq!(phase_view(&AppPhase::Completed), PhaseView::Hidden);
        assert_eq!(phase_view(&AppPhase::Idle), PhaseView::Hidden);
    }

    #[test]
    fn the_live_view_makes_room_for_the_cancel_button_and_language_control() {
        let (recording, height) = live_size(false, false, false);
        let (translating, _) = live_size(true, false, false);
        assert_eq!(height, RECORDING_HEIGHT);
        assert!(recording >= 200.0);
        assert!(translating > recording);
    }

    #[test]
    fn a_live_notice_widens_the_live_view_without_changing_its_height() {
        for translation_control in [false, true] {
            for subtitles in [false, true] {
                let (normal, height) = live_size(translation_control, false, subtitles);
                let (widened, widened_height) = live_size(translation_control, true, subtitles);
                assert_eq!(widened_height, height);
                assert!(widened > normal);
                assert_eq!(widened, LIVE_NOTICE_WIDTH);
            }
        }
        assert!(LIVE_NOTICE_DURATION > HINT_DURATION);
    }

    #[test]
    fn live_subtitles_add_a_fixed_text_row_without_hiding_the_controls() {
        for translation_control in [false, true] {
            let (width, height) = live_size(translation_control, false, false);
            let (subtitle_width, subtitle_height) = live_size(translation_control, false, true);
            assert_eq!(height, RECORDING_HEIGHT);
            assert_eq!(subtitle_height, SUBTITLE_HEIGHT);
            assert!(subtitle_height > height);
            assert!(subtitle_width >= width);
        }
        assert_eq!(live_size(false, false, true).0, SUBTITLE_WIDTH);
    }

    #[test]
    fn subtitle_room_lasts_only_through_its_own_take() {
        // Recognition after stop keeps the recording's size, so the last
        // live text does not move while the final result is prepared.
        assert!(keeps_subtitles(&AppPhase::Processing));
        assert!(keeps_subtitles(&AppPhase::Injecting));
        // The recording that reserved the room keeps it, and a finished or
        // cancelled take never passes it on; each start reserves explicitly.
        assert!(keeps_subtitles(&AppPhase::Recording));
        for phase in [AppPhase::Idle, AppPhase::Completed, AppPhase::Error] {
            assert!(!keeps_subtitles(&phase));
        }
    }

    #[test]
    fn the_overlay_follows_the_monitor_that_shows_most_of_the_target() {
        let primary = Rect {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        };
        let left = Rect {
            x: -2560,
            y: -360,
            width: 2560,
            height: 1440,
        };
        let monitors = [primary, left];
        let window = |x, y, width, height| Rect {
            x,
            y,
            width,
            height,
        };
        assert_eq!(
            select_monitor(&monitors, window(100, 100, 800, 600)),
            Some(0)
        );
        assert_eq!(
            select_monitor(&monitors, window(-2000, 0, 800, 600)),
            Some(1)
        );
        // A maximized window overhangs its monitor's edges by a few pixels.
        assert_eq!(
            select_monitor(&monitors, window(-2568, -368, 2576, 1456)),
            Some(1)
        );
        // Straddling: the larger share wins.
        assert_eq!(
            select_monitor(&monitors, window(-300, 100, 800, 600)),
            Some(0)
        );
        assert_eq!(
            select_monitor(&monitors, window(-500, 100, 800, 600)),
            Some(1)
        );
        // Off every monitor: the nearest one, not the primary.
        assert_eq!(
            select_monitor(&monitors, window(-3000, 2000, 100, 100)),
            Some(1)
        );
        assert_eq!(
            select_monitor(&monitors, window(2500, 500, 100, 100)),
            Some(0)
        );
        // Windows reports the monitor's own bounds, which select themselves.
        assert_eq!(select_monitor(&monitors, left), Some(1));
        assert_eq!(select_monitor(&[], window(0, 0, 10, 10)), None);
    }

    #[test]
    fn placement_uses_the_target_monitors_scale() {
        let work_area = Rect {
            x: -2560,
            y: -360,
            width: 2560,
            height: 1400,
        };
        // 244x48 HUD + 12px gutter = 268x72 logical.
        // At 150%: 402x108 physical, window bottom margin 18px (card 36px).
        assert_eq!(
            placement(work_area, 1.5, (RECORDING_WIDTH, RECORDING_HEIGHT)),
            ((-2560 + 1079, -360 + 1400 - 108 - 18), (402, 108))
        );
        // At 100%: 268x72 physical, window bottom margin 12px (card 24px).
        assert_eq!(
            placement(work_area, 1.0, (RECORDING_WIDTH, RECORDING_HEIGHT)),
            ((-2560 + 1146, -360 + 1400 - 72 - 12), (268, 72))
        );
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// The overlay lies entirely inside the work area.
    fn assert_inside(work_area: Rect, ((x, y), (width, height)): ((i32, i32), (u32, u32))) {
        let end = |start: i32, length: u32| i64::from(start) + i64::from(length);
        assert!(x >= work_area.x && y >= work_area.y);
        assert!(end(x, width) <= end(work_area.x, work_area.width));
        assert!(end(y, height) <= end(work_area.y, work_area.height));
    }

    #[test]
    fn placement_converts_fractional_and_high_dpi_scales() {
        // 125%: (244+24)x(48+24) = 268x72 -> 335x90 physical, 15px window margin (30px card margin).
        let work_area = rect(0, 0, 1920, 1040);
        let placed = placement(work_area, 1.25, (RECORDING_WIDTH, RECORDING_HEIGHT));
        assert_eq!(placed, ((792, 1040 - 90 - 15), (335, 90)));
        assert_inside(work_area, placed);
        // 175%: 268x72 -> 469x126 physical, 21px window margin (42px card margin).
        let work_area = rect(0, 0, 3840, 2080);
        let placed = placement(work_area, 1.75, (RECORDING_WIDTH, RECORDING_HEIGHT));
        assert_eq!(placed, ((1685, 2080 - 126 - 21), (469, 126)));
        assert_inside(work_area, placed);
        // 200% with Voice Translate's width: (344+24)x(48+24) = 368x72 -> 736x144 physical, 24px window margin (48px card margin).
        let work_area = rect(0, 0, 3840, 2088);
        let placed = placement(work_area, 2.0, (TRANSLATION_WIDTH, RECORDING_HEIGHT));
        assert_eq!(placed, ((1552, 2088 - 144 - 24), (736, 144)));
        assert_inside(work_area, placed);
    }

    #[test]
    fn placement_respects_a_work_area_moved_by_a_top_or_left_taskbar() {
        let top_taskbar = rect(0, 48, 1920, 1032);
        let placed = placement(top_taskbar, 1.0, (RECORDING_WIDTH, RECORDING_HEIGHT));
        assert_eq!(placed, ((826, 48 + 1032 - 72 - 12), (268, 72)));
        assert_inside(top_taskbar, placed);

        let left_taskbar = rect(62, 0, 1858, 1080);
        let placed = placement(left_taskbar, 1.0, (RECORDING_WIDTH, RECORDING_HEIGHT));
        assert_eq!(placed, ((62 + 795, 1080 - 72 - 12), (268, 72)));
        assert_inside(left_taskbar, placed);
    }

    #[test]
    fn placement_shrinks_the_overlay_to_a_narrow_work_area() {
        // (420+24) logical at 200% is 888 physical, wider than the work area.
        // (92+24) logical at 200% is 232 physical, 24px window margin.
        let work_area = rect(100, 0, 500, 1000);
        let placed = placement(
            work_area,
            2.0,
            (MESSAGE_NOTICE_WIDTH, MESSAGE_NOTICE_HEIGHT),
        );
        assert_eq!(placed, ((100, 1000 - 232 - 24), (500, 232)));
        assert_inside(work_area, placed);
    }

    #[test]
    fn placement_never_rises_above_a_short_work_area() {
        // Taller than the work area: shrunk to it and pinned to its top.
        let work_area = rect(0, 200, 1920, 100);
        let placed = placement(
            work_area,
            1.5,
            (MESSAGE_NOTICE_WIDTH, MESSAGE_NOTICE_HEIGHT),
        );
        assert_eq!(placed, ((627, 200), (666, 100)));
        assert_inside(work_area, placed);
        // Fits, but not with the margin: pinned to the top, height kept.
        let placed = placement(rect(0, 200, 1920, 100), 1.0, (RECORDING_WIDTH, 72.0));
        assert_eq!(placed, ((826, 200), (268, 96)));
        assert_inside(rect(0, 200, 1920, 100), placed);
        // An empty work area yields an empty overlay at its origin.
        let empty = placement(rect(10, 20, 0, 0), 1.0, (RECORDING_WIDTH, RECORDING_HEIGHT));
        assert_eq!(empty, ((10, 20), (0, 0)));
    }

    #[test]
    fn placement_treats_an_invalid_scale_factor_as_100_percent() {
        let work_area = rect(0, 0, 1920, 1040);
        let expected = placement(work_area, 1.0, (RECORDING_WIDTH, RECORDING_HEIGHT));
        assert_eq!(expected, ((826, 1040 - 72 - 12), (268, 72)));
        for scale_factor in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                placement(work_area, scale_factor, (RECORDING_WIDTH, RECORDING_HEIGHT)),
                expected
            );
        }
    }

    #[test]
    fn only_views_with_a_control_take_clicks() {
        assert!(!click_through(&AppPhase::Recording));
        assert!(!click_through(&AppPhase::Processing));
        // Injecting has no cancel button: clicks reach the target.
        assert!(click_through(&AppPhase::Injecting));
        assert!(click_through(&AppPhase::Error));
    }

    #[test]
    fn a_refused_press_flashes_inside_a_showing_live_view() {
        assert_eq!(busy_presentation(true), BusyPresentation::Inline);
        assert_eq!(busy_presentation(false), BusyPresentation::Notice);
    }

    #[test]
    fn failures_stay_up_longer_than_warnings_and_insertion_outcomes() {
        assert_eq!(
            notice_duration(NoticeSeverity::Failure),
            Duration::from_secs(8)
        );
        assert_eq!(
            notice_duration(NoticeSeverity::Warning),
            Duration::from_secs(6)
        );
        assert!(notice_duration(NoticeSeverity::Warning) > NOTICE_DURATION);
    }
}
