//! Paste last result: re-inserts the text the last insertion mode delivered
//! into the field focused now, through dictation's insertion path. It runs no
//! ASR or AI and writes no History.
use crate::{
    commands::{
        commit_dictation_output, on_blocking_owner, report_clipboard_not_restored, CommittedOutput,
    },
    injection::{
        self, InjectionError, InsertResult, InsertionDetail, SystemTextInjector, TextInjector,
    },
    live_dictation::LiveDraft,
    recording_overlay,
    state::{AppState, LastInsertion, PipelineLifecycle, PipelineMode},
    storage::Storage,
    PipelineGuard, Services,
};
use std::time::Instant;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::watch;

const PASTE_LAST_BUSY: &str = "Another operation is running. Try again when it finishes.";
const PASTE_LAST_EMPTY: &str = "No result to paste yet.";
const PASTE_LAST_CANCELLED: &str = "Paste last result cancelled.";
const PASTE_LAST_METRIC: &str = "paste_last";

/// What a Paste last result press does.
pub(crate) enum Press {
    /// The lifecycle is claimed for operation `id`; paste `text` once.
    Paste {
        id: u64,
        cancel: watch::Receiver<bool>,
        text: String,
    },
    /// Another operation is starting, recording or processing.
    Busy,
    /// Nothing was delivered in this run, or History was deleted since.
    Empty,
}

/// Never prints the text to paste.
impl std::fmt::Debug for Press {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Paste { id, text, .. } => formatter
                .debug_struct("Paste")
                .field("id", id)
                .field("text_chars", &text.chars().count())
                .finish_non_exhaustive(),
            Self::Busy => formatter.write_str("Busy"),
            Self::Empty => formatter.write_str("Empty"),
        }
    }
}

pub(crate) fn press(lifecycle: &PipelineLifecycle, last: &LastInsertion) -> Press {
    let Some(text) = lifecycle.while_idle(|| last.get()) else {
        return Press::Busy;
    };
    let Some(text) = text else {
        return Press::Empty;
    };
    // Claimed like a selected-text translation, which records nothing
    // either: a voice start is refused while it pastes, and Esc cancels it
    // until the paste is committed.
    match lifecycle.begin_non_recording(PipelineMode::SelectedText) {
        Ok((id, cancel)) => Press::Paste { id, cancel, text },
        Err(_) => Press::Busy,
    }
}

/// The outcome of the single paste attempt.
pub(crate) struct Delivery {
    pub(crate) committed: CommittedOutput<Result<InsertResult, InjectionError>>,
    pub(crate) clipboard_lost: bool,
    pub(crate) detail: Option<&'static str>,
}

/// Pastes `text` through `draft` exactly once, inside the lifecycle commit
/// as dictation does; never retried. Call after the draft settled.
pub(crate) fn paste_once(
    draft: &mut LiveDraft,
    lifecycle: &PipelineLifecycle,
    id: u64,
    text: &str,
    cancel: &watch::Receiver<bool>,
) -> Delivery {
    let committed = commit_dictation_output(lifecycle, id, || draft.finish(text, cancel));
    let clipboard_lost = draft.injector.take_clipboard_not_restored();
    let detail = match &committed {
        CommittedOutput::Ran(Ok(result)) => draft
            .diagnose(*result)
            .or(InsertionDetail::for_confirmed_paste(
                *result,
                clipboard_lost,
            ))
            .map(InsertionDetail::code),
        CommittedOutput::Ran(Err(error)) => {
            InsertionDetail::from_error(error).map(InsertionDetail::code)
        }
        _ => None,
    };
    Delivery {
        committed,
        clipboard_lost,
        detail,
    }
}

/// The outcome when no paste was attempted because preparing it failed (no
/// target, unreadable settings). An Esc that arrived meanwhile wins: that is
/// a cancellation, not a failed insertion.
fn prepare_failure(error: InjectionError, cancelled: bool) -> Delivery {
    if cancelled {
        return Delivery {
            committed: CommittedOutput::Cancelled,
            clipboard_lost: false,
            detail: None,
        };
    }
    Delivery {
        detail: InsertionDetail::from_error(&error).map(InsertionDetail::code),
        committed: CommittedOutput::Ran(Err(error)),
        clipboard_lost: false,
    }
}

/// Handles one press of a Paste last result chord.
pub(crate) async fn run(app: AppHandle, chord: String) {
    let services = app.state::<Services>();
    let (id, cancel, text) = match press(&services.lifecycle, &services.last_insertion) {
        Press::Busy => {
            recording_overlay::show_busy(&app, PASTE_LAST_BUSY);
            return;
        }
        Press::Empty => {
            recording_overlay::show_message_notice(
                &app,
                recording_overlay::NoticeSeverity::Warning,
                PASTE_LAST_EMPTY,
            );
            return;
        }
        Press::Paste { id, cancel, text } => (id, cancel, text),
    };
    let _owner = PipelineGuard {
        lifecycle: &services.lifecycle,
        id,
    };
    recording_overlay::anchor_to_foreground();
    let started = Instant::now();
    // Target capture, the input monitor and the paste are synchronous UI
    // Automation, hook and clipboard work; keep them off the async runtime.
    let prepare_app = app.clone();
    // A panic resumes here, so the owner guard still releases the lifecycle.
    let prepared = on_blocking_owner(move || {
        let settings = prepare_app
            .state::<Storage>()
            .get_settings()
            .map_err(|_| InjectionError::BackendFailure("settings are unavailable"))?;
        let target = SystemTextInjector::default().capture_target()?;
        recording_overlay::set_anchor(target.window_handle);
        // The same draft a hotkey dictation inserts its final text with: the
        // chord still held at this press is waited out before the paste.
        let mut draft = LiveDraft::new(
            target,
            &settings,
            &chord,
            &settings.shortcuts.paste_last,
            true,
            true,
        );
        let loss_app = prepare_app.clone();
        draft
            .injector
            .report_clipboard_loss_on_drop(move || report_clipboard_not_restored(&loss_app));
        Ok::<_, InjectionError>(draft)
    })
    .await;
    let delivery = match prepared {
        Some(Ok(mut draft)) => {
            draft.monitor.observe_cancellation(Some(cancel.clone()));
            let paste_app = app.clone();
            let paste_text = text.clone();
            let runtime = tokio::runtime::Handle::current();
            let pasted = on_blocking_owner(move || {
                runtime.block_on(draft.settle_before_final(&cancel));
                let services = paste_app.state::<Services>();
                // Dropping the draft afterwards stops its input monitor.
                paste_once(&mut draft, &services.lifecycle, id, &paste_text, &cancel)
            })
            .await;
            // `None` only when the runtime shuts down before the work ran.
            let Some(delivery) = pasted else {
                return;
            };
            delivery
        }
        // Nothing was pasted or copied: no target, or settings unreadable.
        Some(Err(error)) => prepare_failure(error, services.lifecycle.is_cancelled(id)),
        None => return,
    };
    let result = match delivery.committed {
        CommittedOutput::Ran(result) => result,
        // Esc before anything was pasted or copied.
        CommittedOutput::Cancelled => {
            recording_overlay::show_message_notice(
                &app,
                recording_overlay::NoticeSeverity::Warning,
                PASTE_LAST_CANCELLED,
            );
            return;
        }
        // Refused for another reason; nothing was pasted or copied.
        CommittedOutput::Refused(_) => return,
    };
    let label = match result {
        Ok(InsertResult::ClipboardPaste) => "clipboard_paste",
        Ok(InsertResult::DirectInsert) => "caret",
        Ok(InsertResult::ClipboardOnly) => "clipboard_only",
        Ok(InsertResult::PasteUnverified) => "paste_unverified",
        Err(_) => "insertion_failed",
    };
    let inserted = result.as_ref().is_ok_and(|result| result.confirmed());
    let code = delivery
        .detail
        .map_or_else(|| label.to_owned(), |detail| format!("{label}:{detail}"));
    // Content-free, like dictation's `insertion` metric; no voice mode.
    let _ = app.state::<Storage>().add_metric_in_context(
        PASTE_LAST_METRIC,
        None,
        Some(started.elapsed().as_millis() as i64),
        inserted,
        (!inserted).then_some(code.as_str()),
        None,
    );
    let clipboard_lost = delivery.clipboard_lost;
    match result {
        Err(_) => {
            // As for a failed dictation, the text is kept in this app.
            let state = app.state::<AppState>();
            let _ = app.emit("app-state", state.publish_result(text));
            recording_overlay::show_insertion_notice(
                &app,
                injection::notice_outcome(label, clipboard_lost),
                delivery.detail,
            );
        }
        Ok(result) if !result.confirmed() => recording_overlay::show_insertion_notice(
            &app,
            injection::notice_outcome(label, clipboard_lost),
            delivery.detail,
        ),
        Ok(_) if clipboard_lost => recording_overlay::show_insertion_notice(
            &app,
            injection::notice_outcome(label, true),
            None,
        ),
        Ok(_) => recording_overlay::show_insertion_notice(
            &app,
            recording_overlay::DICTATION_INSERTED,
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::injection::{test_backend, InjectionOptions};
    use crate::input_monitor::InputMonitor;
    use crate::live_dictation::PressSnapshot;
    use std::sync::{Arc, Mutex};

    type SharedMock = Arc<Mutex<test_backend::MockBackend>>;

    /// A draft over the mock field ("prefix | suffix", focused element `[1]`)
    /// with an available input monitor.
    fn mock_draft() -> (LiveDraft, SharedMock) {
        let mock = Arc::new(Mutex::new(test_backend::MockBackend::new()));
        let monitor = Arc::new(InputMonitor::default());
        monitor.test_set_available(true);
        let checkpoint = monitor.checkpoint();
        let mut draft = LiveDraft::from_press(
            test_backend::target(),
            &crate::types::Settings::default(),
            PressSnapshot::new(monitor, checkpoint, vec![1]),
        );
        draft.injector =
            SystemTextInjector::with_mock(Arc::clone(&mock), InjectionOptions::default());
        (draft, mock)
    }

    #[test]
    fn an_idle_press_with_text_pastes_it_once() {
        let lifecycle = PipelineLifecycle::default();
        let last = LastInsertion::default();
        last.record(PipelineMode::Dictate, "前回の結果");
        let Press::Paste { id, cancel, text } = press(&lifecycle, &last) else {
            panic!("an idle press with text pastes");
        };
        assert_eq!(text, "前回の結果");
        // The paste holds the lifecycle, so a voice start is refused.
        assert_eq!(lifecycle.phase(), crate::state::PipelinePhase::Processing);
        let (mut draft, mock) = mock_draft();
        let delivery = paste_once(&mut draft, &lifecycle, id, &text, &cancel);
        assert!(matches!(
            delivery.committed,
            CommittedOutput::Ran(Ok(InsertResult::ClipboardPaste))
        ));
        assert_eq!(delivery.detail, None);
        let mock = mock.lock().unwrap();
        assert_eq!(test_backend::calls(&mock, "paste"), 1);
        assert_eq!(mock.content(), "prefix 前回の結果 suffix");
        // The text stays available for the next press.
        assert_eq!(last.get().as_deref(), Some("前回の結果"));
    }

    #[test]
    fn a_busy_press_pastes_nothing_and_leaves_the_operation_alone() {
        let lifecycle = PipelineLifecycle::default();
        let last = LastInsertion::default();
        last.record(PipelineMode::Translate, "translated");
        let running = lifecycle.begin_start(PipelineMode::Dictate).unwrap();
        assert!(matches!(press(&lifecycle, &last), Press::Busy));
        lifecycle.mark_recording(running).unwrap();
        assert!(matches!(press(&lifecycle, &last), Press::Busy));
        assert!(!lifecycle.is_cancelled(running));
        lifecycle.finish(running);
        // A paste in progress refuses a second press too.
        let Press::Paste { id, .. } = press(&lifecycle, &last) else {
            panic!("idle again");
        };
        assert!(matches!(press(&lifecycle, &last), Press::Busy));
        lifecycle.finish(id);
    }

    #[test]
    fn a_press_without_text_only_hints_and_claims_nothing() {
        let lifecycle = PipelineLifecycle::default();
        let last = LastInsertion::default();
        let mut phases = lifecycle.subscribe_phase();
        phases.borrow_and_update();
        assert!(matches!(press(&lifecycle, &last), Press::Empty));
        assert_eq!(lifecycle.phase(), crate::state::PipelinePhase::Idle);
        // No phase change, so the Esc cancel chord is never taken.
        assert!(!phases.has_changed().unwrap());
    }

    #[test]
    fn press_hints_are_localized_overlay_copy() {
        for message in [PASTE_LAST_BUSY, PASTE_LAST_EMPTY, PASTE_LAST_CANCELLED] {
            assert!(crate::messages::code(message).is_some(), "{message}");
        }
    }

    #[test]
    fn a_cancelled_preparation_is_not_reported_as_a_failed_insertion() {
        let cancelled = prepare_failure(InjectionError::NoForegroundWindow, true);
        assert!(matches!(cancelled.committed, CommittedOutput::Cancelled));
        assert_eq!(cancelled.detail, None);
        let failed = prepare_failure(InjectionError::NoForegroundWindow, false);
        assert!(matches!(
            failed.committed,
            CommittedOutput::Ran(Err(InjectionError::NoForegroundWindow))
        ));
        assert_eq!(failed.detail, Some("target_changed"));
    }

    #[test]
    fn a_press_never_prints_its_text() {
        let lifecycle = PipelineLifecycle::default();
        let last = LastInsertion::default();
        last.record(PipelineMode::Dictate, "secret dictation");
        let pressed = press(&lifecycle, &last);
        let printed = format!("{pressed:?}");
        assert!(!printed.contains("secret"), "{printed}");
        assert!(printed.contains("text_chars: 16"), "{printed}");
    }

    #[test]
    fn a_setup_test_take_never_becomes_the_last_result() {
        let lifecycle = PipelineLifecycle::default();
        let last = LastInsertion::default();
        let test = lifecycle.begin_dictation_test().unwrap();
        last.record_delivery(&lifecycle, test, PipelineMode::Dictate, "setup test");
        assert_eq!(last.get(), None);
        lifecycle.finish(test);
        let (insertion_test, _) = lifecycle.begin_insertion_test().unwrap();
        last.record_delivery(
            &lifecycle,
            insertion_test,
            PipelineMode::SelectedText,
            "test",
        );
        assert_eq!(last.get(), None);
        lifecycle.finish(insertion_test);
        let take = lifecycle.begin_start(PipelineMode::Dictate).unwrap();
        last.record_delivery(&lifecycle, take, PipelineMode::Dictate, "real take");
        assert_eq!(last.get().as_deref(), Some("real take"));
    }

    #[test]
    fn insertion_modes_set_the_text_but_ask_never_does() {
        let last = LastInsertion::default();
        for (mode, text) in [
            (PipelineMode::Dictate, "dictated"),
            (PipelineMode::Translate, "translated"),
            (PipelineMode::Edit, "edited"),
            (PipelineMode::SelectedText, "selection translated"),
        ] {
            last.record(mode, text);
            assert_eq!(last.get().as_deref(), Some(text));
        }
        last.record(PipelineMode::Ask, "an Ask answer");
        assert_eq!(last.get().as_deref(), Some("selection translated"));
        last.record(PipelineMode::Dictate, "");
        assert_eq!(last.get().as_deref(), Some("selection translated"));
        last.clear();
        assert_eq!(last.get(), None);
    }
}
