//! Decisions shared by initial processing and History reprocessing.
pub(crate) mod model_load;
use crate::correction::{CorrectionError, PrefillOutcome, PrefixStateClient};
use crate::{injection::TargetWindow, state::PipelineMode, types::Settings};
use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::watch;

#[derive(Debug)]
pub(crate) enum AiStageResult {
    Corrected(String),
    /// A failed optional AI stage preserves the original transcript.
    Fallback(CorrectionError),
    /// Cancellation never converts into a successful transcript fallback.
    Cancelled,
}

pub(crate) fn classify_ai_stage(result: Result<String, CorrectionError>) -> AiStageResult {
    match result {
        Ok(text) => AiStageResult::Corrected(text),
        Err(CorrectionError::Cancelled) => AiStageResult::Cancelled,
        Err(error) => AiStageResult::Fallback(error),
    }
}

mod ask;
mod dictate_translate;
mod edit;
pub(crate) mod paste_last;
mod routing;
pub(crate) mod setup_tests;
pub(crate) mod speculative;
pub(crate) mod stop;
pub(crate) mod take_trace;

#[derive(Clone, Copy)]
pub(crate) struct PipelineContext<'a> {
    app: &'a tauri::AppHandle,
    services: &'a crate::Services,
    state: &'a crate::state::AppState,
    storage: &'a crate::storage::Storage,
    operation_id: u64,
}

struct RecordedTake {
    automatic: bool,
    settings: crate::types::Settings,
    transcript: crate::asr::Transcript,
    artifact: crate::audio::AudioArtifact,
    artifact_cleanup: crate::TempArtifact,
    started: std::time::Instant,
    correction_cancel: tokio::sync::watch::Receiver<bool>,
    mode: crate::state::PipelineMode,
    app_context: Option<crate::types::AppContext>,
    translation_target: Option<String>,
    draft: Option<crate::live_dictation::LiveDraft>,
    /// Opt-in speculative correction of the last live hypothesis, started
    /// after stop; `None` when it does not apply.
    speculation: Option<speculative::Speculation>,
    stop_timings: StopTimings,
    /// Spans and outcome of this take; disabled for dictation tests.
    trace: take_trace::TakeTrace,
    /// The Smart Dictate/Edit route chosen at the press, if any.
    smart_route: Option<crate::smart_dictate::SmartRoute>,
    /// Screen text read at the press of a Dictate take; memory only.
    screen_context: Option<crate::injection::ScreenContext>,
    /// The prefix state prefilled at the press, released when the take ends.
    prefix_state: Option<PrefixStateLease>,
    /// Content-free diagnostic summary of the press-time prefill, if attempted.
    prefix_prefill_diag: Option<PrefixPrefillDiag>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PrefixPrefillOutcome {
    Ready,
    TooLong,
    Unsupported,
    Skipped,
    Timeout,
}

impl PrefixPrefillOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::TooLong => "too_long",
            Self::Unsupported => "unsupported",
            Self::Skipped => "skipped",
            Self::Timeout => "timeout",
        }
    }
}

/// Content-free diagnostic outcome of one press-time prefix-state prefill.
/// Never carries state IDs, prompts, or screen text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PrefixPrefillDiag {
    pub(crate) outcome: PrefixPrefillOutcome,
    pub(crate) prefill_ms: Option<u64>,
}

pub(crate) fn record_prefix_prefill(
    metrics: crate::storage::MetricRecorder<'_>,
    provider: &str,
    diag: Option<PrefixPrefillDiag>,
) {
    let Some(diag) = diag else {
        return;
    };
    let success = diag.outcome == PrefixPrefillOutcome::Ready;
    let _ = metrics.add_metric(
        "prefix_state_prefill",
        Some(provider),
        diag.prefill_ms.and_then(|ms| i64::try_from(ms).ok()),
        success,
        (!success).then_some(diag.outcome.as_str()),
    );
}

pub(crate) fn record_prefix_usage(
    metrics: crate::storage::MetricRecorder<'_>,
    provider: &str,
    usage: Option<&crate::correction::PrefixStateUsage>,
) {
    if let Some(usage) = usage {
        let _ = metrics.add_metric(
            "prefix_state_usage",
            Some(provider),
            None,
            true,
            Some(usage.result.as_str()),
        );
    }
}

/// UI Automation budget of the press-time screen capture.
const SCREEN_CAPTURE_BUDGET: Duration = Duration::from_millis(25);
/// How long a prefilled prefix state lives on the server without a release.
const PREFIX_STATE_TTL_MS: u64 = 120_000;
/// How long the stop path waits, after recognition, for a press-time screen
/// capture or prefill that has not finished. A take is never delayed longer
/// for an optimization: an unfinished prefill is cancelled instead.
const SCREEN_PREFILL_STOP_WAIT: Duration = Duration::from_millis(100);

/// A prefix state of the local server, released (best effort) when dropped
/// unless disarmed. The ID is never logged or stored.
pub(crate) struct PrefixStateLease {
    client: Arc<PrefixStateClient>,
    base_url: String,
    state_id: String,
}

impl PrefixStateLease {
    fn id(&self) -> &str {
        &self.state_id
    }

    /// Keeps the state on the server after a chat request has used it, so a
    /// later utterance with the same prefix can reuse it until its TTL ends.
    pub(crate) fn disarm(&mut self) {
        self.state_id.clear();
    }
}

/// Disarms `lease` once a chat request has run with it. A cancelled request
/// leaves it armed, so the take releases it when dropped.
fn keep_used_prefix_state<T>(
    lease: &mut Option<PrefixStateLease>,
    result: &Result<T, CorrectionError>,
) {
    if !matches!(result, Err(CorrectionError::Cancelled)) {
        if let Some(lease) = lease {
            lease.disarm();
        }
    }
}

impl Drop for PrefixStateLease {
    fn drop(&mut self) {
        if self.state_id.is_empty() {
            return;
        }
        let client = self.client.clone();
        let base_url = std::mem::take(&mut self.base_url);
        let state_id = std::mem::take(&mut self.state_id);
        tauri::async_runtime::spawn(async move { client.release(&base_url, &state_id).await });
    }
}

/// What the press-time task of a take produced.
#[derive(Default)]
pub(crate) struct ScreenPrefillResult {
    pub(crate) screen_context: Option<crate::injection::ScreenContext>,
    pub(crate) prefix_state: Option<PrefixStateLease>,
    pub(crate) prefill_diag: Option<PrefixPrefillDiag>,
}

/// The press-time screen capture and prefix-state prefill of one take.
/// Dropping it cancels an in-flight prefill; a state that still becomes
/// ready is released when the task's result is dropped.
pub(crate) struct ScreenPrefillHandle {
    operation_id: u64,
    /// Set once the HTTP prefill request actually starts, so a timeout during
    /// UIA screen capture is never misattributed to the prefix-state server.
    prefill_started: Arc<AtomicBool>,
    cancel: watch::Sender<bool>,
    task: tauri::async_runtime::JoinHandle<ScreenPrefillResult>,
}

impl Drop for ScreenPrefillHandle {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
    }
}

impl ScreenPrefillHandle {
    /// The result if the task finishes within `wait`; otherwise nothing, and
    /// dropping the handle cancels the prefill.
    async fn resolve(mut self, wait: Duration) -> ScreenPrefillResult {
        match tokio::time::timeout(wait, &mut self.task).await {
            Ok(Ok(result)) => result,
            Err(_) if self.prefill_started.load(Ordering::Acquire) => ScreenPrefillResult {
                prefill_diag: Some(PrefixPrefillDiag {
                    outcome: PrefixPrefillOutcome::Timeout,
                    prefill_ms: None,
                }),
                ..ScreenPrefillResult::default()
            },
            _ => ScreenPrefillResult::default(),
        }
    }
}

/// Best-effort idle warmup of the base local Dictate prefix state.
/// Dropping it cancels an in-flight warmup connection immediately.
pub(crate) struct PrefixWarmupHandle {
    cancel: watch::Sender<bool>,
    _task: tauri::async_runtime::JoinHandle<()>,
}

impl Drop for PrefixWarmupHandle {
    fn drop(&mut self) {
        self.cancel.send_replace(true);
    }
}

/// Cancels any in-flight idle prefix-state warmup so an active take's prefill
/// or chat request never competes with it on a single-sequence local server.
pub(crate) fn cancel_prefix_warmup(services: &crate::Services) {
    let stale = services
        .prefix_warmup
        .lock()
        .ok()
        .and_then(|mut slot| slot.take());
    drop(stale);
}

fn local_correction_active(settings: &Settings) -> bool {
    settings.correction_provider == "local" && settings.text_correction_enabled
}

/// Whether saving `next` over `previous` changed the local Dictate base
/// prefix-state inputs enough to warrant an idle warmup prefill.
pub(crate) fn local_prefix_warmup_needed(previous: &Settings, next: &Settings) -> bool {
    if !local_correction_active(next) {
        return false;
    }
    if !local_correction_active(previous)
        || previous.local_correction_base_url.trim() != next.local_correction_base_url.trim()
        || previous.local_correction_model.trim() != next.local_correction_model.trim()
    {
        return true;
    }
    crate::correction::prefill_system_prompt(previous, PipelineMode::Dictate, None, None)
        != crate::correction::prefill_system_prompt(next, PipelineMode::Dictate, None, None)
}

/// Updates the idle warmup state after settings change: cancels any in-flight
/// warmup if local correction is inactive, or starts a fresh warmup when the
/// base local Dictate prompt or endpoint changed.
pub(crate) fn sync_local_prefix_warmup(
    services: &crate::Services,
    previous: &Settings,
    next: &Settings,
) {
    if !local_correction_active(next) {
        cancel_prefix_warmup(services);
    } else if local_prefix_warmup_needed(previous, next) {
        warmup_local_prefix_state(services, next);
    }
}

/// Best-effort background prefill of the base local Dictate system prompt
/// (no window title, no style profile) so the first utterance can reuse its
/// prefix tokens instead of paying a cold prefill. Does nothing while a take
/// is active or when the server does not support `/v1/prefix_states`.
pub(crate) fn warmup_local_prefix_state(services: &crate::Services, settings: &Settings) {
    cancel_prefix_warmup(services);
    if !local_correction_active(settings)
        || services.lifecycle.phase() != crate::state::PipelinePhase::Idle
    {
        return;
    }
    let base_url = settings.local_correction_base_url.trim().to_owned();
    let model = settings.local_correction_model.trim().to_owned();
    if base_url.is_empty()
        || model.is_empty()
        || services.prefix_state_client.is_unsupported(&base_url)
    {
        return;
    }
    let Some(prompt) =
        crate::correction::prefill_system_prompt(settings, PipelineMode::Dictate, None, None)
    else {
        return;
    };
    let stale = if let Ok(mut slot) = services.prefix_warmup.lock() {
        // Re-check Idle while holding the warmup lock so a press that has
        // already transitioned the lifecycle and called cancel_prefix_warmup
        // cannot be raced by a newly stored warmup handle.
        if services.lifecycle.phase() != crate::state::PipelinePhase::Idle {
            slot.take()
        } else {
            let handle = spawn_prefix_warmup(
                services.prefix_state_client.clone(),
                base_url,
                model,
                prompt,
            );
            slot.replace(handle)
        }
    } else {
        None
    };
    drop(stale);
}

fn spawn_prefix_warmup(
    client: Arc<PrefixStateClient>,
    base_url: String,
    model: String,
    prompt: String,
) -> PrefixWarmupHandle {
    let (cancel, cancel_rx) = watch::channel(false);
    let task = tauri::async_runtime::spawn(async move {
        // Keep a ready state on the server until its TTL so the next press
        // can reuse its prefix tokens. Any error is silently ignored.
        let _ = client
            .prefill_outcome(
                &base_url,
                &model,
                &prompt,
                false,
                PREFIX_STATE_TTL_MS,
                cancel_rx,
            )
            .await;
    });
    PrefixWarmupHandle {
        cancel,
        _task: task,
    }
}

/// Starts the screen capture (Dictate only) and the prefix-state prefill of
/// a take at its press, replacing (and so cancelling) any stale handle. Never
/// blocks the press. Screen terms reach only the correction prompt, never
/// the ASR prompt or keywords.
pub(crate) fn start_screen_prefill(
    services: &crate::Services,
    operation_id: u64,
    settings: &Settings,
    mode: PipelineMode,
    target: Option<&TargetWindow>,
    app_context: Option<&crate::types::AppContext>,
) {
    cancel_prefix_warmup(services);
    let style_guidance = match mode {
        PipelineMode::Dictate => speculative::style_guidance(settings, app_context),
        PipelineMode::Edit => crate::personalization::resolve_profile_for(
            settings,
            app_context,
            crate::types::DictionaryMode::Edit,
        )
        .map(|profile| crate::personalization::action_guidance(&profile)),
        _ => None,
    };
    let target = target
        .filter(|target| {
            mode == PipelineMode::Dictate
                && !target.is_secure
                && !target.is_this_app()
                && crate::injection::screen_context_allowed_for_provider(
                    &settings.correction_provider,
                    &settings.local_correction_base_url,
                    settings.cloud_screen_context_consent,
                )
        })
        .cloned();
    let prefill_started = Arc::new(AtomicBool::new(false));
    let (cancel, cancel_rx) = watch::channel(false);
    let task = tauri::async_runtime::spawn(screen_prefill(
        services.prefix_state_client.clone(),
        settings.clone(),
        mode,
        target,
        style_guidance,
        Arc::clone(&prefill_started),
        cancel_rx,
    ));
    let handle = ScreenPrefillHandle {
        operation_id,
        prefill_started,
        cancel,
        task,
    };
    let stale = services
        .screen_prefill
        .lock()
        .ok()
        .and_then(|mut slot| slot.replace(handle));
    drop(stale);
}

async fn screen_prefill(
    client: Arc<PrefixStateClient>,
    settings: Settings,
    mode: PipelineMode,
    target: Option<TargetWindow>,
    style_guidance: Option<String>,
    prefill_started_flag: Arc<AtomicBool>,
    cancel: watch::Receiver<bool>,
) -> ScreenPrefillResult {
    let screen_context = match target {
        Some(target) => tokio::task::spawn_blocking(move || {
            crate::injection::capture_screen_context(&target, SCREEN_CAPTURE_BUDGET)
        })
        .await
        .ok()
        .filter(|context| !context.identifiers.is_empty() || !context.window_title.is_empty()),
        None => None,
    };
    let mut result = ScreenPrefillResult {
        screen_context,
        prefix_state: None,
        prefill_diag: None,
    };
    let base_url = settings.local_correction_base_url.trim();
    if settings.correction_provider != "local" || client.is_unsupported(base_url) {
        return result;
    }
    let screen_block =
        crate::correction::prefill_screen_block(&settings, result.screen_context.as_ref());
    // A prompt too long with screen text is retried once without it.
    let attempts = [screen_block.as_deref(), None];
    let attempts = if screen_block.is_some() {
        &attempts[..]
    } else {
        &attempts[1..]
    };
    let prefill_started = std::time::Instant::now();
    for &block in attempts {
        if *cancel.borrow() {
            result.prefill_diag = None;
            break;
        }
        let Some(prompt) = crate::correction::prefill_system_prompt(
            &settings,
            mode,
            style_guidance.as_deref(),
            block,
        ) else {
            break;
        };
        prefill_started_flag.store(true, Ordering::Release);
        match client
            .prefill_outcome(
                base_url,
                settings.local_correction_model.trim(),
                &prompt,
                false,
                PREFIX_STATE_TTL_MS,
                cancel.clone(),
            )
            .await
        {
            PrefillOutcome::Ready(state) => {
                result.prefill_diag = Some(PrefixPrefillDiag {
                    outcome: PrefixPrefillOutcome::Ready,
                    prefill_ms: Some(prefill_started.elapsed().as_millis() as u64),
                });
                result.prefix_state = Some(PrefixStateLease {
                    client: client.clone(),
                    base_url: base_url.to_owned(),
                    state_id: state.state_id,
                });
                break;
            }
            PrefillOutcome::TooLong => {
                result.prefill_diag = Some(PrefixPrefillDiag {
                    outcome: PrefixPrefillOutcome::TooLong,
                    prefill_ms: Some(prefill_started.elapsed().as_millis() as u64),
                });
                continue;
            }
            PrefillOutcome::Unsupported => {
                result.prefill_diag = Some(PrefixPrefillDiag {
                    outcome: PrefixPrefillOutcome::Unsupported,
                    prefill_ms: Some(prefill_started.elapsed().as_millis() as u64),
                });
                break;
            }
            PrefillOutcome::Skipped => {
                result.prefill_diag = (!*cancel.borrow()).then(|| PrefixPrefillDiag {
                    outcome: PrefixPrefillOutcome::Skipped,
                    prefill_ms: Some(prefill_started.elapsed().as_millis() as u64),
                });
                break;
            }
        }
    }
    result
}

/// Takes the press-time handle of `operation_id`, leaving another take's.
fn take_screen_prefill(
    services: &crate::Services,
    operation_id: u64,
) -> Option<ScreenPrefillHandle> {
    let mut slot = services.screen_prefill.lock().ok()?;
    slot.as_ref()
        .is_some_and(|handle| handle.operation_id == operation_id)
        .then(|| slot.take())
        .flatten()
}

/// Cancels the press-time work of `operation_id` and releases its prefix
/// state, for a start that failed.
pub(crate) fn discard_screen_prefill(services: &crate::Services, operation_id: u64) {
    drop(take_screen_prefill(services, operation_id));
}

/// Cancels the press-time work of a cancelled or ended take and releases
/// its prefix state. A live take keeps its handle.
pub(crate) fn discard_cancelled_screen_prefill(services: &crate::Services) {
    let stale = services.screen_prefill.lock().ok().and_then(|mut slot| {
        slot.as_ref()
            .is_some_and(|handle| services.lifecycle.is_cancelled(handle.operation_id))
            .then(|| slot.take())
            .flatten()
    });
    drop(stale);
}

/// Stop-path stage timings. They are written after delivery (or after a
/// recognition failure) so their storage commits stay off the measured path.
#[derive(Clone, Copy)]
struct StopTimings {
    audio_stop_ms: i64,
    live_drain_ms: Option<i64>,
    /// Whether the last live hypothesis of a Dictate take equals its final
    /// transcript exactly; `None` without a hypothesis or a final transcript.
    live_final_match: Option<bool>,
}

/// Content-free record of whether a Dictate take's last live hypothesis
/// equals its final transcript (`success`), whatever the speculative
/// correction setting. Mismatches carry the fixed code `differs`.
const LIVE_FINAL_MATCH: &str = "live_final_match";

impl StopTimings {
    fn record(self, metrics: crate::storage::MetricRecorder<'_>, asr_backend: &str) {
        let _ = metrics.add_metric("audio_stop", None, Some(self.audio_stop_ms), true, None);
        if let Some(live_drain_ms) = self.live_drain_ms {
            let _ = metrics.add_metric(
                "live_drain",
                Some(asr_backend),
                Some(live_drain_ms),
                true,
                None,
            );
        }
        if let Some(matched) = self.live_final_match {
            let _ = metrics.add_metric(
                LIVE_FINAL_MATCH,
                Some(asr_backend),
                None,
                matched,
                (!matched).then_some("differs"),
            );
        }
    }
}

/// Whether the last live hypothesis of a stopped take equals its final
/// transcript. Only Dictate takes that showed live text are compared.
fn live_final_match(
    mode: crate::state::PipelineMode,
    hypothesis: Option<&str>,
    transcript: &str,
) -> Option<bool> {
    (mode == crate::state::PipelineMode::Dictate)
        .then_some(hypothesis)
        .flatten()
        .map(|hypothesis| hypothesis == transcript)
}

pub(crate) mod finish;
pub(crate) mod history_text;
pub(crate) mod personalization;
pub(crate) mod retry;

mod orchestration;

#[cfg(test)]
mod tests {
    use super::StopTimings;
    use crate::{state::PipelineMode, storage::Storage};

    fn timed_events(storage: &Storage) -> Vec<(String, i64)> {
        let mut events: Vec<_> = storage
            .diagnostics()
            .unwrap()
            .summaries
            .into_iter()
            .map(|row| (row.event_type, row.timed_count))
            .collect();
        events.sort();
        events
    }

    #[test]
    fn stop_timings_record_live_drain_only_when_a_live_task_was_joined() {
        let storage = Storage::in_memory().unwrap();
        let metrics = storage.metrics_for(PipelineMode::Edit, None);
        StopTimings {
            audio_stop_ms: 12,
            live_drain_ms: None,
            live_final_match: None,
        }
        .record(metrics, "faster-whisper");
        assert_eq!(timed_events(&storage), vec![("audio_stop".into(), 1)]);

        StopTimings {
            audio_stop_ms: 15,
            live_drain_ms: Some(0),
            live_final_match: None,
        }
        .record(metrics, "faster-whisper");
        assert_eq!(
            timed_events(&storage),
            vec![("audio_stop".into(), 2), ("live_drain".into(), 1)]
        );
    }

    #[test]
    fn live_final_match_compares_only_dictate_takes_that_showed_live_text() {
        use super::live_final_match;
        assert_eq!(
            live_final_match(PipelineMode::Dictate, Some("hello"), "hello"),
            Some(true)
        );
        // Exact comparison: whitespace or punctuation differences are misses.
        assert_eq!(
            live_final_match(PipelineMode::Dictate, Some("hello"), "hello."),
            Some(false)
        );
        assert_eq!(live_final_match(PipelineMode::Dictate, None, "hello"), None);
        assert_eq!(
            live_final_match(PipelineMode::Translate, Some("hello"), "hello"),
            None
        );
    }

    #[test]
    fn live_final_match_is_recorded_with_the_stop_timings_without_text() {
        let storage = Storage::in_memory().unwrap();
        let metrics = storage.metrics_for(PipelineMode::Dictate, None);
        for live_final_match in [Some(true), Some(false), None] {
            StopTimings {
                audio_stop_ms: 1,
                live_drain_ms: Some(1),
                live_final_match,
            }
            .record(metrics, "faster-whisper");
        }
        let report = storage.diagnostics().unwrap();
        let summary = report
            .summaries
            .iter()
            .find(|row| row.event_type == "live_final_match")
            .expect("match records");
        assert_eq!((summary.count, summary.successes), (2, 1));
        assert_eq!(summary.timed_count, 0);
        let codes: Vec<_> = report
            .outcomes
            .iter()
            .filter(|row| row.event_type == "live_final_match")
            .map(|row| (row.success, row.code.clone(), row.count))
            .collect();
        assert_eq!(
            codes,
            vec![(false, Some("differs".to_owned()), 1), (true, None, 1)]
        );
    }

    #[tokio::test]
    async fn a_used_prefix_state_is_kept_and_an_unused_one_released() {
        use super::{keep_used_prefix_state, PrefixStateClient, PrefixStateLease};
        use crate::correction::CorrectionError;
        use std::{sync::Arc, time::Duration};
        use tokio::{io::AsyncReadExt, net::TcpListener};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let client = Arc::new(PrefixStateClient::new());
        let lease = |state_id: &str| {
            Some(PrefixStateLease {
                client: client.clone(),
                base_url: base_url.clone(),
                state_id: state_id.to_owned(),
            })
        };
        // A request that ran with the state keeps it for the next utterance.
        let mut used = lease("ps_used");
        keep_used_prefix_state(&mut used, &Ok::<_, CorrectionError>(()));
        drop(used);
        // A cancelled request leaves the lease armed, so dropping it releases.
        let mut cancelled = lease("ps_cancelled");
        keep_used_prefix_state(&mut cancelled, &Err::<(), _>(CorrectionError::Cancelled));
        drop(cancelled);

        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut request = Vec::new();
        let mut buffer = [0; 1024];
        while !request.windows(2).any(|window| window == b"\r\n") {
            let count = socket.read(&mut buffer).await.unwrap();
            assert!(count > 0);
            request.extend_from_slice(&buffer[..count]);
        }
        assert!(String::from_utf8_lossy(&request)
            .starts_with("DELETE /v1/prefix_states/ps_cancelled HTTP/1.1\r\n"));
        drop(socket);
        // The disarmed lease sent nothing.
        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err()
        );
    }

    #[test]
    fn prefix_state_diagnostics_record_prefill_and_usage_without_content() {
        use super::{
            record_prefix_prefill, record_prefix_usage, PrefixPrefillDiag, PrefixPrefillOutcome,
        };
        use crate::correction::PrefixStateUsage;

        let storage = Storage::in_memory().unwrap();
        let metrics = storage.metrics_for(PipelineMode::Edit, Some("coding"));
        record_prefix_prefill(
            metrics,
            "local",
            Some(PrefixPrefillDiag {
                outcome: PrefixPrefillOutcome::Ready,
                prefill_ms: Some(42),
            }),
        );
        record_prefix_prefill(
            metrics,
            "local",
            Some(PrefixPrefillDiag {
                outcome: PrefixPrefillOutcome::Timeout,
                prefill_ms: None,
            }),
        );
        record_prefix_usage(
            metrics,
            "local",
            Some(&PrefixStateUsage {
                result: "hit".into(),
                cached_tokens: 612,
                evaluated_tokens: 24,
            }),
        );

        let report = storage.diagnostics().unwrap();
        let prefill = report
            .summaries
            .iter()
            .find(|row| row.event_type == "prefix_state_prefill")
            .expect("prefill metrics");
        assert_eq!((prefill.count, prefill.successes, prefill.timed_count), (2, 1, 1));
        let usage = report
            .summaries
            .iter()
            .find(|row| row.event_type == "prefix_state_usage")
            .expect("usage metrics");
        assert_eq!((usage.count, usage.successes), (1, 1));
        assert!(report.outcomes.iter().any(|row| {
            row.event_type == "prefix_state_prefill"
                && !row.success
                && row.code.as_deref() == Some("timeout")
        }));
        assert!(report.outcomes.iter().any(|row| {
            row.event_type == "prefix_state_usage"
                && row.success
                && row.code.as_deref() == Some("hit")
        }));
    }

    #[test]
    fn local_prefix_warmup_needed_tracks_local_prompt_and_endpoint_changes() {
        use super::local_prefix_warmup_needed;
        use crate::types::Settings;

        let cloud = Settings {
            correction_provider: "openai".into(),
            text_correction_enabled: true,
            ..Settings::default()
        };
        let local = Settings {
            correction_provider: "local".into(),
            text_correction_enabled: true,
            ..Settings::default()
        };
        assert!(!local_prefix_warmup_needed(&cloud, &cloud));
        assert!(local_prefix_warmup_needed(&cloud, &local));
        assert!(!local_prefix_warmup_needed(&local, &local));

        let mut changed_model = local.clone();
        changed_model.local_correction_model = "edama-petit".into();
        assert!(local_prefix_warmup_needed(&local, &changed_model));

        let mut changed_rule = local.clone();
        changed_rule.correction_remove_fillers = !local.correction_remove_fillers;
        assert!(local_prefix_warmup_needed(&local, &changed_rule));

        let mut unrelated = local.clone();
        unrelated.interaction_sounds = !local.interaction_sounds;
        assert!(!local_prefix_warmup_needed(&local, &unrelated));

        let mut disabled = local.clone();
        disabled.text_correction_enabled = false;
        assert!(!local_prefix_warmup_needed(&local, &disabled));
    }

    #[tokio::test]
    async fn dropping_prefix_warmup_handle_cancels_in_flight_prefill() {
        use super::{spawn_prefix_warmup, PrefixStateClient};
        use std::{sync::Arc, time::Duration};
        use tokio::{io::AsyncReadExt, net::TcpListener, sync::oneshot};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (received_tx, received_rx) = oneshot::channel();
        let (closed_tx, closed_rx) = oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut head = Vec::new();
            let mut buf = [0; 1024];
            while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                head.extend_from_slice(&buf[..n]);
            }
            assert!(String::from_utf8_lossy(&head)
                .starts_with("POST /v1/prefix_states HTTP/1.1\r\n"));
            let _ = received_tx.send(());
            while socket.read(&mut buf).await.is_ok_and(|n| n > 0) {}
            let _ = closed_tx.send(());
        });

        let handle = spawn_prefix_warmup(
            Arc::new(PrefixStateClient::new()),
            base_url,
            "edama-petit".into(),
            "base rules".into(),
        );
        tokio::time::timeout(Duration::from_secs(5), received_rx)
            .await
            .unwrap()
            .unwrap();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(5), closed_rx)
            .await
            .unwrap()
            .unwrap();
    }
}
