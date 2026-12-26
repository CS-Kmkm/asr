//! Spoken Edit processing after recognition.
use super::{PipelineContext, RecordedTake};
use crate::commands::{
    ai_command_error, commit_edit_replacement, completion_persistence_warning,
    correction_failure_metric_code, edit_failure_message, edit_persistence_warning,
    emit_correction_preview, persist_edit_completion, report_temp_cleanup, CommittedOutput,
    HistorySaveStatus, EDIT_CLIPBOARD_UNAVAILABLE,
};
use crate::{
    correction,
    correction::FailureOutcome,
    emit_stage, emit_state, emit_status, injection,
    injection::{InsertResult, InsertionDetail},
    recording_overlay,
    storage::{TakeOutcome, TakeSpan, TakeStage},
    types::{self, AppPhase, NewHistoryItem, RecordingResult},
};
use std::time::Instant;
use tauri::{Emitter, Manager};

/// Overlay outcome code of a confirmed Smart Dictate/Edit replacement.
const SMART_EDIT_REPLACED: &str = "smart_edit_replaced";

pub(crate) async fn finish(
    context: PipelineContext<'_>,
    take: RecordedTake,
    mut edit_session: Option<crate::EditSession>,
) -> Result<RecordingResult, String> {
    let PipelineContext {
        app,
        services,
        state,
        storage,
        operation_id,
    } = context;
    let RecordedTake {
        settings,
        transcript,
        artifact,
        mut artifact_cleanup,
        started,
        correction_cancel,
        app_context,
        trace,
        smart_route,
        mut prefix_state,
        prefix_prefill_diag,
        ..
    } = take;
    // The lease lives until this function returns, past the edit request,
    // and is released then unless the request used it.
    let prefix_state_id = prefix_state.as_ref().map(super::PrefixStateLease::id);
    let metrics = storage.metrics_for(
        crate::state::PipelineMode::Edit,
        crate::app_context::history_category(app_context.as_ref()),
    );
    super::record_prefix_prefill(
        metrics,
        settings.correction_provider.as_str(),
        prefix_prefill_diag,
    );
    let duration_ms = artifact.duration.as_millis() as u64;
    let session = edit_session.take().ok_or("edit session is unavailable")?;
    let instruction_text = transcript.text.clone();
    let source_text = session.selection.text().to_owned();
    if instruction_text.trim().is_empty() {
        emit_state(
            app,
            state,
            AppPhase::Error,
            "No edit instruction was captured; the original selection was not changed.",
        );
        return Err("no edit instruction was captured".into());
    }
    emit_correction_preview(app, &instruction_text, "draft");
    emit_stage(
        app,
        state,
        types::AppStage::Correcting,
        "Applying the spoken edit instruction.",
    );
    let personalization = super::personalization::resolve(
        storage,
        &settings,
        app_context.as_ref(),
        crate::types::DictionaryMode::Edit,
        &instruction_text,
        Some(&source_text),
        correction_cancel.clone(),
    )
    .await
    .ok_or("editing was cancelled")?;
    let edit_started = Instant::now();
    let mut prefix_usage = None;
    let edit_result = correction::edit_selected_text_with_prefix_state(
        &settings,
        &source_text,
        &instruction_text,
        personalization.prompt(),
        prefix_state_id,
        &mut prefix_usage,
        correction_cancel,
        |delta| emit_correction_preview(app, delta, "streaming"),
    )
    .await;
    super::keep_used_prefix_state(&mut prefix_state, &edit_result);
    super::record_prefix_usage(
        metrics,
        settings.correction_provider.as_str(),
        prefix_usage.as_ref(),
    );
    trace.span_since(TakeSpan::Ai, edit_started);
    let edited = match edit_result {
        Ok(edited) => edited,
        Err(correction::CorrectionError::Cancelled) => {
            emit_state(app, state, AppPhase::Idle, "Editing cancelled.");
            return Err("editing was cancelled".into());
        }
        Err(error) => {
            let _ = metrics.add_metric(
                "edit_generation",
                Some(settings.correction_provider.as_str()),
                Some(edit_started.elapsed().as_millis() as i64),
                false,
                Some(correction_failure_metric_code(&error)),
            );
            emit_state(app, state, AppPhase::Error, &edit_failure_message(&error));
            return Err(ai_command_error(
                app,
                &error,
                FailureOutcome::UnchangedSelection,
            ));
        }
    };
    let _ = metrics.add_metric(
        "edit_generation",
        Some(&settings.correction_provider),
        Some(edit_started.elapsed().as_millis() as i64),
        true,
        None,
    );
    emit_correction_preview(app, &edited, "final");
    if services.lifecycle.is_cancelled(operation_id) {
        emit_state(app, state, AppPhase::Idle, "Editing cancelled.");
        return Err("editing was cancelled".into());
    }
    let release_started = Instant::now();
    session.monitor.wait_for_shortcut_release().await;
    trace.span_since(TakeSpan::ShortcutRelease, release_started);
    if services.lifecycle.is_cancelled(operation_id) {
        emit_state(app, state, AppPhase::Idle, "Editing cancelled.");
        return Err("editing was cancelled".into());
    }
    trace.stage(TakeStage::Delivery);
    emit_state(
        app,
        state,
        AppPhase::Injecting,
        "Replacing the original selection.",
    );
    let app_for_insertion = app.clone();
    let edited_for_insertion = edited.clone();
    let trace_for_insertion = trace.clone();
    let (session, committed) = tokio::task::spawn_blocking(move || {
        let services = app_for_insertion.state::<crate::Services>();
        let paste_started = Instant::now();
        let committed = commit_edit_replacement(
            &services.lifecycle,
            operation_id,
            || session.replace(&edited_for_insertion),
            || session.injector.copy_to_clipboard(&edited_for_insertion),
        );
        if let CommittedOutput::Ran((insertion, _)) = &committed {
            trace_for_insertion.span_since(TakeSpan::Paste, paste_started);
            if insertion.is_some() {
                trace_for_insertion.delivered();
            }
        }
        (session, committed)
    })
    .await
    .map_err(|_| "edit insertion task failed".to_owned())?;
    if matches!(committed, CommittedOutput::Ran(_)) {
        // What Paste last result re-inserts: delivered, or tried to be.
        services.last_insertion.record_delivery(
            &services.lifecycle,
            operation_id,
            crate::state::PipelineMode::Edit,
            &edited,
        );
    }
    let (insertion, failure_detail) = match committed {
        CommittedOutput::Ran(outcome) => outcome,
        // Nothing was pasted or copied.
        CommittedOutput::Cancelled => {
            emit_state(app, state, AppPhase::Idle, "Editing cancelled.");
            return Err("editing was cancelled".into());
        }
        // Nothing was pasted or copied; the phase guard reports the
        // incomplete edit.
        CommittedOutput::Refused(error) => return Err(error.into()),
    };
    let clipboard_lost = session.injector.take_clipboard_not_restored();
    let restore_detail =
        insertion.and_then(|result| InsertionDetail::for_confirmed_paste(result, clipboard_lost));
    recording_overlay::set_phase(app, &AppPhase::Completed);
    let (insertion_label, completion) = match insertion {
        Some(InsertResult::ClipboardPaste) => ("clipboard_paste", "Selected text updated."),
        Some(InsertResult::DirectInsert) => ("caret", "Selected text updated."),
        Some(InsertResult::ClipboardOnly) => (
            "clipboard_only",
            "Automatic replacement was skipped; the edit remains on the clipboard.",
        ),
        Some(InsertResult::PasteUnverified) => (
            "paste_unverified",
            "Edit insertion could not be confirmed. Check the target field.",
        ),
        None => ("insertion_failed", EDIT_CLIPBOARD_UNAVAILABLE),
    };
    let latency_ms = started.elapsed().as_millis() as u64;
    let history_save_started = Instant::now();
    let (history_save_status, metric_failed) = persist_edit_completion(
        storage,
        &NewHistoryItem {
            transcript_text: &instruction_text,
            processed_text: Some(&edited),
            source_text: Some(&source_text),
            instruction_text: Some(&instruction_text),
            action_kind: None,
            search_site: None,
            mode: "edit",
            asr_provider: &transcript.model,
            llm_provider: Some(settings.correction_provider.as_str()),
            target_language: None,
            app_category: crate::app_context::history_category(app_context.as_ref()),
            duration_ms: Some(duration_ms as i64),
            latency_ms: Some(latency_ms as i64),
            retry_of_id: None,
            insertion_result: Some(insertion_label),
            insertion_detail: insertion
                .is_none()
                .then_some(failure_detail)
                .or(restore_detail)
                .map(InsertionDetail::code),
        },
        Some(&artifact.path),
        settings.correction_provider.as_str(),
        edit_started.elapsed().as_millis() as i64,
    );
    // Includes the `edit_generation` metric written with the History item.
    trace.span_since(TakeSpan::HistorySave, history_save_started);
    let Some(insertion) = insertion else {
        trace.outcome(TakeOutcome::InsertionFailed);
        // Persist before returning: neither the target nor the clipboard
        // received the edit, and closing the app must not lose the result.
        state.publish_result(edited.clone());
        emit_state(app, state, AppPhase::Error, EDIT_CLIPBOARD_UNAVAILABLE);
        if let Some((kind, message)) =
            completion_persistence_warning(history_save_status, metric_failed)
        {
            emit_status(app, kind, message);
        }
        recording_overlay::show_failed_insertion(
            app,
            Some(failure_detail.code()),
            clipboard_lost,
            operation_id,
        );
        report_temp_cleanup(app, &mut artifact_cleanup);
        return Err(EDIT_CLIPBOARD_UNAVAILABLE.into());
    };
    let snapshot = state.complete(edited.clone(), completion.into());
    let _ = app.emit("app-state", snapshot);
    emit_status(app, insertion_label, completion);
    if !insertion.confirmed() || clipboard_lost {
        recording_overlay::show_insertion_notice(
            app,
            injection::notice_outcome(insertion_label, clipboard_lost),
            None,
        );
    } else if smart_route.is_some() {
        // The same key either dictates or edits, so say which happened and
        // how to take it back: the target app's own undo.
        recording_overlay::show_insertion_notice(app, SMART_EDIT_REPLACED, None);
    }
    let warning = if history_save_status == HistorySaveStatus::AudioUnavailable {
        completion_persistence_warning(history_save_status, metric_failed)
    } else {
        edit_persistence_warning(
            insertion,
            history_save_status == HistorySaveStatus::Failed,
            metric_failed,
        )
    };
    if let Some((kind, message)) = warning {
        emit_status(app, kind, message);
    }
    report_temp_cleanup(app, &mut artifact_cleanup);
    Ok(RecordingResult {
        text: edited,
        insertion: insertion_label.into(),
        duration_ms,
        latency_ms,
    })
}
