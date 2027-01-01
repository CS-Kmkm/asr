pub(crate) mod credentials;
pub(crate) mod history_text;
pub(crate) mod model_cache;
pub(crate) mod recent_apps;
pub(crate) mod setup_tests;

#[cfg(test)]
use crate::pipeline::{classify_ai_stage, AiStageResult};
#[cfg(test)]
use crate::settings::validate_translation_targets;
use crate::{
    answer_panel, app_context, ask,
    asr::{self, Transcriber},
    audio::{
        self, AudioCapture, AudioDevice, AudioEnhancementConfig, AudioProcessingProfile,
        CaptureConfig, NoiseSuppressionLevel, MAX_RECORDING_DURATION,
    },
    command_error,
    correction::{self, FailureOutcome},
    emit_ai_failure, emit_stage, emit_state, emit_status,
    injection::{
        self, InjectionOptions, InsertResult, InsertionDetail, SystemTextInjector, TargetWindow,
        TextInjector,
    },
    input_monitor::InputMonitor,
    live_dictation, model_identity, personalization, recording_overlay,
    services::MicrophoneTestState,
    shortcuts,
    state::{AppState, PipelineLifecycle, PipelineMode, PipelinePhase},
    storage::{self, Storage},
    types::{
        self, AppPhase, AppStateSnapshot, DictionaryCandidate, DictionaryEntry,
        DictionaryEntryInput, DictionaryImportInput, GpuDiagnostics, HistoryItem, LoadModelRequest,
        ModelStatus, NewDictionaryEntry, NewHistoryItem, RecordingResult, Settings,
    },
    worker_command_for_settings, AskCapture, AskSession, EditSession, PipelineGuard, Services,
};
#[cfg(test)]
use std::{
    path::{Path, PathBuf},
    sync::{atomic::Ordering, Arc},
};
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_autostart::ManagerExt;
use tauri_plugin_global_shortcut::GlobalShortcutExt;

pub(crate) use crate::pipeline::finish::{
    report_history_save_warning, report_temp_cleanup, save_history, save_retry_result,
    HistorySaveStatus,
};

const TRANSCRIPTION_FAILED_SAVED_TO_HISTORY: &str =
    "Transcription failed. The recording was saved to History, where you can retry it.";

const TRANSCRIPTION_FAILED_KEPT_FOR_RETRY: &str =
    "Transcription failed. The recording is kept in History for 24 hours, where you can retry it.";

const TRANSCRIPTION_TOO_LONG_FOR_MODEL: &str = "The recording was too long for this speech model. Retrying with the same model will fail the same way; record shorter clips or switch to faster-whisper.";

const TRANSCRIPTION_TOO_LONG_SAVED_TO_HISTORY: &str = "The recording was too long for this speech model. It was saved to History, but retrying with the same model will fail the same way; switch to faster-whisper before retrying, or record shorter clips.";

/// Worker error code for a transcript cut off at the model's output limit.
const TRANSCRIPT_TRUNCATED_CODE: &str = "transcript_truncated";

/// Why a take's transcription failed, as far as Retry is concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TranscriptionFailure {
    /// Retrying may succeed, for example after a transient worker failure.
    Retryable,
    CpuMemory,
    /// The take exceeds what the speech model can transcribe; Retry with the
    /// same model fails the same way.
    TooLongForModel,
}

impl TranscriptionFailure {
    pub(crate) fn of(error: &asr::AsrError) -> Self {
        match error {
            asr::AsrError::Worker(worker)
                if matches!(worker.code.as_str(), "cpu_oom" | "native_cpu_oom") =>
            {
                Self::CpuMemory
            }
            asr::AsrError::Worker(worker) if worker.code == TRANSCRIPT_TRUNCATED_CODE => {
                Self::TooLongForModel
            }
            _ => Self::Retryable,
        }
    }

    /// `insertion_detail` of the failed take's History row.
    pub(crate) fn history_detail(self) -> Option<&'static str> {
        match self {
            Self::Retryable | Self::CpuMemory => None,
            Self::TooLongForModel => Some(TRANSCRIPT_TRUNCATED_CODE),
        }
    }
}

/// `insertion_result` of a History row whose final transcription failed. The
/// row carries no text, only the audio that Retry transcribes again.
const TRANSCRIPTION_FAILED_OUTCOME: &str = "transcription_failed";

/// The History row that lets Retry re-run a take whose transcription failed,
/// or `None` when Retry could not reproduce the request. Ask chooses its
/// action from the transcript, so a take without one has nothing to retry.
pub(crate) fn failed_take_history_item<'a>(
    mode: PipelineMode,
    asr_provider: &'a str,
    edit_source: Option<&'a str>,
    target_language: Option<&'a str>,
    app_category: Option<&'a str>,
    duration_ms: u64,
) -> Option<NewHistoryItem<'a>> {
    // Edit captures a selection, not a target window, so like a successful
    // Edit row it records no app category.
    let (history_mode, source_text, target_language, app_category) = match mode {
        PipelineMode::Dictate => ("faithful", None, None, app_category),
        PipelineMode::Translate => ("translate", None, Some(target_language?), app_category),
        PipelineMode::Edit => ("edit", Some(edit_source?), None, None),
        // Ask chooses its action from the transcript, and a selected-text
        // translation has no recording to retry.
        PipelineMode::Ask | PipelineMode::SelectedText => return None,
    };
    Some(NewHistoryItem {
        transcript_text: "",
        processed_text: None,
        source_text,
        instruction_text: None,
        action_kind: None,
        search_site: None,
        mode: history_mode,
        asr_provider,
        llm_provider: None,
        target_language,
        app_category,
        duration_ms: Some(duration_ms as i64),
        latency_ms: None,
        retry_of_id: None,
        insertion_result: Some(TRANSCRIPTION_FAILED_OUTCOME),
        insertion_detail: None,
    })
}

/// Saves a take whose transcription failed, with its audio, to History so
/// Retry can transcribe it again. A take is kept where History keeps
/// recordings, or else for 24 hours when keeping failed takes is on. Returns
/// how it was kept, or `None` when it was not.
pub(crate) fn preserve_failed_take(
    storage: &Storage,
    settings: &Settings,
    item: Option<NewHistoryItem<'_>>,
    audio_path: &std::path::Path,
) -> Option<storage::FailedTakeRetention> {
    let item = item?;
    storage::FailedTakeRetention::for_settings(settings)?;
    // Storage re-checks the current settings and writes the row only with
    // its audio: a text-less row without audio would offer nothing to retry.
    storage.add_failed_take(&item, audio_path).ok().flatten()
}

pub(crate) fn failed_take_message(
    kept: Option<storage::FailedTakeRetention>,
    failure: TranscriptionFailure,
) -> &'static str {
    match (failure, kept) {
        (TranscriptionFailure::CpuMemory, None) => CPU_MEMORY_FAILURE,
        (TranscriptionFailure::CpuMemory, Some(storage::FailedTakeRetention::Normal)) => "Not enough system memory for speech recognition. The recording was saved to History. Choose a smaller model before retrying.",
        (TranscriptionFailure::CpuMemory, Some(storage::FailedTakeRetention::Temporary)) => "Not enough system memory for speech recognition. The recording is kept in History for 24 hours. Choose a smaller model before retrying.",
        (TranscriptionFailure::TooLongForModel, Some(_)) => TRANSCRIPTION_TOO_LONG_SAVED_TO_HISTORY,
        (TranscriptionFailure::TooLongForModel, None) => TRANSCRIPTION_TOO_LONG_FOR_MODEL,
        (_, Some(storage::FailedTakeRetention::Normal)) => TRANSCRIPTION_FAILED_SAVED_TO_HISTORY,
        (_, Some(storage::FailedTakeRetention::Temporary)) => TRANSCRIPTION_FAILED_KEPT_FOR_RETRY,
        (_, None) => "Transcription failed. Check the selected model and Diagnostics.",
    }
}

pub(crate) const CPU_MEMORY_FAILURE: &str = "Not enough system memory for speech recognition. Choose a smaller model or a shorter recording.";

fn capture_config(settings: &Settings) -> CaptureConfig {
    let noise_suppression = match settings.noise_suppression.as_str() {
        "off" => NoiseSuppressionLevel::Off,
        "low" => NoiseSuppressionLevel::Low,
        "high" => NoiseSuppressionLevel::High,
        _ => NoiseSuppressionLevel::Medium,
    };
    CaptureConfig {
        device_id: settings.microphone_id.clone(),
        // Whisper consumes 16 kHz internally. Avoid a larger intermediate WAV
        // and a second resampling pass for that backend.
        target_sample_rate: if matches!(
            settings.asr_backend.as_str(),
            "faster-whisper" | "speech-cpp" | "sherpa-onnx" | "transformers-asr"
        ) {
            16_000
        } else {
            crate::audio::TARGET_SAMPLE_RATE
        },
        // A recording must not fail because a saved device (for example a
        // Bluetooth headset) is away; the saved choice stays unchanged.
        fallback_to_default: true,
        enhancement: AudioEnhancementConfig {
            noise_suppression,
            gain: f32::from(settings.input_gain_percent) / 100.0,
            automatic_gain: settings.automatic_gain,
        },
        processing_profile: if settings.quiet_mode {
            AudioProcessingProfile::QuietWhisper
        } else {
            AudioProcessingProfile::Normal
        },
        feature_normalized_model: feature_normalized_model(settings),
        ..CaptureConfig::default()
    }
}

/// Whether the effective speech model normalizes its input features (the
/// NeMo-derived Haas and Parakeet models of speech.cpp).
fn feature_normalized_model(settings: &Settings) -> bool {
    settings.asr_backend == "speech-cpp"
        && crate::model_identity(settings)
            .0
            .as_deref()
            .and_then(|identity| identity.strip_prefix("speech.cpp:"))
            .is_some_and(|id| id.starts_with("haas-") || id.starts_with("parakeet-"))
}

pub(crate) fn cancellation_copy(mode: PipelineMode) -> (&'static str, &'static str) {
    match mode {
        PipelineMode::Dictate => ("Dictation cancelled.", "dictation was cancelled"),
        PipelineMode::Translate => ("Translation cancelled.", "translation was cancelled"),
        PipelineMode::Edit => ("Editing cancelled.", "editing was cancelled"),
        PipelineMode::Ask => ("Ask cancelled.", "ask was cancelled"),
        PipelineMode::SelectedText => (
            SELECTED_TEXT_TRANSLATION_CANCELLED,
            "selected-text translation was cancelled",
        ),
    }
}

pub(crate) const EDIT_CLIPBOARD_UNAVAILABLE: &str =
    "The original selection was not changed, and the clipboard is unavailable; the edit is available in this app.";

pub(crate) const INSERTION_FAILED: &str = "Insertion failed; the result is available in this app.";

/// A replacement error happens before any paste, so the original selection is
/// unchanged and the clipboard is the fallback. `None` means the edit reached
/// neither the target nor the clipboard.
fn edit_insertion_outcome<F>(
    replaced: Result<InsertResult, injection::InjectionError>,
    copy_to_clipboard: impl FnOnce() -> Result<(), F>,
) -> Option<InsertResult> {
    match replaced {
        Ok(result) => Some(result),
        Err(injection::InjectionError::ClipboardChanged) => None,
        Err(_) => copy_to_clipboard()
            .ok()
            .map(|()| InsertResult::ClipboardOnly),
    }
}

pub(crate) fn persist_edit_completion(
    storage: &Storage,
    item: &NewHistoryItem<'_>,
    audio_path: Option<&std::path::Path>,
    provider: &str,
    elapsed_ms: i64,
) -> (HistorySaveStatus, bool) {
    // The target may already have accepted a paste. Persistence is best effort
    // so a database failure cannot turn that completed edit into command failure.
    let history_status = save_history(storage, item, audio_path);
    let insertion_failed = item.insertion_result == Some("insertion_failed");
    let metric_failed = storage
        .metrics_for(PipelineMode::Edit, item.app_category)
        .add_metric(
            "speak_to_edit",
            Some(provider),
            Some(elapsed_ms),
            !insertion_failed,
            insertion_failed.then_some("insertion_failed"),
        )
        .is_err();
    let insertion_metric_failed = storage
        .metrics_for(PipelineMode::Edit, item.app_category)
        .add_metric(
            "insertion",
            Some("speak_to_edit"),
            Some(elapsed_ms),
            item.insertion_result == Some("clipboard_paste"),
            item.insertion_result
                .filter(|result| *result != "clipboard_paste"),
        )
        .is_err();
    (history_status, metric_failed || insertion_metric_failed)
}

/// This warning follows, and visually replaces, the completion notice. Only a
/// confirmed paste may be described as a completed edit.
pub(crate) fn edit_persistence_warning(
    insertion: InsertResult,
    history_failed: bool,
    metric_failed: bool,
) -> Option<(&'static str, &'static str)> {
    use InsertResult::{ClipboardOnly, ClipboardPaste, DirectInsert, PasteUnverified};
    let warning = match (history_failed, metric_failed, insertion) {
        (false, false, _) => return None,
        (true, true, ClipboardPaste | DirectInsert) => (
            "history_metric_save_failed",
            "The edit was completed, but history and usage metrics could not be saved.",
        ),
        (true, false, ClipboardPaste | DirectInsert) => (
            "history_save_failed",
            "The edit was completed, but history could not be saved.",
        ),
        (false, true, ClipboardPaste | DirectInsert) => (
            "metric_save_failed",
            "The edit was completed, but usage metrics could not be saved.",
        ),
        (true, true, ClipboardOnly) => (
            "history_metric_save_failed",
            "The edit remains on the clipboard, but history and usage metrics could not be saved.",
        ),
        (true, false, ClipboardOnly) => (
            "history_save_failed",
            "The edit remains on the clipboard, but history could not be saved.",
        ),
        (false, true, ClipboardOnly) => (
            "metric_save_failed",
            "The edit remains on the clipboard, but usage metrics could not be saved.",
        ),
        (true, true, PasteUnverified) => (
            "history_metric_save_failed",
            "Edit insertion could not be confirmed, and history and usage metrics could not be saved.",
        ),
        (true, false, PasteUnverified) => (
            "history_save_failed",
            "Edit insertion could not be confirmed, and history could not be saved.",
        ),
        (false, true, PasteUnverified) => (
            "metric_save_failed",
            "Edit insertion could not be confirmed, and usage metrics could not be saved.",
        ),
    };
    Some(warning)
}

pub(crate) async fn take_published_sessions<T, U>(
    live: &tokio::sync::Mutex<Option<T>>,
    edit: &tokio::sync::Mutex<Option<U>>,
    ask: &tokio::sync::Mutex<Option<AskSession>>,
    translation_target: &Mutex<Option<String>>,
) -> Result<(Option<T>, Option<U>, Option<AskSession>, Option<String>), String> {
    // Startup holds `live` while it publishes both the target language and the
    // session. Waiting for this lock prevents an immediate stop from observing
    // the lifecycle's Recording phase before that publication is complete.
    let live_task = live.lock().await.take();
    let edit_session = edit.lock().await.take();
    let ask_session = ask.lock().await.take();
    let target_language = translation_target
        .lock()
        .map_err(|_| "translation target service is unavailable".to_string())?
        .take();
    Ok((live_task, edit_session, ask_session, target_language))
}

#[tauri::command]
pub(crate) fn get_app_state(state: State<'_, AppState>) -> AppStateSnapshot {
    state.snapshot()
}

#[tauri::command]
pub(crate) async fn list_audio_devices(
    services: State<'_, Services>,
) -> Result<Vec<AudioDevice>, String> {
    let audio = services.audio.lock().await;
    audio.list_devices().await.map_err(command_error)
}

/// Upper bound on waiting for the start cue before capture opens. Windows
/// Plays the start cue to completion before opening the microphone. Timing
/// out an in-flight `spawn_blocking` sound would let capture start while that
/// sound is still audible, so the fixed OS cue must finish first.
async fn play_start_cue_before_capture<Cue>(enabled: bool, cue: impl FnOnce() -> Cue)
where
    Cue: std::future::Future<Output = ()>,
{
    if enabled {
        cue().await;
    }
}

async fn play_start_cue_to_completion() {
    let _ = tauri::async_runtime::spawn_blocking(|| {
        #[cfg(target_os = "windows")]
        {
            use windows::core::w;
            use windows::Win32::Foundation::HMODULE;
            use windows::Win32::Media::Audio::{
                PlaySoundW, SND_ALIAS, SND_NODEFAULT, SND_SYNC, SND_SYSTEM,
            };
            // The SystemAsterisk cue formerly sent through MessageBeep, played
            // synchronously so completion is observable.
            let _ = unsafe {
                PlaySoundW(
                    w!("SystemAsterisk"),
                    HMODULE::default(),
                    SND_ALIAS | SND_NODEFAULT | SND_SYNC | SND_SYSTEM,
                )
            };
        }
    })
    .await;
}

/// Stop and cancel cues play after capture has closed, so they need not block.
pub(crate) fn play_stop_cue(enabled: bool) {
    dispatch_interaction_sound(enabled, || {
        tauri::async_runtime::spawn_blocking(|| {
            #[cfg(target_os = "windows")]
            {
                use windows::Win32::System::Diagnostics::Debug::MessageBeep;
                use windows::Win32::UI::WindowsAndMessaging::MB_OK;
                let _ = unsafe { MessageBeep(MB_OK) };
            }
        });
    });
}

fn dispatch_interaction_sound(enabled: bool, dispatch: impl FnOnce()) {
    if enabled {
        dispatch();
    }
}

/// The Settings microphone test opens exactly the chosen device: a silent
/// fallback to the default device would report another microphone's level.
fn microphone_test_config(device_id: Option<String>) -> CaptureConfig {
    CaptureConfig {
        device_id,
        fallback_to_default: false,
        preroll: Duration::ZERO,
        ..CaptureConfig::default()
    }
}

async fn release_microphone_test(
    test: &mut MicrophoneTestState,
    audio: &mut dyn AudioCapture,
) -> Result<bool, audio::AudioError> {
    if !test.is_active() {
        return Ok(false);
    }
    audio.disarm().await?;
    test.stop();
    Ok(true)
}

#[tauri::command]
pub(crate) async fn start_microphone_test(
    app: AppHandle,
    device_id: Option<String>,
    services: State<'_, Services>,
) -> Result<(), String> {
    let mut test = services.microphone_test.lock().await;
    if services.lifecycle.phase() != PipelinePhase::Idle {
        return Err("microphone test requires an idle recording pipeline".into());
    }
    let mut audio = services.audio.lock().await;
    if !release_microphone_test(&mut test, audio.as_mut())
        .await
        .map_err(|error| format!("Microphone test could not start. {error}"))?
    {
        audio
            .disarm()
            .await
            .map_err(|error| format!("Microphone test could not start. {error}"))?;
    }
    audio
        .arm(microphone_test_config(device_id))
        .await
        .map_err(|error| format!("Microphone test could not start. {error}"))?;
    if services.lifecycle.phase() != PipelinePhase::Idle {
        audio
            .disarm()
            .await
            .map_err(|error| format!("Microphone test could not start. {error}"))?;
        return Err("microphone test was interrupted by recording".into());
    }
    let generation = test.start();
    drop(audio);
    drop(test);
    tauri::async_runtime::spawn(async move {
        let mut failed_stream = false;
        loop {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let services = app.state::<Services>();
            let mut test = services.microphone_test.lock().await;
            if !test.is_current(generation) {
                break;
            }
            let mut audio = services.audio.lock().await;
            let first_error = if failed_stream {
                None
            } else {
                audio.stream_error()
            };
            if first_error.is_some() {
                failed_stream = true;
            }
            if failed_stream {
                let released = release_microphone_test(&mut test, audio.as_mut())
                    .await
                    .is_ok();
                drop(audio);
                drop(test);
                if let Some(error) = first_error {
                    // A stable prefix lets the frontend localize the device error.
                    emit_status(
                        &app,
                        "microphone_test_failed",
                        &format!("Microphone test failed. {error}"),
                    );
                }
                if released {
                    break;
                }
                continue;
            }
            let level = audio.level();
            drop(audio);
            drop(test);
            let _ = app.emit("audio-level", level);
        }
    });
    Ok(())
}

/// Event emitted when the backend ends a microphone test the Settings page
/// did not stop itself (the main window was hidden to the tray).
pub(crate) const MICROPHONE_TEST_STOPPED_EVENT: &str = "microphone-test-stopped";

/// Release a running Settings microphone test; a no-op when none runs.
///
/// Also used when the main window is hidden to the tray: the Settings page
/// stays mounted there, so it would never stop the test itself.
pub(crate) async fn release_running_microphone_test(
    test: &tokio::sync::Mutex<MicrophoneTestState>,
    audio: &tokio::sync::Mutex<Box<dyn AudioCapture>>,
) -> Result<bool, audio::AudioError> {
    let mut test = test.lock().await;
    let mut audio = audio.lock().await;
    release_microphone_test(&mut test, audio.as_mut()).await
}

#[tauri::command]
pub(crate) async fn stop_microphone_test(services: State<'_, Services>) -> Result<(), String> {
    release_running_microphone_test(&services.microphone_test, &services.audio)
        .await
        .map_err(|error| format!("Microphone test could not stop. {error}"))?;
    Ok(())
}

#[tauri::command]
pub(crate) async fn start_recording(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
) -> Result<(), String> {
    start_recording_with_origin(app, services, state, storage, false, None).await
}

#[tauri::command]
pub(crate) async fn start_voice_translation(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
) -> Result<(), String> {
    start_voice_translation_with_origin(app, services, state, storage, false, None).await
}

#[tauri::command]
pub(crate) async fn start_speak_to_edit(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
) -> Result<(), String> {
    start_speak_to_edit_with_origin(app, services, state, storage, false, None).await
}

#[tauri::command]
pub(crate) async fn start_ask(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
) -> Result<(), String> {
    start_ask_with_origin(app, services, state, storage, false, None).await
}

pub(crate) async fn start_recording_with_origin(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
    from_shortcut: bool,
    trigger_chord: Option<String>,
) -> Result<(), String> {
    start_recording_mode(
        app,
        services,
        state,
        storage,
        StartOrigin {
            from_shortcut,
            trigger_chord,
            hold_generation: None,
            requested: None,
            smart_press: None,
        },
        PipelineMode::Dictate,
    )
    .await
}

pub(crate) async fn start_voice_translation_with_origin(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
    from_shortcut: bool,
    trigger_chord: Option<String>,
) -> Result<(), String> {
    start_recording_mode(
        app,
        services,
        state,
        storage,
        StartOrigin {
            from_shortcut,
            trigger_chord,
            hold_generation: None,
            requested: None,
            smart_press: None,
        },
        PipelineMode::Translate,
    )
    .await
}

pub(crate) async fn start_speak_to_edit_with_origin(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
    from_shortcut: bool,
    trigger_chord: Option<String>,
) -> Result<(), String> {
    start_recording_mode(
        app,
        services,
        state,
        storage,
        StartOrigin {
            from_shortcut,
            trigger_chord,
            hold_generation: None,
            requested: None,
            smart_press: None,
        },
        PipelineMode::Edit,
    )
    .await
}

pub(crate) async fn start_ask_with_origin(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
    from_shortcut: bool,
    trigger_chord: Option<String>,
) -> Result<(), String> {
    start_recording_mode(
        app,
        services,
        state,
        storage,
        StartOrigin {
            from_shortcut,
            trigger_chord,
            hold_generation: None,
            requested: None,
            smart_press: None,
        },
        PipelineMode::Ask,
    )
    .await
}

/// What a failed start publishes while it still owns the lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StartFailure {
    /// Leave the published phase: the caller's window reports the error.
    Keep,
    /// Clear a busy phase the start published (the model-preparing state).
    Idle,
    /// Publish Error with the failure, which the overlay shows as a notice.
    Error,
}

/// A hotkey start has no visible window to report a failure, so it always
/// publishes Error; a start from the main window does so only when it had
/// published a busy phase. A cancellation is never reported as a failure.
fn start_failure(
    cancelled: bool,
    from_shortcut: bool,
    published: Option<&AppPhase>,
) -> StartFailure {
    let busy = matches!(
        published,
        Some(AppPhase::Recording | AppPhase::Processing | AppPhase::Injecting)
    );
    match (cancelled, from_shortcut || busy) {
        (true, _) if busy => StartFailure::Idle,
        (true, _) => StartFailure::Keep,
        (false, true) => StartFailure::Error,
        (false, false) => StartFailure::Keep,
    }
}

const START_NO_TARGET: &str =
    "No target window was found. Click where the text should go, then try again.";
const START_SECURE_TARGET: &str =
    "Password and other protected fields cannot receive dictated text.";
const START_ELEVATED_TARGET: &str =
    "The target app runs with higher privileges, so this app cannot type into it.";
const START_MICROPHONE_NOT_FOUND: &str =
    "The selected microphone was not found. Check the microphone in Settings.";
const START_MICROPHONE_UNAVAILABLE: &str =
    "The microphone could not be opened. Check the microphone in Settings.";

/// The fixed, translatable sentence a failed start publishes for a known
/// error kind. Errors arrive as display text (often behind `command_error`'s
/// prefix) and may carry details such as a device id, which a fixed message
/// must not embed. Other errors pass through; the overlay shows a generic
/// translated message for any it does not know.
fn start_failure_message(error: &str) -> String {
    let detail = error
        .strip_prefix("local operation failed: ")
        .unwrap_or(error);
    let known = match detail {
        "no foreground target is available" => Some(START_NO_TARGET),
        "text insertion into secure controls is disabled" => Some(START_SECURE_TARGET),
        "the target cannot be accessed at this privilege level" => Some(START_ELEVATED_TARGET),
        _ if detail.starts_with("audio input device not found") => Some(START_MICROPHONE_NOT_FOUND),
        _ if [
            "microphone capture is supported on Windows only",
            "failed to enumerate audio devices",
            "failed to configure audio device",
            "failed to build input stream",
            "failed to start input stream",
        ]
        .iter()
        .any(|prefix| detail.starts_with(prefix)) =>
        {
            Some(START_MICROPHONE_UNAVAILABLE)
        }
        _ => None,
    };
    known.map_or_else(|| error.to_owned(), str::to_owned)
}

struct StartOrigin {
    from_shortcut: bool,
    trigger_chord: Option<String>,
    hold_generation: Option<u64>,
    /// When the key went down, if earlier than the start (hold-to-talk).
    requested: Option<Instant>,
    /// A Smart Dictate/Edit snapshot already taken at the key press.
    smart_press: Option<SmartPress>,
}

/// A Smart Dictate/Edit snapshot of the original field, taken when a held
/// key went down, before the hold delay.
pub(crate) struct SmartPress(Result<SmartStart, String>);

/// Where a start's Smart Dictate/Edit snapshot comes from.
enum SmartSource {
    Off,
    /// Taken when a held key went down.
    Pressed(Box<SmartStart>),
    /// Read now, at this start.
    ProbeNow,
}

/// A held key's key-down snapshot is used as is; it is never read again
/// after the hold delay. A snapshot Smart routing no longer applies to is
/// dropped, which stops its monitor.
fn smart_source(applies: bool, press: Option<SmartPress>) -> Result<SmartSource, String> {
    Ok(match (applies, press) {
        (false, _) => SmartSource::Off,
        (true, Some(SmartPress(captured))) => SmartSource::Pressed(Box::new(captured?)),
        (true, None) => SmartSource::ProbeNow,
    })
}

/// Takes the Smart Dictate/Edit snapshot of a hold-to-talk press at key-down,
/// when Smart routing applies; the microphone still opens only after the
/// hold delay. `None` when it does not apply.
pub(crate) async fn capture_smart_press(
    app: AppHandle,
    mode: PipelineMode,
    chord: String,
) -> Option<SmartPress> {
    let settings = app.state::<Storage>().get_settings().ok()?;
    if !crate::smart_dictate::applies(&settings, mode, true, false) {
        return None;
    }
    let shortcuts = voice_mode_shortcuts(&settings, mode)?.clone();
    let captured =
        tokio::task::spawn_blocking(move || smart_start(&settings, &chord, &shortcuts, true))
            .await
            .unwrap_or_else(|_| Err("recording session task failed".to_owned()));
    Some(SmartPress(captured))
}

pub(crate) async fn start_held_recording(
    app: AppHandle,
    mode: PipelineMode,
    chord: String,
    generation: u64,
    requested: Instant,
    smart_press: Option<SmartPress>,
) -> Result<(), String> {
    start_recording_mode(
        app.clone(),
        app.state::<Services>(),
        app.state::<AppState>(),
        app.state::<Storage>(),
        StartOrigin {
            from_shortcut: true,
            trigger_chord: Some(chord),
            hold_generation: Some(generation),
            requested: Some(requested),
            smart_press,
        },
        mode,
    )
    .await
}

async fn start_recording_mode(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
    origin: StartOrigin,
    mode: PipelineMode,
) -> Result<(), String> {
    // The take's start-to-ready span begins at the start request, or at
    // key-down for a held key.
    let StartOrigin {
        from_shortcut,
        trigger_chord,
        hold_generation,
        requested,
        smart_press,
    } = origin;
    let requested = requested.unwrap_or_else(Instant::now);
    // Until this take captures its own target, the overlay follows the
    // window the user is working in. Never move a running session's overlay.
    if services.lifecycle.phase() == PipelinePhase::Idle {
        recording_overlay::anchor_to_foreground();
    }
    let claimed = MODEL_CHANGE_GATE.begin_pipeline(|| {
        if let Some(generation) = hold_generation {
            let mut hold = services
                .shortcut_hold
                .lock()
                .map_err(|_| "pipeline lifecycle is unavailable")?;
            if !hold.is_current(generation) {
                return Err(cancellation_copy(mode).1);
            }
            let id = services.lifecycle.begin_start(mode)?;
            hold.bind(generation, id);
            Ok(id)
        } else {
            services.lifecycle.begin_start(mode)
        }
    });
    let operation_id = match claimed {
        Ok(id) => id,
        Err(error) => {
            // Nothing is owned, so only the overlay reports it, and only when
            // no other operation is using the overlay.
            if hold_generation.is_none()
                && from_shortcut
                && services.lifecycle.phase() == PipelinePhase::Idle
            {
                recording_overlay::show_message_notice(
                    &app,
                    recording_overlay::NoticeSeverity::Failure,
                    error,
                );
            }
            return Err(error.into());
        }
    };
    if !services.lifecycle.is_dictation_test(operation_id) {
        crate::pipeline::take_trace::PENDING.begin(operation_id, &storage, mode, requested);
        if from_shortcut {
            crate::pipeline::take_trace::PENDING.key_press(operation_id);
        }
    }
    start_claimed_recording(
        app,
        services,
        state,
        storage,
        from_shortcut,
        trigger_chord,
        mode,
        operation_id,
        smart_press,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn start_claimed_recording(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
    from_shortcut: bool,
    trigger_chord: Option<String>,
    mode: PipelineMode,
    operation_id: u64,
    smart_press: Option<SmartPress>,
) -> Result<(), String> {
    let guard = PipelineGuard {
        lifecycle: &services.lifecycle,
        id: operation_id,
    };
    let result = start_owned_recording(
        app.clone(),
        services.clone(),
        state.clone(),
        storage.clone(),
        from_shortcut,
        trigger_chord,
        mode,
        operation_id,
        smart_press,
    )
    .await;
    match result {
        // The recording keeps the lifecycle until it is stopped or cancelled.
        Ok(()) => std::mem::forget(guard),
        Err(ref error) => {
            crate::pipeline::discard_screen_prefill(&services, operation_id);
            crate::pipeline::take_trace::PENDING
                .end(operation_id, services.lifecycle.is_cancelled(operation_id));
            let (cancel_message, _) = cancellation_copy(mode);
            match start_failure(
                services.lifecycle.is_cancelled(operation_id),
                from_shortcut,
                state.phase().as_ref(),
            ) {
                StartFailure::Keep => {}
                StartFailure::Idle => emit_state(&app, &state, AppPhase::Idle, cancel_message),
                StartFailure::Error => {
                    emit_state(&app, &state, AppPhase::Error, &start_failure_message(error))
                }
            }
        }
    }
    result
}

/// The saved hotkeys of a recording mode; `None` for selected-text
/// translation, which records nothing.
fn voice_mode_shortcuts(settings: &Settings, mode: PipelineMode) -> Option<&Vec<String>> {
    match mode {
        PipelineMode::Dictate => Some(&settings.shortcuts.dictate),
        PipelineMode::Translate => Some(&settings.shortcuts.translate),
        PipelineMode::Edit => Some(&settings.shortcuts.edit),
        PipelineMode::Ask => Some(&settings.shortcuts.ask),
        PipelineMode::SelectedText => None,
    }
}

/// The `mode` of the overlay's `voice-mode` event.
fn voice_mode_event_name(mode: PipelineMode) -> &'static str {
    match mode {
        PipelineMode::Dictate => "dictate",
        PipelineMode::Translate => "translate",
        PipelineMode::Edit => "edit",
        PipelineMode::Ask => "ask",
        PipelineMode::SelectedText => SELECTED_TEXT_HISTORY_MODE,
    }
}

/// The part of a start that runs while it owns the lifecycle as Starting.
#[allow(clippy::too_many_arguments)]
async fn start_owned_recording(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
    from_shortcut: bool,
    trigger_chord: Option<String>,
    mode: PipelineMode,
    operation_id: u64,
    smart_press: Option<SmartPress>,
) -> Result<(), String> {
    let (cancel_message, cancel_error) = cancellation_copy(mode);
    let dictation_test = services.lifecycle.is_dictation_test(operation_id);
    state.set_operation(
        if dictation_test {
            types::OperationKind::DictationTest
        } else {
            types::OperationKind::Recording
        },
        operation_id,
    );
    let settings = storage.get_settings().map_err(command_error)?;
    crate::privacy::check_recording(&settings, mode).map_err(str::to_owned)?;
    let preflight_settings = settings.clone();
    if !dictation_test {
        tokio::task::spawn_blocking(move || {
            correction::preflight_recording(&preflight_settings, mode)
        })
        .await
        .map_err(|_| "recording session task failed".to_owned())?
        .map_err(|error| error.user_message().to_owned())?;
    }
    let mode_shortcuts =
        voice_mode_shortcuts(&settings, mode).ok_or("selected-text translation does not record")?;
    let active_hotkey = trigger_chord
        .as_deref()
        .unwrap_or_else(|| mode_shortcuts[0].as_str());
    let automatic =
        !dictation_test && mode == PipelineMode::Dictate && settings.automatic_voice_mode;
    // Smart Dictate/Edit reads the original target and selection once, at
    // the press, before anything else can change them.
    let smart = match smart_source(
        crate::smart_dictate::applies(&settings, mode, from_shortcut, dictation_test),
        smart_press,
    )? {
        SmartSource::Off => None,
        SmartSource::Pressed(start) => Some(*start),
        SmartSource::ProbeNow => {
            let settings = settings.clone();
            let active_hotkey = active_hotkey.to_owned();
            let shortcuts = mode_shortcuts.clone();
            Some(
                tokio::task::spawn_blocking(move || {
                    smart_start(&settings, &active_hotkey, &shortcuts, from_shortcut)
                })
                .await
                .map_err(|_| "recording session task failed".to_owned())??,
            )
        }
    };
    let smart_route = smart.as_ref().map(|start| start.route);
    // The pipeline mode that processes this take. The lifecycle keeps the
    // Dictate mode of the pressed key, so the same key stops or cancels it.
    let take_mode = smart_route.map_or(mode, crate::smart_dictate::SmartRoute::mode);
    if take_mode != mode {
        crate::pipeline::take_trace::PENDING.set_mode(operation_id, take_mode);
        crate::privacy::check_recording(&settings, take_mode).map_err(str::to_owned)?;
        let preflight_settings = settings.clone();
        tokio::task::spawn_blocking(move || {
            correction::preflight_recording(&preflight_settings, take_mode)
        })
        .await
        .map_err(|_| "recording session task failed".to_owned())?
        .map_err(|error| error.user_message().to_owned())?;
    }
    if let Some(route) = smart_route {
        crate::pipeline::take_trace::PENDING.set_route(operation_id, route.code());
    }
    let (smart_edit, mut smart_press, smart_target) = match smart {
        Some(SmartStart {
            edit,
            press,
            target,
            ..
        }) => (edit, press, target),
        None => (None, None, None),
    };
    let (mut edit_session, mut ask_session) = if smart_edit.is_some() {
        (smart_edit, None)
    } else if smart_route.is_some() {
        (None, None)
    } else if automatic || matches!(mode, PipelineMode::Edit | PipelineMode::Ask) {
        let settings = settings.clone();
        let active_hotkey = active_hotkey.to_owned();
        tokio::task::spawn_blocking(move || {
            let edit = (mode == PipelineMode::Edit)
                .then(|| EditSession::new(&settings, &active_hotkey, from_shortcut))
                .transpose()?;
            let ask = if automatic {
                Some(AskSession::automatic(
                    &settings,
                    &active_hotkey,
                    from_shortcut,
                ))
            } else {
                (mode == PipelineMode::Ask)
                    .then(|| AskSession::new(&settings, &active_hotkey, from_shortcut))
            };
            Ok::<_, String>((edit, ask))
        })
        .await
        .map_err(|_| "recording session task failed".to_owned())??
    } else {
        (None, None)
    };
    // Capture the target at the press: a model load may take minutes, and
    // the foreground window by then is not necessarily the one meant.
    let target = if let Some(route) = smart_route {
        match (route, smart_target.clone()) {
            (crate::smart_dictate::SmartRoute::Dictate, Some(target)) => {
                Some(injection::recording_target(target, from_shortcut))
            }
            // An unknown selection is never pasted over: the result is
            // delivered like a start from this app, on the clipboard.
            (crate::smart_dictate::SmartRoute::CopyOnly(_), _) => Some(TargetWindow::this_app()),
            _ => None,
        }
    } else if !dictation_test && mode != PipelineMode::Edit && mode != PipelineMode::Ask {
        Some(
            tokio::task::spawn_blocking(move || {
                SystemTextInjector::default()
                    .capture_target()
                    .map(|target| injection::recording_target(target, from_shortcut))
                    .map_err(command_error)
            })
            .await
            .map_err(|_| "recording session task failed".to_owned())??,
        )
    } else {
        None
    };
    // The overlay appears on the monitor of the window this take targets.
    let ask_target = ask_session
        .as_ref()
        .and_then(|session| match &session.capture {
            AskCapture::Selected(selection) => Some(selection.target()),
            AskCapture::Caret(target) => Some(target),
            AskCapture::Unavailable => None,
        });
    // Without a captured target (Ask with no usable context) the overlay
    // keeps the foreground anchor instead of moving to the primary monitor.
    // A start from this app has no window handle to anchor to, so it keeps
    // the foreground anchor (the app window) too.
    let context_target = app_context::recording_target(
        take_mode,
        // A copy-only take still takes its style and overlay position from
        // the field it was started in.
        smart_target
            .as_ref()
            .filter(|_| {
                matches!(
                    smart_route,
                    Some(crate::smart_dictate::SmartRoute::CopyOnly(_))
                )
            })
            .or(target.as_ref()),
        edit_session
            .as_ref()
            .map(|session| session.selection.target()),
        ask_target,
    );
    let app_context = context_target.and_then(app_context::from_target);
    services.observe_app_context(&app, app_context.as_ref());
    // Screen vocabulary and the provider's system-prompt prefill start now,
    // off this path, so both are ready by the time the take is recognized.
    // Translate and Edit always use the provider; Dictate only to correct.
    if !dictation_test
        && match take_mode {
            PipelineMode::Dictate => settings.text_correction_enabled,
            PipelineMode::Translate | PipelineMode::Edit => true,
            PipelineMode::Ask | PipelineMode::SelectedText => false,
        }
    {
        crate::pipeline::start_screen_prefill(
            &services,
            operation_id,
            &settings,
            take_mode,
            context_target,
            app_context.as_ref(),
        );
    }
    // The dictionary prompt is a local read that depends only on the mode,
    // the app context and the backend. It loads while the model readiness
    // wait, the input-monitor start and the start cue run, and is awaited
    // just before the microphone opens.
    let prompt_load = {
        let app = app.clone();
        let context = app_context::asr_prompt_context(take_mode, app_context.as_ref()).cloned();
        let backend = settings.asr_backend.clone();
        let model_id = settings.model_id.clone();
        tokio::task::spawn_blocking(move || {
            app.state::<Storage>()
                .dictionary_asr_prompt_for_model(context.as_ref(), &backend, model_id.as_deref())
                .unwrap_or_default()
        })
    };
    if let Some(target) = context_target.filter(|target| !target.is_this_app()) {
        recording_overlay::set_anchor(target.window_handle);
    }
    let preparing = services
        .model
        .get()
        .map(|status| needs_model_preparation(&status, &model_identity(&settings).0))
        .unwrap_or(true);
    if preparing {
        emit_stage(
            &app,
            &state,
            types::AppStage::PreparingModel,
            PREPARING_SPEECH_MODEL,
        );
    }
    let cancelled = wait_for_speech_model(
        &app,
        &settings,
        services.lifecycle.cancellation(operation_id)?,
    )
    .await?;
    if cancelled || services.lifecycle.is_cancelled(operation_id) {
        emit_state(&app, &state, AppPhase::Idle, cancel_message);
        return Err(cancel_error.into());
    }
    let mut live_slot = services.live.lock().await;
    let mut edit_slot = services.edit.lock().await;
    let mut ask_slot = services.ask.lock().await;
    // Every session reports a lost clipboard on drop unless its completion
    // already did, so cancellation and early returns cannot forget it.
    let report_loss = || {
        let app = app.clone();
        move || report_clipboard_not_restored(&app)
    };
    let draft = if let Some(target) = target.as_ref() {
        let target = target.clone();
        let settings = settings.clone();
        let active_hotkey = active_hotkey.to_owned();
        let mode_shortcuts = mode_shortcuts.clone();
        let report = report_loss();
        let press = smart_press.take();
        Some(
            tokio::task::spawn_blocking(move || {
                let mut draft = match press {
                    Some(press) => live_dictation::LiveDraft::from_press(target, &settings, press),
                    None => live_dictation::LiveDraft::new(
                        target,
                        &settings,
                        &active_hotkey,
                        &mode_shortcuts,
                        from_shortcut,
                        live_dictation::defers_target_insertion(mode, &settings),
                    ),
                };
                draft.injector.report_clipboard_loss_on_drop(report);
                draft
            })
            .await
            .map_err(|_| "recording session task failed".to_owned())?,
        )
    } else if !dictation_test
        && crate::live_dictation::streaming::enabled(&settings)
        && matches!(take_mode, PipelineMode::Edit | PipelineMode::Ask)
    {
        Some(live_dictation::LiveDraft::recognition_only(&settings))
    } else {
        None
    };
    // Start input monitoring before the cue. Keep the microphone closed until
    // the cue ends, preserving the no-idle-recording/no-postroll policy.
    play_start_cue_before_capture(settings.interaction_sounds, play_start_cue_to_completion).await;
    if services.lifecycle.is_cancelled(operation_id) {
        emit_state(&app, &state, AppPhase::Idle, cancel_message);
        return Err(cancel_error.into());
    }
    if let Some(session) = edit_session.as_mut() {
        session
            .injector
            .report_clipboard_loss_on_drop(report_loss());
    }
    if let Some(session) = ask_session.as_mut() {
        session
            .injector
            .report_clipboard_loss_on_drop(report_loss());
    }
    let cancel = services.lifecycle.cancellation(operation_id)?;
    if let Some(session) = edit_session.as_ref() {
        session.monitor.observe_cancellation(Some(cancel.clone()));
    }
    if let Some(session) = ask_session.as_ref() {
        if let Some(monitor) = &session.monitor {
            monitor.observe_cancellation(Some(cancel.clone()));
        }
    }
    let prompt = join_blocking(prompt_load).await.flatten();
    let target_language =
        (mode == PipelineMode::Translate).then(|| settings.translation_target_language.clone());
    let capture_config = CaptureConfig {
        retain_interrupted_audio: !dictation_test
            && matches!(
                take_mode,
                PipelineMode::Dictate | PipelineMode::Translate | PipelineMode::Edit
            )
            && storage::FailedTakeRetention::for_settings(&settings).is_some(),
        crash_spool: (!dictation_test
            && storage::FailedTakeRetention::for_settings(&settings)
                == Some(storage::FailedTakeRetention::Normal))
        .then(|| {
            crate::audio::spool::Policy::new(
                storage.inner().clone(),
                take_mode,
                target_language.as_deref(),
                edit_session
                    .as_ref()
                    .map(|session| session.selection.text()),
            )
        })
        .flatten(),
        ..capture_config(&settings)
    };
    let mut test = services.microphone_test.lock().await;
    let mut audio = services.audio.lock().await;
    release_microphone_test(&mut test, audio.as_mut())
        .await
        .map_err(command_error)?;
    drop(test);
    // Open the stream only when dictation starts. Keeping a Bluetooth headset
    // microphone armed while idle forces Windows to retain the low-fidelity
    // hands-free profile for playback.
    async {
        audio.arm(capture_config.clone()).await?;
        audio.start(capture_config).await
    }
    .await
    .map_err(command_error)?;
    if let Err(error) = services.lifecycle.mark_recording(operation_id) {
        audio.cancel().await.map_err(command_error)?;
        return Err(error.into());
    }
    crate::pipeline::take_trace::PENDING.ready(operation_id);
    let microphone_fell_back = audio.uses_fallback_device();
    drop(audio);
    *services
        .target
        .lock()
        .map_err(|_| "target service is unavailable".to_string())? = target;
    *services
        .app_context
        .lock()
        .map_err(|_| "target service is unavailable".to_string())? = app_context;
    *services
        .voice_translation_target
        .lock()
        .map_err(|_| "translation target service is unavailable".to_string())? =
        target_language.clone();
    *services
        .smart_route
        .lock()
        .map_err(|_| "target service is unavailable".to_string())? = smart_route;
    let _ = app.emit(
        "voice-mode",
        serde_json::json!({
            "mode": voice_mode_event_name(take_mode),
            "targetLanguage": target_language,
            // Shown briefly on the overlay: what the Smart key chose.
            "smartRoute": smart_route.map(crate::smart_dictate::SmartRoute::code),
            // The overlay shows the route this long, while the window is widened.
            "smartRouteMs": recording_overlay::SMART_ROUTE_DURATION.as_millis() as u64,
            "smartReason": match smart_route {
                Some(crate::smart_dictate::SmartRoute::CopyOnly(reason)) => Some(reason.code()),
                _ => None,
            },
        }),
    );
    state.clear_result();
    let live_preview = crate::privacy::live_preview_enabled(&settings);
    recording_overlay::reserve_live_subtitles(draft.is_some() && live_preview);
    if smart_route.is_some() {
        recording_overlay::reserve_smart_route();
    }
    // Before the recording is shown, so the overlay appears at Voice
    // Translate's width instead of growing right after it is shown.
    recording_overlay::set_interactive(&app, mode == PipelineMode::Translate);
    emit_state(
        &app,
        &state,
        AppPhase::Recording,
        recording_message(take_mode, microphone_fell_back),
    );
    if microphone_fell_back {
        // Shown inside the live view: the recording runs, on another device.
        recording_overlay::show_live_notice(&app, MICROPHONE_FALLBACK_HINT);
        emit_status(&app, "microphone_fallback", MICROPHONE_FALLBACK_STATUS);
    }
    *live_slot = draft.map(|draft| {
        live_dictation::start(
            app.clone(),
            operation_id,
            draft,
            prompt,
            settings.speech_locale.clone(),
            cancel,
            live_preview,
        )
    });
    *edit_slot = edit_session.take();
    *ask_slot = ask_session.take();
    drop(ask_slot);
    drop(edit_slot);
    drop(live_slot);

    let app_for_levels = app.clone();
    tauri::async_runtime::spawn(async move {
        let recording_started = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(80)).await;
            let Some(services) = app_for_levels.try_state::<Services>() else {
                break;
            };
            if services.lifecycle.phase() != PipelinePhase::Recording
                || services.lifecycle.is_cancelled(operation_id)
            {
                break;
            }
            let (level, stream_failed) = {
                let mut audio = services.audio.lock().await;
                if services.lifecycle.phase() != PipelinePhase::Recording
                    || services.lifecycle.is_cancelled(operation_id)
                {
                    break;
                }
                let failed = audio.stream_error().is_some() && !audio.recover_stream();
                (audio.level(), failed)
            };
            if let Some(reason) = automatic_stop_reason(
                operation_id,
                stream_failed,
                recording_started.elapsed(),
                MAX_RECORDING_DURATION,
            ) {
                // The same path as a user stop: the audio captured so far is
                // transcribed instead of being discarded.
                let _ = stop_recording_for(
                    app_for_levels.clone(),
                    app_for_levels.state::<Services>(),
                    app_for_levels.state::<AppState>(),
                    app_for_levels.state::<Storage>(),
                    reason,
                )
                .await;
                break;
            }
            let _ = app_for_levels.emit("audio-level", level);
        }
    });
    Ok(())
}

/// Flashed in the overlay's live view when a recording uses the default
/// microphone because the saved one is missing. Short enough for that view.
const MICROPHONE_FALLBACK_HINT: &str = "Selected microphone not found. Using the default.";

/// The main window's status for the same fallback.
const MICROPHONE_FALLBACK_STATUS: &str = "The selected microphone was not found, so this recording uses the default microphone. The saved microphone setting was not changed.";

/// The Recording phase message. Dictation names the microphone it records
/// from, which is the default one after a fallback.
fn recording_message(mode: PipelineMode, microphone_fell_back: bool) -> &'static str {
    match mode {
        PipelineMode::Translate => "Recording speech to translate.",
        PipelineMode::Edit => "Recording an edit instruction.",
        PipelineMode::Ask => "Recording an Ask instruction.",
        PipelineMode::Dictate if microphone_fell_back => "Recording from the default microphone.",
        PipelineMode::Dictate | PipelineMode::SelectedText => {
            "Recording from the selected microphone."
        }
    }
}

/// What a Smart Dictate/Edit press found and chose.
struct SmartStart {
    route: crate::smart_dictate::SmartRoute,
    /// The Speak to edit session over the probed selection.
    edit: Option<EditSession>,
    /// The press-time monitor and field identity of a Dictate route.
    press: Option<live_dictation::PressSnapshot>,
    /// The field focused at the press, when one was read.
    target: Option<TargetWindow>,
}

/// Probes the original target once and builds the routed session. A
/// selection that cannot be monitored safely refuses the start, like the
/// Speak to edit shortcut does, instead of dictating over it.
fn smart_start(
    settings: &Settings,
    active_hotkey: &str,
    shortcuts: &[String],
    from_shortcut: bool,
) -> Result<SmartStart, String> {
    smart_start_with(
        SystemTextInjector::new(injection::InjectionOptions {
            restore_clipboard: settings.clipboard_restore,
        }),
        std::sync::Arc::new(crate::input_monitor::InputMonitor::default()),
        active_hotkey,
        shortcuts,
        from_shortcut,
    )
}

fn smart_start_with(
    injector: SystemTextInjector,
    monitor: std::sync::Arc<crate::input_monitor::InputMonitor>,
    active_hotkey: &str,
    shortcuts: &[String],
    from_shortcut: bool,
) -> Result<SmartStart, String> {
    // Monitoring starts before the field is read, so input while it is read
    // (or while the model loads) is measured from the press.
    let checkpoint = monitor
        .start_for_recording(active_hotkey, shortcuts, from_shortcut)
        .then(|| monitor.checkpoint())
        .flatten();
    let probe = injector.probe_selection();
    let route = crate::smart_dictate::decide(&probe);
    Ok(match probe {
        injection::SelectionProbe::Selected(selection) => {
            let target = selection.target().clone();
            let Some(checkpoint) = checkpoint else {
                monitor.shutdown();
                return Err(
                    "Speak to edit could not monitor the original selection safely.".into(),
                );
            };
            SmartStart {
                route,
                edit: Some(EditSession::from_monitored(
                    selection, injector, monitor, checkpoint, true,
                )?),
                press: None,
                target: Some(target),
            }
        }
        injection::SelectionProbe::Empty {
            target,
            focus_identity,
        } => SmartStart {
            route,
            edit: None,
            press: Some(live_dictation::PressSnapshot::new(
                monitor,
                checkpoint,
                focus_identity,
            )),
            target: Some(target),
        },
        injection::SelectionProbe::Unknown(_) => {
            monitor.shutdown();
            SmartStart {
                route,
                edit: None,
                press: None,
                target: injector.capture_target().ok(),
            }
        }
    })
}

/// Shown on the overlay while a start waits for the speech model.
const PREPARING_SPEECH_MODEL: &str =
    "Preparing the speech model. Recording starts when it is ready.";

/// Whether a start must wait for a model load, and therefore shows the
/// preparing state instead of appearing to ignore the hotkey.
fn needs_model_preparation(status: &ModelStatus, model_id: &Option<String>) -> bool {
    !(status.state == "ready" && &status.model_id == model_id)
}

/// Waits until the speech model is ready or the start is cancelled, and
/// returns whether it was cancelled first. The load runs as its own task on
/// purpose: cancelling the start only stops this wait (the microphone never
/// opens later), while the load, including a first-use download, keeps going
/// so the next start finds the model ready. Quitting or changing the model
/// still interrupts it.
async fn wait_for_speech_model(
    app: &AppHandle,
    settings: &Settings,
    cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<bool, String> {
    let load = {
        let app = app.clone();
        let settings = settings.clone();
        tauri::async_runtime::spawn(async move {
            let services = app.state::<Services>();
            ensure_model_loaded(&app, &services, &settings)
                .await
                .map(|_| ())
        })
    };
    load_unless_cancelled(async move { load.await.map_err(command_error)? }, cancel).await
}

/// Returns `Ok(true)` as soon as `cancel` is set, without waiting for `load`.
async fn load_unless_cancelled(
    load: impl std::future::Future<Output = Result<(), String>>,
    mut cancel: tokio::sync::watch::Receiver<bool>,
) -> Result<bool, String> {
    tokio::select! {
        loaded = load => loaded.map(|()| false),
        // A closed channel means the operation is gone, which is a cancel too.
        _ = cancel.wait_for(|cancelled| *cancelled) => Ok(true),
    }
}

/// Why a recording stopped. Only `User` comes from an explicit request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StopReason {
    User,
    HoldRelease(u64),
    DictationTest(u64),
    MicrophoneDisconnected(u64),
    MaximumDuration(u64),
}

/// Decides, on each level tick, whether a recording must stop by itself. A
/// failed input stream delivers no more audio, so it wins over the time limit.
fn automatic_stop_reason(
    operation_id: u64,
    stream_failed: bool,
    elapsed: Duration,
    limit: Duration,
) -> Option<StopReason> {
    if stream_failed {
        Some(StopReason::MicrophoneDisconnected(operation_id))
    } else if elapsed >= limit {
        Some(StopReason::MaximumDuration(operation_id))
    } else {
        None
    }
}

/// Whether the input stream failed during this take, either noticed by the
/// level loop or only by the final capture (a stop within one level tick).
pub(crate) fn microphone_disconnected(
    reason: StopReason,
    artifact: &Result<audio::AudioArtifact, audio::AudioError>,
) -> bool {
    matches!(reason, StopReason::MicrophoneDisconnected(_))
        || match artifact {
            Ok(artifact) => artifact.warning.is_some(),
            Err(error) => matches!(error, audio::AudioError::StreamFailure(_)),
        }
}

pub(crate) const MICROPHONE_DISCONNECTED: &str =
    "Microphone input stopped. Transcribing the audio captured so far.";
pub(crate) const MICROPHONE_DISCONNECTED_WITHOUT_SPEECH: &str = "Microphone input stopped before usable speech was captured. Check the microphone and start a new recording.";
pub(crate) const RECORDING_LIMIT_REACHED: &str =
    "Recording reached the 15-minute limit and stopped. The audio is being transcribed.";
const MICROPHONE_DISCONNECTED_PROCESSING: &str =
    "Microphone input stopped. Transcribing what was captured.";
const RECORDING_LIMIT_PROCESSING: &str = "Recording limit reached. Transcribing.";

/// The Processing message the overlay shows. An automatic stop keeps its
/// reason visible there (the status notice appears only in the main window);
/// a user stop shows `default`.
pub(crate) fn processing_message(
    reason: StopReason,
    disconnected: bool,
    default: &'static str,
) -> &'static str {
    if disconnected || matches!(reason, StopReason::MicrophoneDisconnected(_)) {
        MICROPHONE_DISCONNECTED_PROCESSING
    } else if matches!(reason, StopReason::MaximumDuration(_)) {
        RECORDING_LIMIT_PROCESSING
    } else {
        default
    }
}

#[tauri::command]
pub(crate) async fn stop_recording(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
) -> Result<RecordingResult, String> {
    stop_recording_for(app, services, state, storage, StopReason::User).await
}

pub(crate) async fn stop_recording_for(
    app: AppHandle,
    _services: State<'_, Services>,
    _state: State<'_, AppState>,
    _storage: State<'_, Storage>,
    reason: StopReason,
) -> Result<RecordingResult, String> {
    spawn_owned_stop(async move {
        let services = app.state::<Services>();
        let state = app.state::<AppState>();
        let storage = app.state::<Storage>();
        crate::pipeline::stop::run(&app, &services, &state, &storage, reason).await
    })
    .await
    .map_err(|_| "recording stop task failed".to_owned())?
}

/// The stop owns its lifecycle guards until all blocking workers join, even
/// when its IPC/native waiter is dropped. A dropped JoinHandle detaches this
/// task; cancellation must go through the identity-bound lifecycle channel.
fn spawn_owned_stop<F>(work: F) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    tokio::spawn(work)
}

/// An output step saw the cancel and stopped before it pasted or kept a
/// copy. The commit stays unsealed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OutputCancelled;

/// How an output step (a paste or a clipboard copy) run inside the
/// lifecycle's commit ended. The commit makes a cancel either win before
/// anything is pasted or copied, or find the operation committed and do
/// nothing, so a step that ran always completes normally. The lifecycle lock
/// is held for the step, which its paste verification bounds to about a
/// second; lifecycle readers (hotkeys, Esc) wait that long instead of racing
/// the paste. The step must not use the lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommittedOutput<T> {
    Ran(T),
    /// Nothing was pasted or copied.
    Cancelled,
    /// Refused for another reason; nothing was pasted or copied.
    Refused(&'static str),
}

/// `cancelled` is asked only when the step did not run.
fn committed_output<T>(
    committed: Result<Result<T, OutputCancelled>, &'static str>,
    cancelled: impl FnOnce() -> bool,
) -> CommittedOutput<T> {
    match committed {
        Ok(Ok(output)) => CommittedOutput::Ran(output),
        Ok(Err(OutputCancelled)) => CommittedOutput::Cancelled,
        Err(_) if cancelled() => CommittedOutput::Cancelled,
        Err(error) => CommittedOutput::Refused(error),
    }
}

/// Speak to edit's irreversible step: the replacement, or the clipboard copy
/// when it fails before any paste. Returns the outcome (`None`: neither the
/// target nor the clipboard received the edit) and the detail for `None`.
pub(crate) fn commit_edit_replacement(
    lifecycle: &PipelineLifecycle,
    operation_id: u64,
    replace: impl FnOnce() -> Result<InsertResult, injection::InjectionError>,
    copy_to_clipboard: impl FnOnce() -> Result<(), injection::InjectionError>,
) -> CommittedOutput<(Option<InsertResult>, InsertionDetail)> {
    let committed = lifecycle.commit_side_effect(operation_id, || {
        let replaced = replace();
        let failure_detail = if replaced == Err(injection::InjectionError::ClipboardProtected) {
            InsertionDetail::ClipboardProtected
        } else {
            InsertionDetail::ClipboardUnavailable
        };
        Ok((
            edit_insertion_outcome(replaced, copy_to_clipboard),
            failure_detail,
        ))
    });
    committed_output(committed, || lifecycle.is_cancelled(operation_id))
}

/// Dictation's and voice translation's irreversible step: the final paste or
/// a clipboard copy. Only an insertion that saw the cancel, which neither
/// pasted nor copied, leaves the commit unsealed; any other result, an error
/// included, is committed and completes as before. Finishing a live draft
/// verifies its selection and then its paste, about two seconds at most.
pub(crate) fn commit_dictation_output(
    lifecycle: &PipelineLifecycle,
    operation_id: u64,
    output: impl FnOnce() -> Result<InsertResult, injection::InjectionError>,
) -> CommittedOutput<Result<InsertResult, injection::InjectionError>> {
    let committed = lifecycle.commit_side_effect(operation_id, || match output() {
        Err(injection::InjectionError::Cancelled) => Err(OutputCancelled),
        output => Ok(output),
    });
    committed_output(committed, || lifecycle.is_cancelled(operation_id))
}

/// Runs an Ask paste or fallback copy as a committed output step. A step
/// that ran returns its insertion label even if a cancel follows.
pub(crate) fn commit_ask_output(
    lifecycle: &PipelineLifecycle,
    operation_id: u64,
    output: impl FnOnce() -> Result<&'static str, OutputCancelled>,
) -> Result<&'static str, String> {
    match committed_output(lifecycle.commit_side_effect(operation_id, output), || {
        lifecycle.is_cancelled(operation_id)
    }) {
        CommittedOutput::Ran(insertion) => Ok(insertion),
        CommittedOutput::Cancelled => Err("ask was cancelled".into()),
        CommittedOutput::Refused(_) => Err(crate::state::OPERATION_INCOMPLETE.into()),
    }
}

/// Runs an Ask copy whose failure ends the Ask, such as the clarification
/// fallback, inside the lifecycle's commit. A failed copy keeps its error and
/// leaves the operation unsealed.
pub(crate) fn commit_ask_copy(
    lifecycle: &PipelineLifecycle,
    operation_id: u64,
    copy_to_clipboard: impl FnOnce() -> Result<(), injection::InjectionError>,
) -> Result<(), String> {
    match lifecycle.commit_side_effect(operation_id, copy_to_clipboard) {
        Ok(copied) => copied.map_err(command_error),
        Err(_) if lifecycle.is_cancelled(operation_id) => Err("ask was cancelled".into()),
        Err(_) => Err(crate::state::OPERATION_INCOMPLETE.into()),
    }
}

/// The insertion label of an Ask selection replacement or caret draft;
/// `pasted` names a confirmed paste. `None` means the target was not tried.
/// A failure before any paste falls back to the clipboard; a cancel neither
/// pastes nor copies.
pub(crate) fn ask_insertion(
    inserted: Option<Result<InsertResult, injection::InjectionError>>,
    pasted: &'static str,
    copy_to_clipboard: impl FnOnce() -> Result<(), injection::InjectionError>,
) -> Result<&'static str, OutputCancelled> {
    match inserted {
        Some(Ok(InsertResult::ClipboardPaste | InsertResult::DirectInsert)) => Ok(pasted),
        Some(Ok(InsertResult::ClipboardOnly)) => Ok("clipboard_only"),
        Some(Ok(InsertResult::PasteUnverified)) => Ok("paste_unverified"),
        Some(Err(injection::InjectionError::Cancelled)) => Err(OutputCancelled),
        Some(Err(injection::InjectionError::ClipboardChanged)) => Ok("insertion_failed"),
        Some(Err(_)) | None => Ok(ask_fallback_insertion(copy_to_clipboard())),
    }
}

pub(crate) const CLIPBOARD_NOT_RESTORED: &str =
    "Your previous clipboard contents could not be restored.";

/// Reports a lost user clipboard where no insertion notice is shown (Ask,
/// selected-text translation, cancellation). Restore clipboard was on.
pub(crate) fn report_clipboard_not_restored(app: &AppHandle) {
    emit_status(app, "clipboard_not_restored", CLIPBOARD_NOT_RESTORED);
}

/// `mode` of a selected-text translation's History row (and of its overlay
/// `voice-mode` event).
const SELECTED_TEXT_HISTORY_MODE: &str = "selected_translate";

/// `asr_provider` of a History row that involved no speech recognition.
const NO_ASR_PROVIDER: &str = "none";

/// Metric event recorded once per selected-text translation run.
const SELECTED_TEXT_METRIC: &str = "selected_text_translation";

/// The Processing message while the selection is translated.
const SELECTED_TEXT_TRANSLATING: &str = "Translating the selected text.";

/// The Injecting message while the translation replaces the selection.
const SELECTED_TEXT_REPLACING: &str = "Replacing the original selection.";

const SELECTED_TEXT_TRANSLATION_CANCELLED: &str = "Selected-text translation cancelled.";

const TRANSLATION_KEPT_IN_APP: &str =
    "The translation could not be inserted or copied to the clipboard; it is available in this app.";

const TRANSLATION_FAILED_SELECTION_UNCHANGED: &str =
    "Translation failed; the selected text was not changed.";

/// Why a selected-text translation ended without a translation. Each has a
/// fixed, localized sentence (shown as the overlay's failure notice) and a
/// fixed metric code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectedTextFailure {
    SettingsUnavailable,
    ConsentRequired,
    NoSelection,
    MonitorUnavailable,
    TranslationFailed,
    /// The lifecycle refused the replacement without a cancellation.
    Incomplete,
}

impl SelectedTextFailure {
    fn message(self) -> &'static str {
        match self {
            Self::SettingsUnavailable => "Translation settings are unavailable.",
            Self::ConsentRequired => crate::privacy::TEXT_CONSENT_REQUIRED,
            Self::NoSelection => "Select text in a supported foreground edit control.",
            Self::MonitorUnavailable => "Translation could not monitor the target safely.",
            // The selection is unchanged, so there is nothing to recover and
            // no reason to overwrite the user's clipboard with its source.
            Self::TranslationFailed => TRANSLATION_FAILED_SELECTION_UNCHANGED,
            Self::Incomplete => crate::state::OPERATION_INCOMPLETE,
        }
    }

    fn metric_code(self) -> &'static str {
        match self {
            Self::SettingsUnavailable => "settings_unavailable",
            Self::ConsentRequired => "cloud_consent_required",
            Self::NoSelection => "no_selection",
            Self::MonitorUnavailable => "monitor_unavailable",
            Self::TranslationFailed => "translation_failed",
            Self::Incomplete => "operation_incomplete",
        }
    }
}

/// How a selected-text translation ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SelectedTextEnd {
    /// A translation was produced. `None`: it reached neither the target nor
    /// the clipboard and is kept in this app.
    Delivered(Option<InsertResult>),
    Failed(SelectedTextFailure),
    Cancelled,
}

/// The terminal phase and message a selected-text translation publishes.
/// The overlay shows Error as a failure notice and hides on Completed/Idle.
fn selected_text_terminal(end: SelectedTextEnd) -> (AppPhase, &'static str) {
    match end {
        SelectedTextEnd::Delivered(Some(result)) => {
            (AppPhase::Completed, selection_translation_status(result).1)
        }
        SelectedTextEnd::Delivered(None) => (AppPhase::Error, TRANSLATION_KEPT_IN_APP),
        SelectedTextEnd::Failed(failure) => (AppPhase::Error, failure.message()),
        SelectedTextEnd::Cancelled => (AppPhase::Idle, SELECTED_TEXT_TRANSLATION_CANCELLED),
    }
}

/// `insertion_result` of a selected-text translation, with the same codes
/// as Speak to edit's replacement.
fn selected_text_insertion_label(insertion: Option<InsertResult>) -> &'static str {
    match insertion {
        Some(InsertResult::ClipboardPaste) => "clipboard_paste",
        Some(InsertResult::DirectInsert) => "caret",
        Some(InsertResult::ClipboardOnly) => "clipboard_only",
        Some(InsertResult::PasteUnverified) => "paste_unverified",
        None => "insertion_failed",
    }
}

/// The metric `(success, error_code)` of a run that was not cancelled. Like
/// the voice modes' insertion metric, only a confirmed replacement succeeds;
/// any other end records its outcome or failure code. A cancelled run
/// records no metric, as in the other modes.
fn selected_text_metric(end: SelectedTextEnd) -> Option<(bool, Option<&'static str>)> {
    match end {
        SelectedTextEnd::Delivered(Some(
            InsertResult::ClipboardPaste | InsertResult::DirectInsert,
        )) => Some((true, None)),
        SelectedTextEnd::Delivered(insertion) => {
            Some((false, Some(selected_text_insertion_label(insertion))))
        }
        SelectedTextEnd::Failed(failure) => Some((false, Some(failure.metric_code()))),
        SelectedTextEnd::Cancelled => None,
    }
}

/// The History row of a produced translation: the selection is the source,
/// the translation the processed text. There is no speech, transcript,
/// recording, or duration, so Retry is never offered for it.
#[allow(clippy::too_many_arguments)]
fn selected_text_history_item<'a>(
    source_text: &'a str,
    translation: &'a str,
    llm_provider: &'a str,
    target_language: &'a str,
    app_category: Option<&'a str>,
    latency_ms: u64,
    insertion_result: &'a str,
    insertion_detail: Option<&'a str>,
) -> NewHistoryItem<'a> {
    NewHistoryItem {
        transcript_text: "",
        processed_text: Some(translation),
        source_text: Some(source_text),
        instruction_text: None,
        action_kind: None,
        search_site: None,
        mode: SELECTED_TEXT_HISTORY_MODE,
        asr_provider: NO_ASR_PROVIDER,
        llm_provider: Some(llm_provider),
        target_language: Some(target_language),
        app_category,
        duration_ms: None,
        latency_ms: Some(latency_ms as i64),
        retry_of_id: None,
        insertion_result: Some(insertion_result),
        insertion_detail,
    }
}

/// A translation paste that was sent but could not be confirmed, for voice
/// and selected-text translation alike.
pub(crate) const TRANSLATION_PASTE_UNVERIFIED: &str =
    "Translation insertion could not be confirmed. Check the target field.";

/// A translation left on the clipboard because its target changed, for voice
/// and selected-text translation alike.
pub(crate) const TRANSLATION_TARGET_CHANGED: &str =
    "The target changed; the translation remains on the clipboard.";

/// Status kind and message for a selected-text translation outcome. A paste
/// that was sent but not confirmed may already have replaced the selection,
/// so it must not read as a target change that invites a second paste.
fn selection_translation_status(result: InsertResult) -> (&'static str, &'static str) {
    match result {
        InsertResult::ClipboardPaste | InsertResult::DirectInsert => {
            ("success", "Translation inserted.")
        }
        InsertResult::PasteUnverified => ("paste_unverified", TRANSLATION_PASTE_UNVERIFIED),
        InsertResult::ClipboardOnly => ("error", TRANSLATION_TARGET_CHANGED),
    }
}

/// Ctrl+Shift+T: translates the selection in the foreground app and replaces
/// it. It owns the lifecycle as a non-recording operation, so voice modes
/// and this translation exclude each other, and Esc, the overlay's cancel
/// button, and `cancel_recording` cancel it. A press while another operation
/// runs is ignored.
pub(crate) async fn translate_selection(app: AppHandle) {
    let services = app.state::<Services>();
    let state = app.state::<AppState>();
    let storage = app.state::<Storage>();
    // Until the selection is captured, the overlay follows the window the
    // user is working in. Never move a running session's overlay.
    if services.lifecycle.phase() == PipelinePhase::Idle {
        recording_overlay::anchor_to_foreground();
    }
    let claimed = MODEL_CHANGE_GATE.begin_pipeline(|| {
        services
            .lifecycle
            .begin_non_recording(PipelineMode::SelectedText)
    });
    let (operation_id, cancel) = match claimed {
        Ok(claimed) => claimed,
        Err(error) => {
            // As for a voice start, only a press that finds the overlay idle
            // (a speech model change) reports why; otherwise it is ignored.
            if services.lifecycle.phase() == PipelinePhase::Idle {
                recording_overlay::show_message_notice(
                    &app,
                    recording_overlay::NoticeSeverity::Failure,
                    error,
                );
                emit_status(&app, "error", error);
            }
            return;
        }
    };
    let _guard = PipelineGuard {
        lifecycle: &services.lifecycle,
        id: operation_id,
    };
    // Declared after `_guard`: no exit (a panic included) leaves a busy phase.
    let _phase_guard = crate::state::TerminalPhaseGuard::new(
        &state,
        &services.lifecycle,
        operation_id,
        SELECTED_TEXT_TRANSLATION_CANCELLED,
        |phase, message| emit_state(&app, &state, phase, message),
    );
    let started = Instant::now();
    let mut metric_context = SelectedTextMetricContext::default();
    let end = run_selected_text_translation(
        &app,
        &services,
        &state,
        &storage,
        operation_id,
        cancel,
        started,
        &mut metric_context,
    )
    .await;
    if let Some((success, error_code)) = selected_text_metric(end) {
        let _ = storage
            .metrics_for(
                PipelineMode::SelectedText,
                metric_context.app_category.as_deref(),
            )
            .add_metric(
                SELECTED_TEXT_METRIC,
                metric_context.provider.as_deref(),
                Some(started.elapsed().as_millis() as i64),
                success,
                error_code,
            );
    }
    // A delivered translation already published its outcome.
    if !matches!(end, SelectedTextEnd::Delivered(_)) {
        let (phase, message) = selected_text_terminal(end);
        emit_state(&app, &state, phase, message);
    }
}

/// The owned part of `translate_selection`. The caller publishes every end
/// except a delivered translation, which publishes its own outcome.
#[derive(Default)]
struct SelectedTextMetricContext {
    provider: Option<String>,
    app_category: Option<String>,
}

/// Run synchronous UI Automation, input-monitor or clipboard work on a
/// blocking thread instead of the async owner, as Edit and Ask do. A panic
/// there resumes in the owner, exactly as if the work had run inline, so the
/// owner's guards still settle the phase. `None` only when the runtime is
/// shutting down and the work never ran.
pub(crate) async fn on_blocking_owner<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    join_blocking(tokio::task::spawn_blocking(work)).await
}

/// The result of already spawned blocking work, with a panic resumed in the
/// awaiting owner; `None` only when the runtime shut down before it ran.
async fn join_blocking<T>(work: tokio::task::JoinHandle<T>) -> Option<T> {
    match work.await {
        Ok(value) => Some(value),
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        Err(_) => None,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_selected_text_translation(
    app: &AppHandle,
    services: &Services,
    state: &AppState,
    storage: &Storage,
    operation_id: u64,
    cancel: tokio::sync::watch::Receiver<bool>,
    started: Instant,
    metric_context: &mut SelectedTextMetricContext,
) -> SelectedTextEnd {
    let Ok(settings) = storage.get_settings() else {
        return SelectedTextEnd::Failed(SelectedTextFailure::SettingsUnavailable);
    };
    metric_context.provider = Some(settings.correction_provider.clone());
    if crate::privacy::check_text(&settings).is_err() {
        return SelectedTextEnd::Failed(SelectedTextFailure::ConsentRequired);
    }
    let mut injector = SystemTextInjector::new(InjectionOptions {
        restore_clipboard: settings.clipboard_restore,
    });
    // A lost clipboard is reported on every exit unless the outcome below
    // takes it first.
    let app_for_loss = app.clone();
    injector.report_clipboard_loss_on_drop(move || report_clipboard_not_restored(&app_for_loss));
    // UI Automation capture is synchronous; it runs on a blocking thread so
    // it never stalls the async runtime, and the injector comes back with it.
    let Some((injector, selection)) = on_blocking_owner(move || {
        let selection = injector.capture_selection();
        (injector, selection)
    })
    .await
    else {
        return SelectedTextEnd::Failed(SelectedTextFailure::Incomplete);
    };
    if services.lifecycle.is_cancelled(operation_id) {
        return SelectedTextEnd::Cancelled;
    }
    let Ok(selection) = selection else {
        return SelectedTextEnd::Failed(SelectedTextFailure::NoSelection);
    };
    // The overlay appears on the monitor of the window that holds the text.
    recording_overlay::set_anchor(selection.target().window_handle);
    let source = selection.text().to_owned();
    let app_context = app_context::from_target(selection.target());
    services.observe_app_context(app, app_context.as_ref());
    metric_context.app_category = app_context.as_ref().map(|context| context.category.clone());
    let _ = app.emit(
        "voice-mode",
        serde_json::json!({
            "mode": voice_mode_event_name(PipelineMode::SelectedText),
            "targetLanguage": settings.translation_target_language,
        }),
    );
    state.clear_result();
    state.set_operation(types::OperationKind::SelectedText, operation_id);
    emit_stage(
        app,
        state,
        types::AppStage::Translating,
        SELECTED_TEXT_TRANSLATING,
    );
    let monitor = InputMonitor::default();
    monitor.observe_cancellation(Some(cancel.clone()));
    // Starting the input-monitor helper blocks until it reports ready.
    let hotkey = settings.translation_hotkey.clone();
    let Some((monitor, checkpoint)) = on_blocking_owner(move || {
        let checkpoint = monitor
            .start_for_recording(&hotkey, &[], true)
            .then(|| monitor.checkpoint())
            .flatten();
        (monitor, checkpoint)
    })
    .await
    else {
        return SelectedTextEnd::Failed(SelectedTextFailure::Incomplete);
    };
    let Some(checkpoint) = checkpoint else {
        return SelectedTextEnd::Failed(SelectedTextFailure::MonitorUnavailable);
    };
    if services.lifecycle.is_cancelled(operation_id) {
        return SelectedTextEnd::Cancelled;
    }
    let translated = match correction::translate_text(&settings, &source, cancel).await {
        Ok(translated) => translated,
        Err(_) if services.lifecycle.is_cancelled(operation_id) => {
            return SelectedTextEnd::Cancelled
        }
        Err(correction::CorrectionError::Cancelled) => return SelectedTextEnd::Cancelled,
        Err(_) => return SelectedTextEnd::Failed(SelectedTextFailure::TranslationFailed),
    };
    if services.lifecycle.is_cancelled(operation_id) {
        return SelectedTextEnd::Cancelled;
    }
    emit_state(app, state, AppPhase::Injecting, SELECTED_TEXT_REPLACING);
    // The replacement is the irreversible step. Running it inside the
    // lifecycle's commit makes a cancel either win before anything is pasted
    // or copied, or find the operation committed and do nothing. The
    // lifecycle lock is held for the replacement, which its paste
    // verification bounds to about a second; lifecycle readers (hotkeys,
    // Esc) wait that long instead of racing the paste. Like Edit and Ask,
    // the replacement runs on a blocking thread, not the async owner.
    let app_for_replacement = app.clone();
    let replacement = translated.clone();
    // The monitor comes back too, so it stops at the end of this owner as
    // before.
    let Some((injector, _monitor, committed)) = on_blocking_owner(move || {
        let services = app_for_replacement.state::<Services>();
        let committed = services.lifecycle.commit_side_effect(operation_id, || {
            let replaced =
                injector.replace_selection(&selection, &replacement, &monitor, checkpoint);
            // A replacement error happens before any paste, so the selection
            // is unchanged and the clipboard is the fallback.
            let failure_detail = if replaced == Err(injection::InjectionError::ClipboardProtected) {
                InsertionDetail::ClipboardProtected
            } else {
                InsertionDetail::ClipboardUnavailable
            };
            let insertion =
                edit_insertion_outcome(replaced, || injector.copy_to_clipboard(&replacement));
            Ok::<_, std::convert::Infallible>((insertion, failure_detail))
        });
        (injector, monitor, committed)
    })
    .await
    else {
        // The blocking task never ran (the runtime is shutting down), so
        // nothing was pasted or copied.
        return SelectedTextEnd::Failed(SelectedTextFailure::Incomplete);
    };
    let (insertion, failure_detail) = match committed {
        Ok(Ok(outcome)) => {
            // What Paste last result re-inserts: delivered, or tried to be.
            services.last_insertion.record_delivery(
                &services.lifecycle,
                operation_id,
                PipelineMode::SelectedText,
                &translated,
            );
            outcome
        }
        Ok(Err(never)) => match never {},
        // Nothing was pasted or copied.
        Err(_) if services.lifecycle.is_cancelled(operation_id) => {
            return SelectedTextEnd::Cancelled
        }
        Err(_) => return SelectedTextEnd::Failed(SelectedTextFailure::Incomplete),
    };
    let clipboard_lost = injector.take_clipboard_not_restored();
    let restore_detail =
        insertion.and_then(|result| InsertionDetail::for_confirmed_paste(result, clipboard_lost));
    // Insertion has returned; persistence is not insertion.
    recording_overlay::set_phase(app, &AppPhase::Completed);
    let insertion_label = selected_text_insertion_label(insertion);
    let insertion_detail = insertion
        .is_none()
        .then_some(failure_detail)
        .or(restore_detail)
        .map(InsertionDetail::code);
    let history_status = save_history(
        storage,
        &selected_text_history_item(
            &source,
            &translated,
            settings.correction_provider.as_str(),
            settings.translation_target_language.as_str(),
            app_context::history_category(app_context.as_ref()),
            started.elapsed().as_millis() as u64,
            insertion_label,
            insertion_detail,
        ),
        None,
    );
    let end = SelectedTextEnd::Delivered(insertion);
    let (phase, message) = selected_text_terminal(end);
    match insertion {
        Some(result) => {
            let (kind, message) = selection_translation_status(result);
            let snapshot = state.complete(translated, message.into());
            let _ = app.emit("app-state", snapshot);
            emit_status(app, kind, message);
            if !result.confirmed() || clipboard_lost {
                recording_overlay::show_insertion_notice(
                    app,
                    injection::notice_outcome(insertion_label, clipboard_lost),
                    insertion_detail,
                );
            }
        }
        None => {
            // Not inserted, and the clipboard was unavailable or protected
            // under Restore clipboard: keep the translation in this app.
            let _ = app.emit("app-state", state.publish_result(translated));
            emit_state(app, state, phase, message);
            recording_overlay::show_insertion_notice(
                app,
                injection::notice_outcome(insertion_label, clipboard_lost),
                insertion_detail,
            );
        }
    }
    report_history_save_warning(app, history_status);
    if clipboard_lost {
        report_clipboard_not_restored(app);
    }
    end
}

/// Where an answer goes when it was neither inserted nor shown in the answer
/// panel. A copy that failed, or was refused because Restore clipboard could
/// not save the user's clipboard, leaves the result only in this app's window.
pub(crate) fn ask_fallback_insertion(
    copied: Result<(), injection::InjectionError>,
) -> &'static str {
    match copied {
        Ok(()) => "clipboard_only",
        Err(injection::InjectionError::ClipboardProtected) => "clipboard_protected",
        Err(_) => "insertion_failed",
    }
}

pub(crate) fn ask_completion_message(insertion: &str) -> &'static str {
    match insertion {
        "paste_unverified" => {
            "Ask insertion could not be confirmed. Check the target field."
        }
        "clipboard_only" => "Ask result is on the clipboard.",
        "insertion_failed" => {
            "The Ask result could not be inserted or copied to the clipboard; it is available in this app."
        }
        "clipboard_protected" => {
            "Your clipboard could not be saved for restoring, so it was left unchanged; the Ask result is available in this app."
        }
        _ => "Ask completed.",
    }
}

pub(crate) fn require_ask_spoken_input(spoken: &str) -> Result<(), String> {
    if spoken.trim().is_empty() {
        Err("No Ask instruction was captured.".into())
    } else {
        Ok(())
    }
}

pub(crate) fn action_name(action: &ask::AskAction) -> &'static str {
    match action {
        ask::AskAction::Rewrite => "rewrite",
        ask::AskAction::Shorten => "shorten",
        ask::AskAction::Expand => "expand",
        ask::AskAction::ChangeTone => "change_tone",
        ask::AskAction::Summarize => "summarize",
        ask::AskAction::Explain => "explain",
        ask::AskAction::Translate { .. } => "translate",
        ask::AskAction::Answer => "answer",
        ask::AskAction::Draft => "draft",
        ask::AskAction::Search { .. } => "search",
    }
}
pub(crate) fn search_site_name(site: ask::SearchSite) -> &'static str {
    match site {
        ask::SearchSite::Google => "google",
        ask::SearchSite::YouTube => "youtube",
        ask::SearchSite::AmazonJapan => "amazon_japan",
        ask::SearchSite::GitHub => "github",
    }
}

#[cfg(target_os = "windows")]
pub(crate) fn open_fixed_search(url: &str) -> Result<(), String> {
    use windows::{
        core::{HSTRING, PCWSTR},
        Win32::{
            Foundation::HWND,
            UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL},
        },
    };
    let url = HSTRING::from(url);
    let result = unsafe {
        ShellExecuteW(
            HWND::default(),
            None,
            PCWSTR(url.as_ptr()),
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        Err("The fixed search could not be opened.".into())
    } else {
        Ok(())
    }
}
#[cfg(not(target_os = "windows"))]
fn open_fixed_search(_: &str) -> Result<(), String> {
    Err("Search launch is only supported on Windows.".into())
}

fn persistence_warning(
    history_failed: bool,
    metric_failed: bool,
) -> Option<(&'static str, &'static str)> {
    match (history_failed, metric_failed) {
        (true, true) => Some((
            "history_and_metric_save_failed",
            "Text was published, but History and usage metrics could not be saved.",
        )),
        (true, false) => Some((
            "history_save_failed",
            "Text was published, but History could not be saved.",
        )),
        (false, true) => Some((
            "metric_save_failed",
            "Text was published, but usage metrics could not be saved.",
        )),
        (false, false) => None,
    }
}

pub(crate) fn completion_persistence_warning(
    history_status: HistorySaveStatus,
    metric_failed: bool,
) -> Option<(&'static str, &'static str)> {
    if history_status == HistorySaveStatus::AudioUnavailable {
        return if metric_failed {
            Some((
                "history_audio_and_metric_save_failed",
                "History text was saved, but the recording and usage metrics could not be retained.",
            ))
        } else {
            Some((
                "history_audio_unavailable",
                "History text was saved, but the recording could not be retained.",
            ))
        };
    }
    persistence_warning(history_status == HistorySaveStatus::Failed, metric_failed)
}

const AUTOSTART_UNCHANGED_IN_DEBUG: &str =
    "Debug builds do not change startup at Windows sign-in; only the setting was saved.";

#[derive(Debug, PartialEq, Eq)]
enum AutostartUpdate {
    Unchanged,
    /// Register (`true`) or remove (`false`) the sign-in Run entry.
    Apply(bool),
    SkippedInDebugBuild,
}

/// The autostart plugin registers the currently running executable. A debug
/// executable depends on Vite's dev server and cannot run on its own at
/// sign-in, so a debug build never writes or removes the Run entry owned by
/// an installed/release build, even with LVI_USE_RELEASE_DATA=1 (startup
/// skips it the same way).
fn autostart_update(previous: bool, desired: bool, debug_build: bool) -> AutostartUpdate {
    if previous == desired {
        AutostartUpdate::Unchanged
    } else if debug_build {
        AutostartUpdate::SkippedInDebugBuild
    } else {
        AutostartUpdate::Apply(desired)
    }
}

/// The single persistence step of `update_settings`. Settings and their
/// History retention (including the History-off purge) commit in one SQLite
/// transaction, so a failed settings write cannot erase History and an insert
/// cannot observe the old settings after the purge. Shortcut registrations are
/// rolled back by `shortcuts::update_registrations` when this fails.
/// Returns the new settings revision.
fn persist_settings(storage: &Storage, settings: &Settings) -> Result<u64, String> {
    storage
        .update_settings_and_apply_history_policy(settings)
        .map_err(command_error)
}

/// Names each inactive saved shortcut; the frontend localizes the fixed text
/// and the action names.
fn startup_shortcut_warning(inactive: &[String]) -> Option<String> {
    (!inactive.is_empty()).then(|| {
        format!(
            "Some saved hotkeys overlap or could not be registered. Change them in Settings. Inactive: {}",
            inactive.join(", ")
        )
    })
}

#[tauri::command]
pub(crate) fn get_startup_hotkey_warning(services: State<'_, Services>) -> Option<String> {
    startup_shortcut_warning(
        &services
            .inactive_shortcuts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    )
}

pub(crate) fn emit_correction_preview(app: &AppHandle, text: &str, stage: &str) {
    let _ = app.emit(
        "correction-preview",
        serde_json::json!({ "text": text, "stage": stage }),
    );
}

fn next_translation_target(languages: &[String], current: &str) -> Option<String> {
    let current_index = languages
        .iter()
        .position(|language| language == current)
        .unwrap_or(0);
    languages
        .get((current_index + 1) % languages.len().max(1))
        .cloned()
}

/// Persists the target after `active` (the recording's target, falling back
/// to the saved one). Holding the settings-write lock keeps this
/// read-modify-write from reverting a concurrent `update_settings`.
fn store_next_translation_target(
    storage: &Storage,
    active: Option<&str>,
) -> Result<types::SettingsSnapshot, String> {
    let _settings_writes = storage.lock_settings_writes().map_err(command_error)?;
    let mut settings = storage.get_settings().map_err(command_error)?;
    let current = active.unwrap_or(settings.translation_target_language.as_str());
    settings.translation_target_language =
        next_translation_target(&settings.translation_target_languages, current)
            .ok_or("at least one translation target language is required")?;
    let revision = storage.update_settings(&settings).map_err(command_error)?;
    Ok(types::SettingsSnapshot { settings, revision })
}

#[tauri::command]
pub(crate) async fn cycle_voice_translation_target(
    app: AppHandle,
    services: State<'_, Services>,
    storage: State<'_, Storage>,
) -> Result<String, String> {
    let _update_guard = services.settings_update.lock().await;
    // An async command runs off the main thread. Settings saves can hold the
    // settings-write lock while the global-shortcut plugin waits on that
    // thread; waiting for the lock here must not block shortcut registration.
    let mut active = services
        .voice_translation_target
        .lock()
        .map_err(|_| "translation target service is unavailable".to_string())?;
    if services.lifecycle.phase() != PipelinePhase::Recording
        || services.lifecycle.mode() != Some(PipelineMode::Translate)
    {
        return Err("voice translation is not recording".into());
    }
    let snapshot = store_next_translation_target(&storage, active.as_deref())?;
    let next = snapshot.settings.translation_target_language.clone();
    *active = Some(next.clone());
    let _ = app.emit("settings-changed", snapshot);
    let _ = app.emit(
        "voice-mode",
        serde_json::json!({ "mode": "translate", "targetLanguage": next }),
    );
    Ok(next)
}

#[tauri::command]
pub(crate) async fn cancel_recording(
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
) -> Result<(), String> {
    let mode = services.lifecycle.mode().unwrap_or(PipelineMode::Dictate);
    let (cancel_message, _) = cancellation_copy(mode);
    let cancelled = cancel_pipeline_operation_with_storage(
        &services.lifecycle,
        &services.audio,
        &services.target,
        &services.voice_translation_target,
        &services.live,
        &services.edit,
        &services.ask,
        None,
        Some(&storage),
        || emit_state(&app, &state, AppPhase::Idle, cancel_message),
    )
    .await?;
    if cancelled.is_none() {
        return Ok(());
    }
    // A cancelled take's in-flight prefill stops and its state is released.
    crate::pipeline::discard_cancelled_screen_prefill(&services);
    recording_overlay::set_interactive(&app, false);
    if cancelled == Some(PipelinePhase::Recording) {
        play_stop_cue(
            storage
                .get_settings()
                .map(|settings| settings.interaction_sounds)
                .unwrap_or(false),
        );
    }
    Ok(())
}

/// Runs its callback once when dropped, on every exit path.
struct OnDrop<F: FnOnce()>(Option<F>);

impl<F: FnOnce()> Drop for OnDrop<F> {
    fn drop(&mut self) {
        if let Some(callback) = self.0.take() {
            callback();
        }
    }
}

/// Cancels the active operation. A cancelled recording is released here, and
/// `publish_cancelled` runs on every exit (audio or live errors included)
/// before the lifecycle is released, so its Idle phase can neither be skipped
/// nor overwrite a newer recording. Starting and Processing keep their owner,
/// which publishes their terminal phase.
#[allow(clippy::too_many_arguments)]
#[cfg(test)]
async fn cancel_pipeline_operation(
    lifecycle: &PipelineLifecycle,
    audio: &tokio::sync::Mutex<Box<dyn AudioCapture>>,
    target: &Mutex<Option<TargetWindow>>,
    translation_target: &Mutex<Option<String>>,
    live: &tokio::sync::Mutex<Option<live_dictation::LiveTask>>,
    edit: &tokio::sync::Mutex<Option<EditSession>>,
    ask: &tokio::sync::Mutex<Option<AskSession>>,
    publish_cancelled: impl FnOnce(),
) -> Result<Option<PipelinePhase>, String> {
    cancel_pipeline_operation_for(
        lifecycle,
        audio,
        target,
        translation_target,
        live,
        edit,
        ask,
        None,
        publish_cancelled,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cancel_pipeline_operation_for(
    lifecycle: &PipelineLifecycle,
    audio: &tokio::sync::Mutex<Box<dyn AudioCapture>>,
    target: &Mutex<Option<TargetWindow>>,
    translation_target: &Mutex<Option<String>>,
    live: &tokio::sync::Mutex<Option<live_dictation::LiveTask>>,
    edit: &tokio::sync::Mutex<Option<EditSession>>,
    ask: &tokio::sync::Mutex<Option<AskSession>>,
    expected: Option<u64>,
    publish_cancelled: impl FnOnce(),
) -> Result<Option<PipelinePhase>, String> {
    cancel_pipeline_operation_with_storage(
        lifecycle,
        audio,
        target,
        translation_target,
        live,
        edit,
        ask,
        expected,
        None,
        publish_cancelled,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn cancel_pipeline_operation_with_storage(
    lifecycle: &PipelineLifecycle,
    audio: &tokio::sync::Mutex<Box<dyn AudioCapture>>,
    target: &Mutex<Option<TargetWindow>>,
    translation_target: &Mutex<Option<String>>,
    live: &tokio::sync::Mutex<Option<live_dictation::LiveTask>>,
    edit: &tokio::sync::Mutex<Option<EditSession>>,
    ask: &tokio::sync::Mutex<Option<AskSession>>,
    expected: Option<u64>,
    storage: Option<&Storage>,
    publish_cancelled: impl FnOnce(),
) -> Result<Option<PipelinePhase>, String> {
    let Some((operation_id, phase)) = lifecycle.cancel_for(expected)? else {
        return Ok(None);
    };
    // Starting and Processing already have an owner. Releasing their lifecycle
    // here would allow a new recording to race their remaining writes/cleanup.
    if phase != PipelinePhase::Recording {
        if phase == PipelinePhase::Processing {
            if let Some(storage) = storage {
                if let Some(checkpoint) = storage.stopping_checkpoint(operation_id) {
                    storage
                        .discard_capture_spool(&checkpoint)
                        .map_err(command_error)?;
                } else {
                    // Stop may have claimed the operation just before registering its
                    // checkpoint. The recorder lock serializes that handoff.
                    let audio = audio.lock().await;
                    let checkpoint = storage.stopping_checkpoint(operation_id).or_else(|| {
                        lifecycle.cancellation(operation_id).ok()?;
                        audio.checkpoint()
                    });
                    if let Some(checkpoint) = checkpoint {
                        storage
                            .discard_capture_spool(&checkpoint)
                            .map_err(command_error)?;
                    }
                }
            }
        }
        return Ok(Some(phase));
    }
    // A recording cancelled before any stop ends its take here.
    crate::pipeline::take_trace::PENDING.end(operation_id, true);
    let _guard = PipelineGuard {
        lifecycle,
        id: operation_id,
    };
    // Declared after `_guard`, so it runs first, while this cancel owns the
    // lifecycle.
    let _published = OnDrop(Some(publish_cancelled));
    if let Ok(mut target) = target.lock() {
        target.take();
    }
    // Pause preview before shutdown where available, then invalidate the take
    // at the recorder before waiting for the device.
    if let Some(task) = live.lock().await.as_ref() {
        task.signal_stop();
    }
    let audio_result = {
        let mut audio = audio.lock().await;
        audio.cancel().await
    };
    let live_task = live.lock().await.take();
    edit.lock().await.take();
    ask.lock().await.take();
    // Startup publishes the target language before releasing `live`. Clear it
    // while this operation still owns the lifecycle, so a later recording's
    // target is never removed.
    if let Ok(mut language) = translation_target.lock() {
        language.take();
    }
    if let Some(task) = live_task {
        drop(task.finish().await?);
    }
    audio_result.map_err(command_error)?;
    Ok(Some(phase))
}

/// The completion status when AI correction stopped at an output token
/// limit: the local server's configurable limit or a cloud provider's budget.
pub(crate) fn output_limit_inserted_message(
    error: &correction::CorrectionError,
) -> Option<&'static str> {
    match error {
        correction::CorrectionError::OutputLimit => Some("AI correction stopped at the local output token limit; the original transcript was inserted. Increase the local output token limit."),
        correction::CorrectionError::ProviderOutputLimit => Some("AI correction stopped at the AI provider's output token limit; the original transcript was inserted. Lower the reasoning effort or choose a different model."),
        _ => None,
    }
}

pub(crate) fn ai_command_error(
    app: &AppHandle,
    error: &correction::CorrectionError,
    outcome: FailureOutcome,
) -> String {
    let message = correction::failure_message(error, outcome);
    emit_ai_failure(app, "ai_provider_failed", error, outcome, &message);
    message
}

pub(crate) fn correction_failure_status(error: &correction::CorrectionError) -> String {
    correction::failure_message(error, FailureOutcome::UsingTranscript)
}

pub(crate) fn edit_failure_message(error: &correction::CorrectionError) -> String {
    correction::failure_message(error, FailureOutcome::UnchangedSelection)
}
/// Metric code for a failed correction; validator rejects stay countable.
pub(crate) fn correction_failure_metric_code(error: &correction::CorrectionError) -> &'static str {
    match error {
        correction::CorrectionError::ProtectedContentChanged(kind) => kind.metric_code(),
        _ => error.failure_code(),
    }
}

#[tauri::command]
pub(crate) async fn open_diagnostics_folder(app: AppHandle) -> Result<(), String> {
    const FAILED: &str = "The diagnostics folder could not be opened.";
    tokio::task::spawn_blocking(move || {
        let directory = app.path().app_log_dir().map_err(|_| FAILED.to_owned())?;
        std::fs::create_dir_all(&directory).map_err(|_| FAILED.to_owned())?;
        open_fixed_search(&directory.to_string_lossy()).map_err(|_| FAILED.to_owned())
    })
    .await
    .map_err(|_| FAILED.to_owned())?
}

async fn storage_task<T: Send + 'static>(
    run: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(run)
        .await
        .map_err(|_| "storage task failed".to_string())?
}

#[tauri::command]
pub(crate) async fn get_storage_diagnostics(
    storage: State<'_, Storage>,
) -> Result<crate::storage::StorageDiagnostics, String> {
    let storage = storage.inner().clone();
    storage_task(move || storage.diagnostics().map_err(command_error)).await
}

#[tauri::command]
pub(crate) async fn get_worker_health(
    services: State<'_, Services>,
) -> Result<crate::asr::WorkerHealth, String> {
    tokio::time::timeout(Duration::from_secs(60), services.transcriber.health())
        .await
        .map_err(|_| "The worker health check could not be completed.".to_owned())?
        .map_err(|_| "The worker health check could not be completed.".to_owned())
}

#[tauri::command]
pub(crate) async fn get_settings(
    storage: State<'_, Storage>,
) -> Result<types::SettingsSnapshot, String> {
    let storage = storage.inner().clone();
    storage_task(move || storage.get_settings_snapshot().map_err(command_error)).await
}

#[tauri::command]
pub(crate) async fn get_ui_preferences(
    storage: State<'_, Storage>,
) -> Result<serde_json::Value, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        let snapshot = storage.get_settings_snapshot().map_err(command_error)?;
        Ok(
            serde_json::json!({"revision": snapshot.revision, "settings": {
                "uiLanguage": snapshot.settings.ui_language, "theme": snapshot.settings.theme
            }}),
        )
    })
    .await
}

#[tauri::command]
pub(crate) fn get_shortcut_warning(services: State<'_, Services>) -> Vec<String> {
    services
        .inactive_shortcuts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[tauri::command]
pub(crate) fn set_shortcut_capture(
    services: State<'_, Services>,
    capture_id: u64,
    active: bool,
) -> Result<(), String> {
    if active && services.lifecycle.phase() != crate::state::PipelinePhase::Idle {
        return Err("Finish the current recording before recording a shortcut.".into());
    }
    let mut capture = services.shortcut_capture.lock().map_err(command_error)?;
    if active {
        capture.begin(capture_id);
    } else {
        capture.end(capture_id);
    }
    Ok(())
}

/// Names the stored settings fields this build could not read and replaces
/// in memory (content-free JSON keys such as `historyRetention` or
/// `shortcuts.ask`, or `unreadable` for the whole row). The Settings page
/// fetches this on mount, so the notice does not depend on a startup event.
#[tauri::command]
pub(crate) async fn get_settings_repair_status(
    storage: State<'_, Storage>,
) -> Result<Vec<String>, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        storage
            .settings_repair_status()
            .map(|repairs| repairs.fields())
            .map_err(command_error)
    })
    .await
}

/// Saves the current values of the replaced fields, so a user who wants the
/// fallback values keeps them. Returns the fields still replaced afterwards.
#[tauri::command]
pub(crate) async fn persist_repaired_settings(
    services: State<'_, Services>,
    storage: State<'_, Storage>,
) -> Result<Vec<String>, String> {
    let _update_guard = services.settings_update.lock().await;
    let _settings_writes = storage.lock_settings_writes().map_err(command_error)?;
    storage.persist_repaired_settings().map_err(command_error)?;
    storage
        .settings_repair_status()
        .map(|repairs| repairs.fields())
        .map_err(command_error)
}

/// Applies `patch`, the changed top-level settings keys in their JSON form,
/// to `stored`, so a save never rewrites keys it does not name. A key that is
/// not a settings field, or a value that does not decode, rejects the patch.
fn apply_settings_patch(
    stored: &Settings,
    patch: serde_json::Map<String, serde_json::Value>,
) -> Result<Settings, String> {
    let explicit_consent = patch.contains_key("cloudConsents");
    let serde_json::Value::Object(mut merged) =
        serde_json::to_value(stored).map_err(|error| error.to_string())?
    else {
        return Err("stored settings are not an object".into());
    };
    for (key, value) in patch {
        let Some(field) = merged.get_mut(&key) else {
            return Err(format!("unknown settings field: {key}"));
        };
        *field = value;
    }
    let mut settings: Settings = serde_json::from_value(serde_json::Value::Object(merged))
        .map_err(|error| format!("invalid settings value: {error}"))?;
    let new_style_rule = settings
        .learned_style_rules
        .iter()
        .any(|rule| !stored.learned_style_rules.contains(rule));
    if new_style_rule
        && (!settings.personalization_learning
            || settings.history_retention == types::HistoryRetention::Never)
    {
        return Err("Enable learning and History before saving a learned style preference.".into());
    }
    if settings.asr_backend != stored.asr_backend
        || settings.qwen_demo_streaming != stored.qwen_demo_streaming
        || crate::privacy::asr_consent_key(&settings) != crate::privacy::asr_consent_key(stored)
    {
        let current = crate::privacy::asr_consent_key(&settings);
        settings.cloud_consents.retain(|key| {
            !key.starts_with("asr:")
                || (explicit_consent
                    && settings.asr_backend == "openai-compatible"
                    && *key == current)
        });
    }
    Ok(settings)
}

/// Saves `patch` (see `apply_settings_patch`) over the stored settings and
/// returns them with their new revision, which `settings-changed` carries
/// too.
#[tauri::command]
pub(crate) async fn update_settings(
    app: AppHandle,
    patch: serde_json::Map<String, serde_json::Value>,
    services: State<'_, Services>,
    storage: State<'_, Storage>,
) -> Result<types::SettingsSnapshot, String> {
    let _update_guard = services.settings_update.lock().await;
    // The command is async, so waiting here never blocks the main thread
    // needed by global-shortcut registration. Keep this guard from reading
    // the settings the patch applies to through the single transactional
    // settings/History persistence step.
    let (previous, settings, revision, _model_change) = {
        let _settings_writes = storage.lock_settings_writes().map_err(command_error)?;
        let previous = storage.get_settings().map_err(command_error)?;
        let settings = apply_settings_patch(&previous, patch)?;
        settings.validate()?;
        crate::environment::register_provider_keys(&settings);
        if !previous.setup_complete
            && settings.setup_complete
            && !is_prepared_model(&services.model.get()?, &settings)
        {
            return Err("Load the selected speech model before finishing setup.".into());
        }
        // Held until the transcriber is reconfigured and its status reset;
        // recording starts and Retry fail fast meanwhile instead of waiting.
        let model_change =
            MODEL_CHANGE_GATE.begin_change(&previous, &settings, || services.lifecycle.phase())?;
        // Keep the held route registered until its physical key-up arrives.
        // The press path takes this same lock before checking the live route.
        let hold = services
            .shortcut_hold
            .lock()
            .map_err(|_| "pipeline lifecycle is unavailable")?;
        hold.check_settings_update(&previous, &settings)?;
        let old_routes = services
            .shortcut_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let desired_routes =
            shortcuts::desired_routes_for_update(&previous, &settings, &old_routes)?;
        if cfg!(debug_assertions) && settings.auto_start && !previous.auto_start {
            return Err(
            "autostart cannot be enabled from a development build; install and run a release build"
                .into(),
        );
        }
        // Held until the new routes are published, so the Esc cancel chord
        // follower cannot re-register Esc from the old routes in between.
        let mut cancel_chord = services
            .cancel_chord_registered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let phase = services.lifecycle.phase();
        let mut revision = None;
        let registration = shortcuts::update_registrations_with_cancel_chord(
            &mut cancel_chord,
            phase,
            &old_routes,
            &desired_routes,
            |chord| app.global_shortcut().register(chord),
            |chord| app.global_shortcut().unregister(chord),
            || {
                revision = Some(persist_settings(&storage, &settings)?);
                Ok(())
            },
        );
        registration?;
        // Registration succeeds only after the settings were persisted.
        let revision = revision.ok_or("settings were not saved")?;
        forget_last_insertion_if_history_off(&settings, &services.last_insertion);
        // A held Paste last result chord may lose its key-up while routes change.
        if let Ok(mut latch) = services.paste_last_press.lock() {
            latch.reset();
        }
        let inactive = shortcuts::inactive_descriptions(&settings, &desired_routes)?;
        *services
            .shortcut_routes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = desired_routes;
        drop(cancel_chord);
        drop(hold);
        *services
            .inactive_shortcuts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = inactive;
        (previous, settings, revision, model_change)
    };
    match autostart_update(
        previous.auto_start,
        settings.auto_start,
        cfg!(debug_assertions),
    ) {
        AutostartUpdate::Unchanged => {}
        AutostartUpdate::SkippedInDebugBuild => {
            emit_status(
                &app,
                "autostart_unchanged_in_debug",
                AUTOSTART_UNCHANGED_IN_DEBUG,
            );
        }
        AutostartUpdate::Apply(enable) => {
            let result = if enable {
                app.autolaunch().enable()
            } else {
                app.autolaunch().disable()
            };
            if let Err(error) = result {
                emit_status(
                    &app,
                    "autostart_update_failed",
                    &format!("Autostart update failed: {error}"),
                );
            }
        }
    }
    let model_configuration_changed = worker_configuration_changed(&previous, &settings);
    if model_configuration_changed {
        let worker_settings = settings.clone();
        let command =
            tokio::task::spawn_blocking(move || worker_command_for_settings(&worker_settings))
                .await
                .map_err(|_| "settings task failed".to_owned())?;
        services.transcriber.reconfigure(command).await;
    } else if decision_configuration_changed(&previous, &settings) {
        // Release optional VRAM under the same maintenance gate, preserving
        // the speech model and its ready status.
        if services.transcriber.unload_decision().await.is_err() {
            emit_status(&app, "decision_model_unload_failed", "The decision model could not be released. Restart the app if GPU memory remains in use.");
        }
    }
    if model_configuration_changed {
        let (model_id, detail) = model_identity(&settings);
        let status = ModelStatus {
            model_id,
            quantization: settings.model_quantization.clone(),
            installed: false,
            state: "not_loaded".into(),
            detail,
        };
        // A settings save takes the status from any load still running.
        services.model.replace(status.clone())?;
        let _ = app.emit("model-status", status);
    }
    crate::pipeline::sync_local_prefix_warmup(&services, &previous, &settings);
    let snapshot = types::SettingsSnapshot { settings, revision };
    let _ = app.emit("settings-changed", &snapshot);
    Ok(snapshot)
}

/// Settings that require a new worker command (`reconfigure` kills the worker).
fn worker_configuration_changed(previous: &Settings, next: &Settings) -> bool {
    worker_configuration_changed_with(previous, next, worker_command_for_settings)
}

fn worker_configuration_changed_with(
    previous: &Settings,
    next: &Settings,
    speech_cpp_command: impl Fn(&Settings) -> asr::WorkerCommand,
) -> bool {
    // Several settings and the environment together select the native
    // speech.cpp device or its Python adapter, so only the resulting command
    // tells whether the worker changes.
    if previous.asr_backend == "speech-cpp" && next.asr_backend == "speech-cpp" {
        return speech_cpp_command(previous) != speech_cpp_command(next);
    }
    worker_command_inputs(previous) != worker_command_inputs(next)
        || crate::worker_device_policy(previous) != crate::worker_device_policy(next)
        || previous.model_quantization != next.model_quantization
        || previous.offline_only != next.offline_only
        || previous.qwen_demo_streaming != next.qwen_demo_streaming
}

/// The settings `worker_command_for_settings` derives the worker command
/// from, normalized the same way. The API endpoint only reaches the
/// openai-compatible worker, so editing it for a local backend keeps the
/// worker and its loaded model.
fn worker_command_inputs(settings: &Settings) -> (&str, Option<&str>, Option<(&str, &str)>) {
    let model_id = settings
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let api_endpoint = (settings.asr_backend == "openai-compatible").then(|| {
        (
            settings.api_base_url.trim(),
            settings.api_key_env_var.trim(),
        )
    });
    (settings.asr_backend.as_str(), model_id, api_endpoint)
}

const MODEL_CHANGE_WHILE_BUSY: &str =
    "Finish the current recording or processing before changing the speech model.";
const MODEL_CHANGE_IN_PROGRESS: &str = "The speech model is being changed. Try again in a moment.";

/// Makes a speech-model change atomic with respect to pipeline starts.
///
/// `update_settings` checks that the pipeline is idle and marks a change in
/// progress in one step under this short-lived lock, then reconfigures the
/// transcriber without it. Recording start and Retry claim the lifecycle
/// under the same lock and fail fast while the mark is set. A start can
/// therefore neither slip between the check and the reconfiguration nor wait
/// behind a model load that holds the transcriber.
struct ModelChangeGate {
    changing: Mutex<bool>,
    preparation_cancel: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
}

pub(crate) fn begin_history_retry(
    services: &Services,
    mode: PipelineMode,
) -> Result<(u64, tokio::sync::watch::Receiver<bool>), String> {
    MODEL_CHANGE_GATE
        .begin_pipeline(|| services.lifecycle.begin_non_recording(mode))
        .map_err(str::to_string)
}

pub(crate) fn begin_setup_insertion(
    services: &Services,
) -> Result<(u64, tokio::sync::watch::Receiver<bool>), String> {
    MODEL_CHANGE_GATE
        .begin_pipeline(|| services.lifecycle.begin_insertion_test())
        .map_err(str::to_owned)
}

static MODEL_CHANGE_GATE: ModelChangeGate = ModelChangeGate::new();

impl ModelChangeGate {
    fn begin_preparation(
        &self,
        phase: impl FnOnce() -> PipelinePhase,
    ) -> Result<(ModelChangeGuard<'_>, tokio::sync::watch::Receiver<bool>), String> {
        let mut changing = self.changing();
        if *changing {
            return Err(MODEL_CHANGE_IN_PROGRESS.into());
        }
        if phase() != PipelinePhase::Idle {
            return Err(MODEL_CHANGE_WHILE_BUSY.into());
        }
        *changing = true;
        let (sender, cancel) = tokio::sync::watch::channel(false);
        *self
            .preparation_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(sender);
        Ok((ModelChangeGuard { gate: self }, cancel))
    }
    fn begin_secret_change(
        &self,
        phase: impl FnOnce() -> PipelinePhase,
    ) -> Result<ModelChangeGuard<'_>, String> {
        self.begin_exclusive(
            phase,
            "Finish the current voice operation before changing API keys.",
        )
    }

    /// Keeps pipeline starts and model changes out while a cached model file
    /// is removed, so no recording can begin loading the file being deleted.
    fn begin_model_cache_change(
        &self,
        phase: impl FnOnce() -> PipelinePhase,
    ) -> Result<ModelChangeGuard<'_>, String> {
        self.begin_exclusive(phase, MODEL_CHANGE_WHILE_BUSY)
    }

    fn begin_exclusive(
        &self,
        phase: impl FnOnce() -> PipelinePhase,
        busy: &str,
    ) -> Result<ModelChangeGuard<'_>, String> {
        let mut changing = self.changing();
        if *changing {
            return Err(MODEL_CHANGE_IN_PROGRESS.into());
        }
        if phase() != PipelinePhase::Idle {
            return Err(busy.into());
        }
        *changing = true;
        Ok(ModelChangeGuard { gate: self })
    }
    const fn new() -> Self {
        Self {
            changing: Mutex::new(false),
            preparation_cancel: Mutex::new(None),
        }
    }

    fn changing(&self) -> std::sync::MutexGuard<'_, bool> {
        self.changing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns a guard that keeps starts out until it drops, or `None` when
    /// `next` does not change the speech model.
    fn begin_change(
        &self,
        previous: &Settings,
        next: &Settings,
        phase: impl FnOnce() -> PipelinePhase,
    ) -> Result<Option<ModelChangeGuard<'_>>, String> {
        let mut changing = self.changing();
        if !speech_model_changed(previous, next) {
            return Ok(None);
        }
        // A second change while one is pending (for example a stale save
        // carrying the old model) would let the first guard clear the mark
        // while its own reconfiguration is still pending.
        if *changing {
            if let Some(cancel) = self
                .preparation_cancel
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
            {
                cancel.send_replace(true);
            }
            return Err(MODEL_CHANGE_IN_PROGRESS.into());
        }
        reject_model_change_while_busy(previous, next, phase())?;
        *changing = true;
        Ok(Some(ModelChangeGuard { gate: self }))
    }

    /// Claims the pipeline with `begin` unless a model change is in progress.
    fn begin_pipeline<T>(
        &self,
        begin: impl FnOnce() -> Result<T, &'static str>,
    ) -> Result<T, &'static str> {
        let changing = self.changing();
        if *changing {
            if let Some(cancel) = self
                .preparation_cancel
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .as_ref()
            {
                cancel.send_replace(true);
            }
            return Err(MODEL_CHANGE_IN_PROGRESS);
        }
        begin()
    }
}

/// Clears the model-change mark on every exit path of `update_settings`.
struct ModelChangeGuard<'a> {
    gate: &'a ModelChangeGate,
}

impl Drop for ModelChangeGuard<'_> {
    fn drop(&mut self) {
        let mut changing = self.gate.changing();
        self.gate
            .preparation_cancel
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        *changing = false;
    }
}

fn speech_model_changed(previous: &Settings, next: &Settings) -> bool {
    worker_configuration_changed(previous, next) || decision_configuration_changed(previous, next)
}

fn decision_configuration_changed(previous: &Settings, next: &Settings) -> bool {
    previous.automatic_voice_mode != next.automatic_voice_mode
        || previous.decision_model != next.decision_model
        || previous.decision_quantization != next.decision_quantization
}

/// A recording or its processing owns the loaded speech model until it
/// finishes. Reconfiguring or reloading it underneath would fail the final
/// transcription, so such changes wait until the pipeline is idle.
fn reject_model_change_while_busy(
    previous: &Settings,
    next: &Settings,
    phase: PipelinePhase,
) -> Result<(), String> {
    if speech_model_changed(previous, next) && phase != PipelinePhase::Idle {
        return Err(MODEL_CHANGE_WHILE_BUSY.into());
    }
    Ok(())
}

/// How long a History or dictionary-candidate read waits for what delivered
/// Dictate/Translate takes still save on the completion queue.
const PENDING_SAVE_WAIT: Duration = Duration::from_secs(2);

/// Runs `read` once every completion job reserved before it has finished, or
/// after `wait`, so a read right after a take completed includes its History
/// row and dictionary candidate. A read that times out returns what is
/// stored; the job's change event refreshes the page when the row lands.
pub(crate) fn after_pending_saves<T>(
    storage: &Storage,
    wait: Duration,
    read: impl FnOnce(&Storage) -> T,
) -> T {
    let _ = storage.drain_deferred_completions(wait);
    read(storage)
}

#[tauri::command]
pub(crate) async fn list_history(
    filter: Option<types::HistoryFilter>,
    limit: Option<u32>,
    before: Option<types::HistoryCursor>,
    query: Option<String>,
    known_ids: Option<Vec<i64>>,
    storage: State<'_, Storage>,
) -> Result<types::HistoryPage, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        after_pending_saves(&storage, PENDING_SAVE_WAIT, |storage| {
            storage.query_history_page(
                filter.unwrap_or(types::HistoryFilter::All),
                limit.unwrap_or(100),
                before.as_ref(),
                query.as_deref().unwrap_or(""),
                known_ids.as_deref().unwrap_or(&[]),
            )
        })
        .map_err(command_error)
    })
    .await
}

#[tauri::command]
pub(crate) async fn delete_history_item(
    id: i64,
    storage: State<'_, Storage>,
) -> Result<bool, String> {
    let storage = storage.inner().clone();
    storage_task(move || storage.delete_history(id).map_err(command_error)).await
}

#[tauri::command]
pub(crate) async fn delete_all_history(
    storage: State<'_, Storage>,
    services: State<'_, Services>,
) -> Result<u64, String> {
    delete_all_history_and_last_insertion(storage.inner().clone(), &services.last_insertion).await
}

/// With History off the History-off purge deleted everything, so Paste last
/// result must not keep the text either.
pub(crate) fn forget_last_insertion_if_history_off(
    settings: &Settings,
    last_insertion: &crate::state::LastInsertion,
) {
    if settings.history_retention == types::HistoryRetention::Never {
        last_insertion.clear();
    }
}

/// Paste last result must not bring back text the user deleted, so its
/// in-memory text goes with History.
pub(crate) async fn delete_all_history_and_last_insertion(
    storage: Storage,
    last_insertion: &crate::state::LastInsertion,
) -> Result<u64, String> {
    last_insertion.clear();
    storage_task(move || storage.delete_all_history().map_err(command_error)).await
}

/// Read-only count shown in the confirmation before a shorter retention is
/// saved; saving it purges through the same cutoff and row selection.
#[tauri::command]
pub(crate) async fn preview_history_retention_purge(
    retention: types::HistoryRetention,
    storage: State<'_, Storage>,
) -> Result<storage::HistoryPurgePreview, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        // Count the rows a pending take is about to save, as the save will.
        after_pending_saves(&storage, PENDING_SAVE_WAIT, |storage| {
            storage.history_purge_preview(retention)
        })
        .map_err(command_error)
    })
    .await
}

/// The recording's WAV bytes as a raw IPC body (an `ArrayBuffer` in the
/// webview), not a JSON number array; the frontend names the file from `id`.
#[tauri::command]
pub(crate) async fn get_history_audio(
    id: i64,
    storage: State<'_, Storage>,
) -> Result<tauri::ipc::Response, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        storage
            .history_audio(id)
            .map_err(command_error)?
            .map(tauri::ipc::Response::new)
            .ok_or_else(|| "history audio is unavailable".into())
    })
    .await
}

#[tauri::command]
pub(crate) async fn retry_history_item(
    id: i64,
    app: AppHandle,
    services: State<'_, Services>,
    state: State<'_, AppState>,
    storage: State<'_, Storage>,
) -> Result<RecordingResult, String> {
    crate::pipeline::retry::run(id, &app, &services, &state, &storage).await
}

/// The `voice-mode` event of a Retry: the mode of the History row it re-runs.
pub(crate) fn retry_voice_mode(mode: PipelineMode, source: &HistoryItem) -> serde_json::Value {
    serde_json::json!({
        "mode": voice_mode_event_name(mode),
        "targetLanguage": (mode == PipelineMode::Translate)
            .then_some(source.target_language.as_deref())
            .flatten(),
    })
}

pub(crate) fn history_pipeline_mode(mode: &str) -> Result<PipelineMode, String> {
    match mode {
        "translate" => Ok(PipelineMode::Translate),
        "edit" => Ok(PipelineMode::Edit),
        "ask" => Ok(PipelineMode::Ask),
        "faithful" | "ai_corrected" | "faithful_fallback" => Ok(PipelineMode::Dictate),
        _ => Err("history mode is not retryable".into()),
    }
}

pub(crate) fn retry_dictate_history_mode(
    llm_provider: Option<&str>,
    correction_failed: bool,
) -> &'static str {
    if llm_provider.is_some() {
        "ai_corrected"
    } else if correction_failed {
        "faithful_fallback"
    } else {
        "faithful"
    }
}

pub(crate) fn retry_app_context(item: &HistoryItem) -> Option<types::AppContext> {
    item.app_category.clone().map(|category| types::AppContext {
        app_key: None,
        category,
    })
}

pub(crate) fn stored_ask_action(item: &HistoryItem) -> Result<ask::AskAction, String> {
    Ok(match item.action_kind.as_deref() {
        Some("rewrite") => ask::AskAction::Rewrite,
        Some("shorten") => ask::AskAction::Shorten,
        Some("expand") => ask::AskAction::Expand,
        Some("change_tone") => ask::AskAction::ChangeTone,
        Some("summarize") => ask::AskAction::Summarize,
        Some("explain") => ask::AskAction::Explain,
        Some("answer") => ask::AskAction::Answer,
        Some("draft") => ask::AskAction::Draft,
        Some("translate") => ask::AskAction::Translate {
            target_language: item
                .target_language
                .clone()
                .ok_or("saved Ask translation target is unavailable")?,
        },
        _ => return Err("saved Ask action is unavailable".into()),
    })
}

pub(crate) fn stored_search_site(item: &HistoryItem) -> Result<ask::SearchSite, String> {
    match item.search_site.as_deref() {
        Some("google") => Ok(ask::SearchSite::Google),
        Some("youtube") => Ok(ask::SearchSite::YouTube),
        Some("amazon_japan") => Ok(ask::SearchSite::AmazonJapan),
        Some("github") => Ok(ask::SearchSite::GitHub),
        _ => Err("saved Ask search site is unavailable".into()),
    }
}

#[tauri::command]
pub(crate) async fn list_dictionary(
    query: Option<String>,
    source: Option<String>,
    storage: State<'_, Storage>,
) -> Result<Vec<DictionaryEntry>, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        storage
            .search_dictionary(query.as_deref(), source.as_deref())
            .map_err(command_error)
    })
    .await
}

#[tauri::command]
pub(crate) async fn update_dictionary_entry(
    id: i64,
    entry: DictionaryEntryInput,
    storage: State<'_, Storage>,
) -> Result<DictionaryEntry, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        personalization::validate_dictionary_scope(entry.app_scope.as_deref())
            .map_err(str::to_owned)?;
        if !storage
            .update_dictionary_entry_with_modes(
                id,
                &NewDictionaryEntry {
                    reading: &entry.reading,
                    surface: &entry.surface,
                    category: entry.category.as_deref(),
                    aliases: &entry.aliases,
                    priority: entry.priority,
                    app_scope: entry.app_scope.as_deref(),
                },
                &entry.modes,
            )
            .map_err(command_error)?
        {
            return Err("dictionary entry not found".into());
        }
        storage
            .list_dictionary()
            .map_err(command_error)?
            .into_iter()
            .find(|item| item.id == id)
            .ok_or_else(|| "dictionary entry not found".into())
    })
    .await
}

#[tauri::command]
pub(crate) async fn add_dictionary_entry(
    entry: DictionaryEntryInput,
    storage: State<'_, Storage>,
) -> Result<DictionaryEntry, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        personalization::validate_dictionary_scope(entry.app_scope.as_deref())
            .map_err(str::to_owned)?;
        let id = storage
            .add_dictionary_entry_with_modes(
                &NewDictionaryEntry {
                    reading: &entry.reading,
                    surface: &entry.surface,
                    category: entry.category.as_deref(),
                    aliases: &entry.aliases,
                    priority: entry.priority,
                    app_scope: entry.app_scope.as_deref(),
                },
                &entry.modes,
            )
            .map_err(command_error)?;
        storage
            .list_dictionary()
            .map_err(command_error)?
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or_else(|| "dictionary entry not found".to_string())
    })
    .await
}

#[tauri::command]
pub(crate) async fn delete_dictionary_entry(
    id: i64,
    storage: State<'_, Storage>,
) -> Result<(), String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        if storage.delete_dictionary_entry(id).map_err(command_error)? {
            Ok(())
        } else {
            Err("dictionary entry not found".into())
        }
    })
    .await
}

#[tauri::command]
pub(crate) async fn import_dictionary_csv(
    input: DictionaryImportInput,
    storage: State<'_, Storage>,
) -> Result<usize, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        storage
            .import_dictionary_csv(&input.csv)
            .map_err(command_error)
    })
    .await
}

#[tauri::command]
pub(crate) async fn list_dictionary_candidates(
    storage: State<'_, Storage>,
) -> Result<Vec<DictionaryCandidate>, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        after_pending_saves(
            &storage,
            PENDING_SAVE_WAIT,
            Storage::list_dictionary_candidates,
        )
        .map_err(command_error)
    })
    .await
}

#[tauri::command]
pub(crate) async fn confirm_dictionary_candidate(
    id: i64,
    scope: Option<types::CandidateScopeInput>,
    storage: State<'_, Storage>,
) -> Result<DictionaryEntry, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        storage
            .confirm_dictionary_candidate_in(id, &scope.unwrap_or_default())
            .map_err(command_error)?
            .ok_or_else(|| "dictionary candidate not found".into())
    })
    .await
}

#[tauri::command]
pub(crate) async fn get_local_server_status() -> Result<crate::local_llm::ServerStatus, String> {
    Ok(crate::local_llm::status().await)
}

#[tauri::command]
pub(crate) async fn probe_local_correction_endpoint(
    base_url: String,
) -> Result<crate::local_llm::LocalEndpointProbe, String> {
    Ok(crate::local_llm::probe_endpoint(&base_url).await)
}

#[tauri::command]
pub(crate) async fn start_local_server(
    services: State<'_, Services>,
    storage: State<'_, Storage>,
) -> Result<crate::local_llm::ServerStatus, String> {
    if services.lifecycle.phase() != PipelinePhase::Idle {
        return Err("Finish the current operation before managing the local server.".into());
    }
    let settings = storage.get_settings().map_err(command_error)?;
    let (_signal, cancel) = tokio::sync::watch::channel(false);
    let status = crate::local_llm::start(&settings, cancel).await?;
    crate::pipeline::warmup_local_prefix_state(&services, &settings);
    Ok(status)
}

#[tauri::command]
pub(crate) async fn stop_local_server(services: State<'_, Services>) -> Result<(), String> {
    if services.lifecycle.phase() != PipelinePhase::Idle {
        return Err("Finish the current operation before managing the local server.".into());
    }
    crate::pipeline::cancel_prefix_warmup(&services);
    crate::local_llm::stop().await;
    Ok(())
}

/// Proposes a preferred-spelling suggestion from the user's edit of a
/// History dictation (opt-in learning). Only the changed pair is stored.
#[tauri::command]
pub(crate) async fn propose_dictionary_candidate_from_edit(
    history_id: i64,
    edited_text: String,
    storage: State<'_, Storage>,
) -> Result<crate::storage::EditProposal, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        storage
            .propose_dictionary_candidate_from_edit(history_id, &edited_text)
            .map_err(command_error)
    })
    .await
}

#[tauri::command]
pub(crate) async fn propose_style_from_edit(
    history_id: i64,
    edited_text: String,
    storage: State<'_, Storage>,
) -> Result<Vec<String>, String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        storage
            .propose_style_from_edit(history_id, &edited_text)
            .map_err(command_error)
    })
    .await
}

#[tauri::command]
pub(crate) async fn set_learned_style_rule(
    app: AppHandle,
    services: State<'_, Services>,
    storage: State<'_, Storage>,
    rule: types::LearnedStyleRule,
    enabled: bool,
) -> Result<types::SettingsSnapshot, String> {
    let _update = services.settings_update.lock().await;
    let storage = storage.inner().clone();
    let snapshot = storage_task(move || {
        storage
            .set_learned_style_rule(&rule, enabled)
            .map_err(command_error)
    })
    .await?;
    let _ = app.emit("settings-changed", &snapshot);
    Ok(snapshot)
}

/// Deletes pending suggestions from edits, learned entries and their
/// decisions; manual and auto-added entries stay.
#[tauri::command]
pub(crate) async fn delete_learned_personalization(
    app: AppHandle,
    services: State<'_, Services>,
    storage: State<'_, Storage>,
) -> Result<usize, String> {
    let _update = services.settings_update.lock().await;
    let storage = storage.inner().clone();
    let result = storage_task(move || {
        let count = storage
            .delete_learned_personalization()
            .map_err(command_error)?;
        let snapshot = storage.get_settings_snapshot().map_err(command_error)?;
        Ok((count, snapshot))
    })
    .await?;
    let _ = app.emit("settings-changed", &result.1);
    Ok(result.0)
}

#[tauri::command]
pub(crate) async fn reject_dictionary_candidate(
    id: i64,
    storage: State<'_, Storage>,
) -> Result<(), String> {
    let storage = storage.inner().clone();
    storage_task(move || {
        if storage
            .reject_dictionary_candidate(id)
            .map_err(command_error)?
        {
            Ok(())
        } else {
            Err("dictionary candidate not found".into())
        }
    })
    .await
}

#[tauri::command]
pub(crate) fn copy_history_item(id: i64, storage: State<'_, Storage>) -> Result<(), String> {
    let text = storage
        .history_text(id)
        .map_err(command_error)?
        .ok_or_else(|| "history item not found".to_string())?;
    #[cfg(windows)]
    clipboard_win::set_clipboard_string(&text)
        .map_err(|_| "clipboard operation failed".to_string())?;
    #[cfg(not(windows))]
    {
        let _ = text;
        return Err("clipboard copy is available in the Windows build".into());
    }
    #[allow(unreachable_code)]
    Ok(())
}

#[tauri::command]
pub(crate) fn copy_to_clipboard(text: String) -> Result<(), String> {
    #[cfg(windows)]
    clipboard_win::set_clipboard_string(&text)
        .map_err(|_| "clipboard operation failed".to_string())?;
    #[cfg(not(windows))]
    {
        let _ = text;
        return Err("clipboard copy is available in the Windows build".into());
    }
    #[allow(unreachable_code)]
    Ok(())
}

#[tauri::command]
pub(crate) async fn copy_failed_insertion(
    operation_id: u64,
    state: State<'_, AppState>,
    services: State<'_, Services>,
) -> Result<(), String> {
    let unavailable = || "the failed insertion result is no longer available".to_owned();
    if !recording_overlay::offers_recovery(operation_id) {
        return Err(unavailable());
    }
    // A click can arrive as the failed take is releasing its lifecycle.
    // Wait briefly for that release, then recheck the replaced/expired notice.
    let mut phase = services.lifecycle.subscribe_phase();
    drop(
        tokio::time::timeout(
            Duration::from_secs(1),
            phase.wait_for(|phase| *phase == PipelinePhase::Idle),
        )
        .await
        .map_err(|_| unavailable())?
        .map_err(|_| unavailable())?,
    );
    services
        .lifecycle
        .while_idle(|| {
            if !recording_overlay::offers_recovery(operation_id) {
                return Err(unavailable());
            }
            copy_to_clipboard(state.failed_result(operation_id).ok_or_else(unavailable)?)
        })
        .ok_or_else(unavailable)?
}

#[tauri::command]
pub(crate) fn get_ask_answer(
    services: State<'_, Services>,
) -> Result<Option<answer_panel::AnswerPayload>, String> {
    Ok(services.answer_panel.current())
}

#[tauri::command]
pub(crate) fn dismiss_ask_answer(
    operation_id: u64,
    app: AppHandle,
    services: State<'_, Services>,
) -> Result<bool, String> {
    Ok(services.answer_panel.dismiss_with(operation_id, || {
        app.get_webview_window(answer_panel::WINDOW_LABEL)
            .is_some_and(|window| window.hide().is_ok())
    }))
}

#[tauri::command]
pub(crate) fn get_model_status(services: State<'_, Services>) -> Result<ModelStatus, String> {
    services.model.get()
}

#[tauri::command]
pub(crate) async fn load_model(
    app: AppHandle,
    request: Option<LoadModelRequest>,
    services: State<'_, Services>,
    storage: State<'_, Storage>,
) -> Result<ModelStatus, String> {
    let settings = storage.get_settings().map_err(command_error)?;
    if let Some(request) = request {
        let requested_model = request
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        let configured_model = settings
            .model_id
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty());
        if requested_model != configured_model
            || request
                .quantization
                .as_deref()
                .is_some_and(|value| value != settings.model_quantization)
        {
            return Err("model settings changed; save them before loading".into());
        }
    }
    let status = ensure_model_loaded(&app, &services, &settings).await?;
    if settings.automatic_voice_mode {
        // Only optional preparation holds this gate. A recording press signals
        // cancellation and returns immediately; the user can retry once speech
        // recovery finishes. Ordinary speech loading keeps its existing behavior.
        let (_preparation, cancel) =
            MODEL_CHANGE_GATE.begin_preparation(|| services.lifecycle.phase())?;
        if speech_model_changed(&settings, &storage.get_settings().map_err(command_error)?) {
            return Err("model settings changed; save them before loading".into());
        }
        emit_status(
            &app,
            "decision_model_loading",
            "Loading the local voice decision model.",
        );
        if services
            .transcriber
            .load_decision(
                &settings.decision_model,
                &settings.decision_quantization,
                Some(cancel),
            )
            .await
            .is_err()
        {
            emit_status(&app, "decision_model_unavailable", "The local voice decision model is unavailable. Automatic mode detection will be skipped.");
            if services
                .shutdown_started
                .load(std::sync::atomic::Ordering::Acquire)
            {
                return Err(MODEL_LOAD_CANCELLED.into());
            }
            // A timeout/crash may have restarted the shared worker. Restore
            // speech before releasing the gate, without retrying Clef.
            return ensure_model_loaded(&app, &services, &settings).await;
        }
    }
    Ok(status)
}

pub(crate) async fn ensure_model_loaded(
    app: &AppHandle,
    services: &Services,
    settings: &Settings,
) -> Result<ModelStatus, String> {
    ensure_model_loaded_cancellable(app, services, settings, None).await
}

pub(crate) const MODEL_LOAD_CANCELLED: &str = "Speech model loading was cancelled.";

/// Held shared for the whole of every speech-model load; cache removal takes
/// it exclusively without waiting, so it never deletes a file being loaded.
pub(crate) static MODEL_FILES: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

fn is_prepared_model(status: &ModelStatus, settings: &Settings) -> bool {
    status.installed
        && status.state == "ready"
        && status.model_id == model_identity(settings).0
        && status.quantization == settings.model_quantization
}

/// `ensure_model_loaded` for a pipeline operation: cancelling the operation
/// abandons a load (or first-use download) that nobody waits for any more.
pub(crate) async fn ensure_model_loaded_cancellable(
    app: &AppHandle,
    services: &Services,
    settings: &Settings,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
) -> Result<ModelStatus, String> {
    crate::privacy::check_asr(settings).map_err(str::to_owned)?;
    let (model_id, detail) = model_identity(settings);
    // A reset or restoring worker does not hold the model, whatever the
    // status says.
    let resident = services
        .transcriber
        .model_residency()
        .is_none_or(|residency| matches!(*residency.borrow(), asr::ModelResidency::Resident(_)));
    if let Ok(status) = services.model.get() {
        if resident && is_prepared_model(&status, settings) {
            return Ok(status);
        }
    }
    let _model_files = MODEL_FILES.read().await;
    emit_status(app, "model_loading", "Loading the speech model.");
    let loading = ModelStatus {
        model_id: model_id.clone(),
        quantization: settings.model_quantization.clone(),
        installed: false,
        state: "loading".into(),
        detail: detail.clone(),
    };
    let ready = ModelStatus {
        model_id,
        quantization: settings.model_quantization.clone(),
        installed: true,
        state: "ready".into(),
        detail: format!(
            "{detail} Loaded with {} quantization.",
            settings.model_quantization
        ),
    };

    // Only the worker knows whether the model files are already cached, so the
    // download message and progress bar are driven by what it reports.
    let progress_forwarder = spawn_load_progress_forwarder(app, services);
    let publish = |status: ModelStatus| {
        let _ = app.emit("model-status", status);
    };
    let (result, shown_by) = load_and_publish_status(
        &services.model,
        services.transcriber.as_ref(),
        &settings.model_quantization,
        cancel,
        ModelLoadStatuses {
            loading: &loading,
            ready: &ready,
            detail: &detail,
        },
        &publish,
    )
    .await;
    if let Some(forwarder) = progress_forwarder {
        forwarder.abort();
    }
    if let Some(load) = shown_by {
        follow_model_residency(app, services, load, &ready, detail);
    }
    result.map(|()| ready)
}

/// The statuses one load may publish.
struct ModelLoadStatuses<'a> {
    loading: &'a ModelStatus,
    ready: &'a ModelStatus,
    /// Detail of the model without the "Loaded with" suffix.
    detail: &'a str,
}

/// Load the model and publish its status, returning the load's ownership
/// id when its `ready` status is shown.
///
/// A load takes over the status only once the transcriber starts it (has
/// its worker lock). A load that waits behind another one, for example a
/// recording start during the startup download, and is cancelled meanwhile
/// therefore never touches the status, and the running load still shows its
/// own outcome.
async fn load_and_publish_status(
    slot: &ModelStatusSlot,
    transcriber: &dyn Transcriber,
    quantization: &str,
    cancel: Option<tokio::sync::watch::Receiver<bool>>,
    statuses: ModelLoadStatuses<'_>,
    publish: &(dyn Fn(ModelStatus) + Send + Sync),
) -> (Result<(), String>, Option<u64>) {
    let owner = Mutex::new(None);
    let started = || {
        if let Ok(load) = slot.begin_load(statuses.loading.clone()) {
            *owner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(load);
            publish(statuses.loading.clone());
        }
    };
    let result = transcriber
        .load_when_started(quantization, cancel, &started)
        .await;
    let owner = owner
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Every outcome is shown only while this load still owns the status: a
    // newer load or a settings save may already show its own.
    let show = |status: ModelStatus| {
        let shown = owner.and_then(|load| slot.update(load, status));
        if let Some(status) = shown.clone() {
            publish(status);
        }
        shown.is_some()
    };
    match result {
        Ok(()) => {
            let shown = show(statuses.ready.clone());
            (Ok(()), owner.filter(|_| shown))
        }
        Err(asr::AsrError::Cancelled) => {
            // Abandoned for a cancelled recording, a model change or quit.
            show(residency_status(
                asr::ModelResidency::Absent,
                statuses.loading,
                statuses.detail,
            ));
            (Err(MODEL_LOAD_CANCELLED.into()), None)
        }
        Err(error) => {
            let message =
                crate::pipeline::model_load::model_load_failure_message(&error).to_owned();
            show(ModelStatus {
                model_id: statuses.loading.model_id.clone(),
                quantization: statuses.loading.quantization.clone(),
                installed: false,
                state: "error".into(),
                detail: message.clone(),
            });
            (Err(message), None)
        }
    }
}

/// The model status and the load that may change it, under one lock.
///
/// A load takes ownership when it starts and may write only while it still
/// owns the status, so a slow load never overwrites a newer load's status.
/// Statuses of two loads can be identical, so ownership is an id, not a
/// value. A settings save takes ownership away from every load.
pub(crate) struct ModelStatusSlot {
    inner: Mutex<OwnedModelStatus>,
}

struct OwnedModelStatus {
    status: ModelStatus,
    /// Id of the load that owns `status`; ids of settings saves own none.
    owner: u64,
    next_owner: u64,
}

impl ModelStatusSlot {
    pub(crate) fn new(status: ModelStatus) -> Self {
        Self {
            inner: Mutex::new(OwnedModelStatus {
                status,
                owner: 0,
                next_owner: 1,
            }),
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, OwnedModelStatus>, String> {
        self.inner
            .lock()
            .map_err(|_| "model service is unavailable".to_string())
    }

    pub(crate) fn get(&self) -> Result<ModelStatus, String> {
        self.lock().map(|inner| inner.status.clone())
    }

    fn take_ownership(inner: &mut OwnedModelStatus, status: ModelStatus) -> u64 {
        let owner = inner.next_owner;
        inner.next_owner += 1;
        inner.owner = owner;
        inner.status = status;
        owner
    }

    /// Show `status` for a load that starts now; it owns the status from here.
    pub(crate) fn begin_load(&self, status: ModelStatus) -> Result<u64, String> {
        let mut inner = self.lock()?;
        Ok(Self::take_ownership(&mut inner, status))
    }

    /// Show `status` for a user action (a settings save); no load owns it.
    pub(crate) fn replace(&self, status: ModelStatus) -> Result<(), String> {
        let mut inner = self.lock()?;
        Self::take_ownership(&mut inner, status);
        Ok(())
    }

    /// Show `status` for `load`, only while it still owns the status.
    pub(crate) fn update(&self, load: u64, status: ModelStatus) -> Option<ModelStatus> {
        let mut inner = self.inner.lock().ok()?;
        (inner.owner == load).then(|| {
            inner.status = status.clone();
            status
        })
    }
}

fn same_model_status(left: &ModelStatus, right: &ModelStatus) -> bool {
    left.state == right.state
        && left.model_id == right.model_id
        && left.quantization == right.quantization
        && left.installed == right.installed
        && left.detail == right.detail
}

/// The status a loaded model has while the transcriber reports `residency`.
fn residency_status(
    residency: asr::ModelResidency,
    ready: &ModelStatus,
    detail: &str,
) -> ModelStatus {
    let (installed, state) = match residency {
        asr::ModelResidency::Resident(_) => return ready.clone(),
        asr::ModelResidency::Restoring => (false, "loading"),
        asr::ModelResidency::Absent => (false, "not_loaded"),
    };
    ModelStatus {
        model_id: ready.model_id.clone(),
        quantization: ready.quantization.clone(),
        installed,
        state: state.into(),
        detail: detail.to_owned(),
    }
}

/// Keep a loaded model's status true to the worker: not loaded once a reset
/// loses it (a crash, a timeout, a cancel the worker did not confirm), loading
/// with progress while a respawned worker restores it, and ready again after.
/// Stops once another load or a settings change takes over the status.
fn follow_model_residency(
    app: &AppHandle,
    services: &Services,
    load: u64,
    ready: &ModelStatus,
    detail: String,
) {
    let Some(mut residency) = services.transcriber.model_residency() else {
        return;
    };
    let app = app.clone();
    let ready = ready.clone();
    tauri::async_runtime::spawn(async move {
        let services = app.state::<Services>();
        let mut shown = ready.clone();
        let mut forwarder: Option<tauri::async_runtime::JoinHandle<()>> = None;
        // Checked at once: the model may already be gone.
        let mut current = *residency.borrow_and_update();
        loop {
            let next = residency_status(current, &ready, &detail);
            if !same_model_status(&next, &shown) {
                let Some(status) = services.model.update(load, next) else {
                    break;
                };
                if let Some(forwarder) = forwarder.take() {
                    forwarder.abort();
                }
                if current == asr::ModelResidency::Restoring {
                    emit_status(&app, "model_loading", "Loading the speech model.");
                    forwarder = spawn_load_progress_forwarder(&app, &services);
                }
                let _ = app.emit("model-status", status.clone());
                shown = status;
            }
            if residency.changed().await.is_err() {
                break;
            }
            current = *residency.borrow_and_update();
        }
        if let Some(forwarder) = forwarder {
            forwarder.abort();
        }
    });
}

/// Relay worker load progress to the window until the load finishes.
///
/// The first download report also replaces the loading message, so a model that
/// is already cached never claims that files are being downloaded.
fn spawn_load_progress_forwarder(
    app: &AppHandle,
    services: &Services,
) -> Option<tauri::async_runtime::JoinHandle<()>> {
    let mut receiver = services.transcriber.load_progress()?;
    let app = app.clone();
    Some(tauri::async_runtime::spawn(async move {
        let mut download_announced = false;
        loop {
            match receiver.recv().await {
                Ok(progress) => {
                    if progress.stage == "setup" {
                        emit_status(&app, "worker_setup", "Preparing the speech worker environment. Dependencies are downloaded on first setup.");
                    }
                    if progress.stage == "download" && !download_announced {
                        download_announced = true;
                        emit_status(
                            &app,
                            "model_downloading",
                            "Downloading the speech model files. This runs once; later starts use the local cache.",
                        );
                    }
                    let _ = app.emit("model-progress", progress);
                }
                // Progress is advisory: a dropped batch must not end reporting.
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    }))
}

/// Upper bound on one `nvidia-smi` query. A hung driver query then reports
/// diagnostics as unavailable instead of keeping them pending indefinitely.
pub(crate) const GPU_DIAGNOSTICS_TIMEOUT: Duration = Duration::from_secs(10);

/// The output of `child` once it exits within `limit`; otherwise the child is
/// killed and `None` returned. Its stdout must be small enough for the pipe,
/// which holds for the single CSV line `nvidia-smi` prints per adapter.
fn output_within(mut child: std::process::Child, limit: Duration) -> Option<std::process::Output> {
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

pub(crate) fn probe_gpu_diagnostics() -> GpuDiagnostics {
    let mut command = crate::environment::helper_command("nvidia-smi");
    command
        .args([
            "--query-gpu=name,driver_version,memory.total",
            "--format=csv,noheader,nounits",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    // The release app has no console for this console tool to share, so it
    // would otherwise open a window of its own.
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    let output = command
        .spawn()
        .ok()
        .and_then(|child| output_within(child, GPU_DIAGNOSTICS_TIMEOUT));
    if let Some(output) = output {
        if output.status.success() {
            let line = String::from_utf8_lossy(&output.stdout);
            let values: Vec<&str> = line
                .lines()
                .next()
                .unwrap_or_default()
                .split(',')
                .map(str::trim)
                .collect();
            if values.len() == 3 {
                let memory = values[2].parse::<u64>().ok();
                return GpuDiagnostics {
                    speech_cpp_supported: crate::types::SPEECH_CPP_SUPPORTED,
                    status: "available".into(),
                    adapter_name: Some(values[0].into()),
                    driver_version: Some(values[1].into()),
                    memory_total_mb: memory,
                    recommendation: if memory.unwrap_or_default() >= 12_000 {
                        "A CUDA GPU with 12 GB or more is suitable for VibeVoice; faster-whisper also runs without a GPU."
                    } else {
                        "VibeVoice may exceed available VRAM; a CUDA GPU with 12 GB or more is recommended only for VibeVoice. faster-whisper runs without a GPU."
                    }
                    .into(),
                };
            }
        }
    }
    GpuDiagnostics {
        speech_cpp_supported: crate::types::SPEECH_CPP_SUPPORTED,
        status: "unavailable".into(),
        adapter_name: None,
        driver_version: None,
        memory_total_mb: None,
        recommendation: "NVIDIA diagnostics unavailable. A CUDA GPU with 12 GB or more is recommended only for VibeVoice; faster-whisper runs without a GPU.".into(),
    }
}

#[tauri::command]
pub(crate) async fn get_gpu_diagnostics(
    services: State<'_, Services>,
) -> Result<GpuDiagnostics, String> {
    if let Some(diagnostics) = services
        .gpu_diagnostics
        .lock()
        .map_err(|_| "GPU diagnostics are unavailable".to_string())?
        .clone()
    {
        return Ok(diagnostics);
    }

    let diagnostics = tauri::async_runtime::spawn_blocking(probe_gpu_diagnostics)
        .await
        .map_err(|_| "GPU diagnostics could not be completed".to_string())?;
    *services
        .gpu_diagnostics
        .lock()
        .map_err(|_| "GPU diagnostics are unavailable".to_string())? = Some(diagnostics.clone());
    Ok(diagnostics)
}

#[tauri::command]
pub(crate) async fn run_gpu_diagnostics(
    app: AppHandle,
    services: State<'_, Services>,
) -> Result<GpuDiagnostics, String> {
    let diagnostics = tauri::async_runtime::spawn_blocking(probe_gpu_diagnostics)
        .await
        .map_err(|_| "GPU diagnostics could not be completed".to_string())?;
    *services
        .gpu_diagnostics
        .lock()
        .map_err(|_| "GPU diagnostics are unavailable".to_string())? = Some(diagnostics.clone());
    let _ = app.emit("gpu-diagnostics", diagnostics.clone());
    Ok(diagnostics)
}

const VOICE_ENROLL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_VOICE_ENROLL_WAVS: usize = 16;

fn absolutize_enroll_path(path: &std::path::Path) -> Result<std::path::PathBuf, String> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .map_err(|_| "Unable to resolve current working directory.".to_string())
    }
}

fn validate_voice_enroll_inputs(
    reference_wavs: &[String],
    output_gguf: &str,
) -> Result<(Vec<std::path::PathBuf>, std::path::PathBuf), String> {
    if reference_wavs.is_empty() {
        return Err("At least one reference .wav file is required.".into());
    }
    if reference_wavs.len() > MAX_VOICE_ENROLL_WAVS {
        return Err(format!(
            "At most {MAX_VOICE_ENROLL_WAVS} reference .wav files are supported."
        ));
    }
    let mut validated_wavs = Vec::with_capacity(reference_wavs.len());
    for raw in reference_wavs {
        if raw.chars().any(char::is_control) {
            return Err(
                "Reference audio path must be a non-empty .wav file path of at most 1024 characters without control characters."
                    .into(),
            );
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.len() > 1024 {
            return Err(
                "Reference audio path must be a non-empty .wav file path of at most 1024 characters without control characters."
                    .into(),
            );
        }
        let path = std::path::Path::new(trimmed);
        let is_wav = path
            .extension()
            .and_then(std::ffi::OsStr::to_str)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"));
        if !is_wav {
            return Err("Reference audio files must have a .wav extension.".into());
        }
        let resolved = absolutize_enroll_path(path)?;
        if !std::fs::metadata(&resolved)
            .ok()
            .is_some_and(|meta| meta.is_file())
        {
            return Err(format!("Reference .wav file not found: {trimmed}"));
        }
        if resolved.to_str().is_none() {
            return Err("Reference audio path must be valid UTF-8.".into());
        }
        validated_wavs.push(resolved);
    }

    if output_gguf.chars().any(char::is_control) {
        return Err(
            "Output voiceprint path must be a non-empty .gguf file path of at most 1024 characters without control characters."
                .into(),
        );
    }
    let trimmed_out = output_gguf.trim();
    if trimmed_out.is_empty() || trimmed_out.len() > 1024 {
        return Err(
            "Output voiceprint path must be a non-empty .gguf file path of at most 1024 characters without control characters."
                .into(),
        );
    }
    let out_path = std::path::Path::new(trimmed_out);
    let is_gguf = out_path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("gguf"));
    if !is_gguf {
        return Err("Output voiceprint path must end with .gguf.".into());
    }
    let resolved_out = absolutize_enroll_path(out_path)?;
    if resolved_out.is_dir() {
        return Err("Output voiceprint path cannot be an existing directory.".into());
    }
    if let Some(parent) = resolved_out.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err("Output directory for the voiceprint file does not exist.".into());
        }
    }
    let Some(resolved_out_str) = resolved_out.to_str() else {
        return Err("Output voiceprint path must be valid UTF-8.".into());
    };
    if resolved_out_str.len() > 1024 {
        return Err(
            "Output voiceprint path must be a non-empty .gguf file path of at most 1024 characters without control characters."
                .into(),
        );
    }
    Ok((validated_wavs, resolved_out))
}

async fn run_voice_enroll_command(
    worker_cmd: &asr::WorkerCommand,
    output_gguf: &std::path::Path,
    timeout: Duration,
) -> Result<String, String> {
    let mut command = tokio::process::Command::new(&worker_cmd.program);
    command
        .args(&worker_cmd.args)
        .env("SPEECH_NO_UPDATE_CHECK", "1")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    for (key, value) in &worker_cmd.env {
        command.env(key, value);
    }
    if let Some(dir) = &worker_cmd.current_dir {
        command.current_dir(dir);
    }
    #[cfg(windows)]
    {
        use windows::Win32::System::Threading::CREATE_NO_WINDOW;
        command.creation_flags(CREATE_NO_WINDOW.0);
    }

    let child = command
        .spawn()
        .map_err(|error| format!("Failed to start speech.cpp voice enrollment: {error}"))?;
    let output = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| "Voice enrollment timed out.".to_string())?
        .map_err(|error| format!("Voice enrollment process failed: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let raw_detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        let sanitized: String = raw_detail
            .chars()
            .filter(|ch| !ch.is_control() || *ch == ' ')
            .take(300)
            .collect();
        return if sanitized.is_empty() {
            Err("Voice enrollment failed.".into())
        } else {
            Err(format!("Voice enrollment failed: {sanitized}"))
        };
    }

    if !std::fs::metadata(output_gguf)
        .ok()
        .is_some_and(|meta| meta.is_file())
    {
        return Err("Voice enrollment completed without creating the output .gguf file.".into());
    }

    output_gguf
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| "Output voiceprint path must be valid UTF-8.".to_string())
}

#[tauri::command]
pub(crate) async fn enroll_speech_cpp_voice(
    reference_wavs: Vec<String>,
    output_gguf: String,
    storage: State<'_, Storage>,
) -> Result<String, String> {
    if !types::SPEECH_CPP_SUPPORTED {
        return Err("Speaker enrollment is only supported on Windows x64.".into());
    }
    let (wavs, out_path) = validate_voice_enroll_inputs(&reference_wavs, &output_gguf)?;
    let settings = storage.get_settings().map_err(command_error)?;
    let worker_cmd = asr::native::voice_enroll_command(&settings, &wavs, &out_path)
        .ok_or_else(|| "Unable to build speech.cpp voice enrollment command.".to_string())?;
    if !worker_cmd.program.is_file() {
        return Err(
            "speech.cpp runtime is not installed. Load Haas-ja-v1.5 before enrolling a voiceprint."
                .into(),
        );
    }
    let model_weights = worker_cmd
        .args
        .get(1)
        .map(std::path::Path::new)
        .filter(|path| path.is_file());
    if model_weights.is_none() {
        return Err(
            "Haas-ja-v1.5 model is not downloaded. Load Haas-ja-v1.5 before enrolling a voiceprint."
                .into(),
        );
    }
    run_voice_enroll_command(&worker_cmd, &out_path, VOICE_ENROLL_TIMEOUT).await
}

#[cfg(test)]
mod voice_enroll_tests {
    use super::*;

    #[test]
    fn rejects_empty_or_too_many_reference_wavs() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("voice.gguf");
        let out_str = out.to_string_lossy().into_owned();
        assert!(validate_voice_enroll_inputs(&[], &out_str).is_err());

        let wav = dir.path().join("ref.wav");
        std::fs::write(&wav, b"RIFF").unwrap();
        let wav_str = wav.to_string_lossy().into_owned();
        let too_many = vec![wav_str; MAX_VOICE_ENROLL_WAVS + 1];
        assert!(validate_voice_enroll_inputs(&too_many, &out_str).is_err());
    }

    #[test]
    fn rejects_invalid_extensions_control_chars_and_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("ref.wav");
        let txt = dir.path().join("ref.txt");
        std::fs::write(&wav, b"RIFF").unwrap();
        std::fs::write(&txt, b"text").unwrap();
        let out = dir.path().join("voice.gguf");
        let wav_str = wav.to_string_lossy().into_owned();
        let out_str = out.to_string_lossy().into_owned();

        // Non-existent .wav
        let missing = dir.path().join("missing.wav").to_string_lossy().into_owned();
        assert!(validate_voice_enroll_inputs(&[missing], &out_str).is_err());

        // Non-.wav extension
        assert!(validate_voice_enroll_inputs(
            &[txt.to_string_lossy().into_owned()],
            &out_str
        )
        .is_err());

        // Control chars in input or output
        assert!(
            validate_voice_enroll_inputs(&[format!("{wav_str}\n")], &out_str).is_err()
        );
        assert!(
            validate_voice_enroll_inputs(std::slice::from_ref(&wav_str), &format!("{out_str}\0"))
                .is_err()
        );

        // Non-.gguf output extension
        let bad_out = dir.path().join("voice.wav").to_string_lossy().into_owned();
        assert!(validate_voice_enroll_inputs(std::slice::from_ref(&wav_str), &bad_out).is_err());

        // Missing output parent directory
        let missing_parent = dir
            .path()
            .join("no-such-dir")
            .join("voice.gguf")
            .to_string_lossy()
            .into_owned();
        assert!(
            validate_voice_enroll_inputs(std::slice::from_ref(&wav_str), &missing_parent).is_err()
        );

        // Directory as output path
        let dir_as_out = dir.path().join("folder.gguf");
        std::fs::create_dir(&dir_as_out).unwrap();
        assert!(validate_voice_enroll_inputs(
            std::slice::from_ref(&wav_str),
            &dir_as_out.to_string_lossy()
        )
        .is_err());
    }

    #[test]
    fn accepts_valid_wav_inputs_and_gguf_output() {
        let dir = tempfile::tempdir().unwrap();
        let wav1 = dir.path().join("ref1.WAV");
        let wav2 = dir.path().join("ref2.wav");
        std::fs::write(&wav1, b"RIFF").unwrap();
        std::fs::write(&wav2, b"RIFF").unwrap();
        let out = dir.path().join("focus.gguf");

        let (wavs, out_path) = validate_voice_enroll_inputs(
            &[
                format!(" {} ", wav1.to_string_lossy()),
                wav2.to_string_lossy().into_owned(),
            ],
            &format!(" {} ", out.to_string_lossy()),
        )
        .expect("valid paths should pass");
        assert_eq!(wavs, vec![wav1, wav2]);
        assert_eq!(out_path, out);
    }

    #[tokio::test]
    async fn run_voice_enroll_reports_spawn_failure_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("voice.gguf");
        let cmd = asr::WorkerCommand {
            program: dir.path().join("nonexistent-speech.exe"),
            args: vec!["voice".into()],
            env: vec![("SPEECH_NO_UPDATE_CHECK".into(), "1".into())],
            current_dir: Some(dir.path().to_path_buf()),
            quantization: None,
            provision: None,
            source_required: false,
            native: None,
        };
        let err = run_voice_enroll_command(&cmd, &out, Duration::from_secs(5))
            .await
            .unwrap_err();
        assert!(err.starts_with("Failed to start speech.cpp voice enrollment:"));
    }
}

#[cfg(test)]
mod ask_outcome_tests;
#[cfg(test)]
mod model_status_tests;
#[cfg(test)]
mod smart_start_tests;
#[cfg(test)]
mod tests;
