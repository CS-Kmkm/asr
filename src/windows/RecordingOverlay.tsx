import { forwardRef, memo, useEffect, useImperativeHandle, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { cancelRecording, copyFailedInsertion, cycleVoiceTranslationTarget } from "../api";
import { Icon } from "../components/Icon";
import { insertionDetailLabels, insertionOutcomeNotices, isAppMessage, translateAppMessage, useI18n, type MessageKey } from "../i18n";
import type { AppState, AudioLevel, LiveSubtitle } from "../types";

const OVERLAY_WAVE_BAR_COUNT = 9;
const OVERLAY_WAVE_MIN_PX = 3;
const OVERLAY_WAVE_MAX_PX = 17;
const OVERLAY_WAVE_MIN_SCALE = OVERLAY_WAVE_MIN_PX / OVERLAY_WAVE_MAX_PX;

type WaveformHandle = {
  push: (level: number) => void;
  reset: () => void;
};

const RecordingWaveform = memo(forwardRef<WaveformHandle>(function RecordingWaveform(_props, ref) {
  const barRefs = useRef<Array<HTMLElement | null>>([]);
  const levelsRef = useRef<number[]>(Array(OVERLAY_WAVE_BAR_COUNT).fill(0));

  const applyLevels = (levels: number[]) => {
    for (let i = 0; i < OVERLAY_WAVE_BAR_COUNT; i += 1) {
      const el = barRefs.current[i];
      if (!el) continue;
      const amplitude = levels[i] ?? 0;
      const scale = (OVERLAY_WAVE_MIN_PX + amplitude * (OVERLAY_WAVE_MAX_PX - OVERLAY_WAVE_MIN_PX)) / OVERLAY_WAVE_MAX_PX;
      el.style.transform = `scaleY(${scale.toFixed(4)})`;
      el.style.opacity = (0.45 + amplitude * 0.55).toFixed(3);
    }
  };

  useImperativeHandle(ref, () => ({
    push(level: number) {
      const levels = levelsRef.current;
      levels.copyWithin(0, 1);
      levels[OVERLAY_WAVE_BAR_COUNT - 1] = level;
      applyLevels(levels);
    },
    reset() {
      levelsRef.current.fill(0);
      applyLevels(levelsRef.current);
    },
  }), []);

  useEffect(() => {
    applyLevels(levelsRef.current);
  }, []);

  return (
    <span className="recording-wave" aria-hidden="true">
      {Array.from({ length: OVERLAY_WAVE_BAR_COUNT }, (_, index) => (
        <i
          key={index}
          ref={(el) => {
            barRefs.current[index] = el;
          }}
          style={{
            transform: `scaleY(${OVERLAY_WAVE_MIN_SCALE.toFixed(4)})`,
            opacity: 0.45,
          }}
        />
      ))}
    </span>
  );
}));
const OVERLAY_PREVIEW_CHARS = 140;

interface CorrectionPreview {
  text: string;
  stage: "draft" | "streaming" | "final" | "fallback";
}

interface VoiceModeEvent {
  // "selected_translate" is the selected-text translation, which has no recording.
  mode: "dictate" | "translate" | "edit" | "ask" | "selected_translate";
  targetLanguage: string | null;
  // What the Smart Dictate/Edit key chose at the press; absent otherwise.
  smartRoute?: SmartRoute | null;
  // Why a Smart take is copy-only; absent for other routes.
  smartReason?: string | null;
  // How long the route is named; the backend widens the window as long.
  smartRouteMs?: number;
}

type SmartRoute = "edit" | "dictate" | "copy_only";

const smartRouteLabels: Record<SmartRoute, MessageKey> = {
  edit: "Smart: editing the selection",
  dictate: "Smart: dictating",
  copy_only: "Smart: copy only (selection unknown)",
};

// Copy-only says why the selection could not be used, so the user knows
// what to change (focus a field, finish the IME conversion, ...).
const copyOnlyReasonLabels: Record<string, MessageKey> = {
  no_target: "Smart: copy only (no text field)",
  this_app: "Smart: copy only (this app is focused)",
  protected: "Smart: copy only (protected field)",
  ime_composing: "Smart: copy only (IME conversion open)",
  unreadable: "Smart: copy only (selection unknown)",
};

function smartRouteLabel(route: SmartRoute, reason: string | null | undefined): MessageKey {
  if (route === "copy_only" && reason && Object.prototype.hasOwnProperty.call(copyOnlyReasonLabels, reason)) return copyOnlyReasonLabels[reason];
  return smartRouteLabels[route];
}

// How long the recording view names the Smart route before its usual label,
// unless the event says otherwise.
const SMART_ROUTE_MS = 2_500;

// Fixed outcome and reason codes for insertion.
interface InsertionNoticeEvent {
  outcome: string;
  detail: string | null;
  durationMs: number;
  recoveryOperationId: number | null;
}

// A failure or warning sentence from the backend, shown while the main
// window may be hidden. The backend chooses how long it stays up.
interface OverlayMessageEvent {
  severity: "failure" | "warning";
  message: string;
  durationMs: number;
}

// A refused hotkey press, flashed inside the live view without replacing it.
interface OverlayHintEvent {
  message: string;
  durationMs: number;
}

type OverlayNotice =
  | ({ kind: "insertion" } & InsertionNoticeEvent)
  | ({ kind: "message" } & OverlayMessageEvent);

const translationLanguageKeys: Record<string, MessageKey> = {
  en: "English",
  ja: "Japanese",
  zh: "Chinese",
  es: "Spanish",
  fr: "French",
  pt: "Portuguese",
  de: "German",
  ko: "Korean",
};

// Live text stays up after stop only until the final recognition replaces it.
const LIVE_TEXT_STAGES: readonly AppState["stage"][] = ["finishing_audio", "transcribing"];

function isLivePhase(phase: AppState["phase"]) {
  return phase === "recording" || phase === "processing" || phase === "injecting";
}

function compactOverlayPreview(text: string): string {
  const characters = Array.from(text.trim());
  return characters.length > OVERLAY_PREVIEW_CHARS
    ? `…${characters.slice(-OVERLAY_PREVIEW_CHARS).join("")}`
    : characters.join("");
}

function InsertionRecovery({ operationId }: { operationId: number }) {
  const { t } = useI18n();
  const [copyState, setCopyState] = useState<"idle" | "copying" | "copied" | "failed">("idle");

  async function copy() {
    setCopyState("copying");
    try {
      await copyFailedInsertion(operationId);
      setCopyState("copied");
    } catch {
      setCopyState("failed");
    }
  }

  return <div className="insertion-recovery">
    <button className="secondary" type="button" disabled={copyState === "copying" || copyState === "copied"} onClick={() => void copy()}>
      {t(copyState === "copied" ? "Copied" : "Copy result")}
    </button>
    {copyState === "copied" && <span role="status">{t("Paste with Ctrl+V")}</span>}
    {copyState === "failed" && <span role="alert">{t("Copy failed")}</span>}
  </div>;
}

export function RecordingOverlay() {
  const { language, t } = useI18n();
  const waveformRef = useRef<WaveformHandle | null>(null);
  const [phase, setPhase] = useState<AppState["phase"]>("idle");
  const [stage, setStage] = useState<AppState["stage"]>("idle");
  const previousPhase = useRef<AppState["phase"]>("idle");
  const [message, setMessage] = useState<string | null>(null);
  const [messageCode, setMessageCode] = useState<string | null>(null);
  const [preview, setPreview] = useState<CorrectionPreview | null>(null);
  // `null` when this take has no live recognition; "" reserves the subtitle
  // row until the first text arrives.
  const [liveText, setLiveText] = useState<string | null>(null);
  const [voiceMode, setVoiceMode] = useState<VoiceModeEvent>({
    mode: "dictate",
    targetLanguage: null,
  });
  const [notice, setNotice] = useState<OverlayNotice | null>(null);
  const noticeTimer = useRef<number | undefined>(undefined);
  const [hint, setHint] = useState<string | null>(null);
  const hintTimer = useRef<number | undefined>(undefined);
  const [smartRoute, setSmartRoute] = useState<MessageKey | null>(null);
  const smartRouteTimer = useRef<number | undefined>(undefined);

  useEffect(() => {
    // The latest notice replaces any earlier one, like the backend window.
    const showNotice = (next: OverlayNotice, durationMs: number) => {
      window.clearTimeout(noticeTimer.current);
      setNotice(next);
      noticeTimer.current = window.setTimeout(() => setNotice(null), durationMs);
    };
    const listeners = Promise.all([
      listen<InsertionNoticeEvent>("insertion-notice", ({ payload }) => {
        showNotice({ kind: "insertion", ...payload }, payload.durationMs);
      }),
      listen<OverlayMessageEvent>("overlay-message", ({ payload }) => {
        showNotice({ kind: "message", ...payload }, payload.durationMs);
      }),
      listen<OverlayHintEvent>("overlay-hint", ({ payload }) => {
        window.clearTimeout(hintTimer.current);
        setHint(payload.message);
        hintTimer.current = window.setTimeout(() => setHint(null), payload.durationMs);
      }),
      listen<AudioLevel>("audio-level", ({ payload }) => {
        const rms = Number.isFinite(payload.rms) ? payload.rms : 0;
        const peak = Number.isFinite(payload.peak) ? payload.peak : 0;
        const inputLevel = Math.max(rms * 3.5, peak);
        const normalizedLevel = inputLevel < 0.015 ? 0 : Math.min(1, inputLevel);
        waveformRef.current?.push(normalizedLevel);
      }),
      listen<AppState>("app-state", ({ payload }) => {
        const recordingStarted = payload.phase === "recording" && previousPhase.current !== "recording";
        if (isLivePhase(payload.phase) && !isLivePhase(previousPhase.current)) {
          window.clearTimeout(noticeTimer.current);
          setNotice(null);
        }
        if (payload.phase !== previousPhase.current) {
          // A hint belongs to the view that showed it, as the backend's
          // widening does: a recording's hint never covers its processing.
          window.clearTimeout(hintTimer.current);
          setHint(null);
        }
        previousPhase.current = payload.phase;
        // A cancelled or finished take never shows its live text again.
        const keepsLiveText = payload.phase === "recording"
          || (payload.phase === "processing" && LIVE_TEXT_STAGES.includes(payload.stage));
        if (recordingStarted || !keepsLiveText) setLiveText(null);
        setPhase(payload.phase);
        setStage(payload.stage);
        setMessage(payload.message);
        setMessageCode(payload.messageCode);
        if (recordingStarted) {
          waveformRef.current?.reset();
          setPreview(null);
        } else if (
          payload.phase === "processing" &&
          (["preparing_model", "finishing_audio", "transcribing", "retrying"].includes(payload.stage)
            || (payload.stage === "translating" && payload.operation === "selected_text"))
        ) {
          setPreview(null);
        }
      }),
      listen<LiveSubtitle>("live-subtitle", ({ payload }) => {
        // Only the running recording publishes live text.
        if (previousPhase.current === "recording") setLiveText(payload.text);
      }),
      listen<CorrectionPreview>("correction-preview", ({ payload }) => {
        setLiveText(null);
        setPreview((current) => {
          if (payload.stage !== "streaming") return payload;
          return {
            ...payload,
            text: current?.stage === "streaming" ? current.text + payload.text : payload.text,
          };
        });
      }),
      listen<VoiceModeEvent>("voice-mode", ({ payload }) => {
        setVoiceMode(payload);
        window.clearTimeout(smartRouteTimer.current);
        const route = payload.smartRoute && Object.prototype.hasOwnProperty.call(smartRouteLabels, payload.smartRoute) ? payload.smartRoute : null;
        setSmartRoute(route ? smartRouteLabel(route, payload.smartReason) : null);
        if (route) smartRouteTimer.current = window.setTimeout(() => setSmartRoute(null), payload.smartRouteMs ?? SMART_ROUTE_MS);
      }),
    ]);

    return () => {
      window.clearTimeout(noticeTimer.current);
      window.clearTimeout(hintTimer.current);
      window.clearTimeout(smartRouteTimer.current);
      void listeners.then((unlisten) => unlisten.forEach((fn) => fn()));
    };
  }, []);

  if (!isLivePhase(phase) && notice?.kind === "message") {
    const failed = notice.severity === "failure";
    return (
      <div className={`recording-overlay notice message${failed ? " failed" : ""}`} role="alert" aria-live="assertive">
        <span className="notice-mark" aria-hidden="true">
          <Icon name={failed ? "close" : "alert"} size={12} strokeWidth={2.4} />
        </span>
        <div className="processing-copy">
          <span className="recording-overlay-label">{t(failed ? "Not completed" : "Completed with a warning")}</span>
          <span className="notice-detail">
            {isAppMessage(notice.message)
              ? translateAppMessage(language, notice.message)
              : t("Open the app window for details.")}
          </span>
        </div>
      </div>
    );
  }

  if (!isLivePhase(phase) && notice?.kind === "insertion") {
    // A lost previous clipboard does not change how the insertion went.
    const outcome = notice.outcome.replace(/_not_restored$/, "");
    const failed = outcome === "insertion_failed";
    // The paste was sent; only its confirmation is unavailable in this field.
    const sent = outcome === "paste_unverified";
    const confirmed = outcome === "dictation_inserted";
    const outcomeKey = insertionOutcomeNotices[notice.outcome];
    const detailKey = notice.detail ? insertionDetailLabels[notice.detail] : undefined;
    return (
      <div className={`recording-overlay notice${confirmed ? " confirmed" : failed ? " failed" : sent ? " sent" : ""}`} role={failed ? "alert" : "status"} aria-live={failed ? "assertive" : "polite"}>
        <span className="notice-mark" aria-hidden="true">
          <Icon name={confirmed ? "check" : failed ? "close" : sent ? "info" : "alert"} size={confirmed ? 13 : 12} strokeWidth={2.4} />
        </span>
        <div className="processing-copy">
          <span className="recording-overlay-label">{outcomeKey ? t(outcomeKey) : notice.outcome}</span>
          {notice.detail && <span className="notice-detail">{detailKey ? t(detailKey) : notice.detail}</span>}
        </div>
        {failed && typeof notice.recoveryOperationId === "number" && <InsertionRecovery key={notice.recoveryOperationId} operationId={notice.recoveryOperationId} />}
      </div>
    );
  }

  // Cancels like Esc: nothing is inserted. Clicking never focuses the overlay.
  const cancelButton = (
    <button
      className="overlay-cancel"
      type="button"
      title={t("Cancel (Esc)")}
      aria-label={t("Cancel (Esc)")}
      onClick={() => void cancelRecording().catch(() => undefined)}
    >
      <Icon name="close" size={13} strokeWidth={2.2} />
    </button>
  );

  // Not announced: a screen reader would read every revision while speaking.
  const subtitle = (text: string) => (
    <span className="live-subtitle" aria-live="off">
      {text && <>
        <span className="live-subtitle-label">{t("Live draft")}</span>
        <span className="live-subtitle-text"><span>{compactOverlayPreview(text)}</span></span>
      </>}
    </span>
  );

  if (phase === "recording") {
    const controls = (
      <>
        <span className="recording-leading">
          <span className="recording-live-dot" aria-hidden="true" />
          <span
            className={`recording-overlay-label${hint ? " overlay-hint" : ""}`}
            role={hint ? "alert" : undefined}
          >
            {hint
              ? translateAppMessage(language, hint)
              : smartRoute
              ? t(smartRoute)
              : voiceMode.mode === "translate"
              ? t("Translating")
              : voiceMode.mode === "edit"
                ? t("Editing")
                : voiceMode.mode === "ask"
                  ? t("Ask Anything")
                : t("Listening")}
          </span>
        </span>
        <RecordingWaveform ref={waveformRef} />
        {voiceMode.mode === "translate" && voiceMode.targetLanguage && (
          <button
            className="translation-target-button"
            type="button"
            title={t("Cycle the target language for this recording.")}
            aria-label={`${t("Translation target")}: ${t(translationLanguageKeys[voiceMode.targetLanguage] ?? "Language")}`}
            onClick={() => void cycleVoiceTranslationTarget().catch(() => undefined)}
          >
            {t(translationLanguageKeys[voiceMode.targetLanguage] ?? "Language")} <span aria-hidden="true">↻</span>
          </button>
        )}
        {cancelButton}
      </>
    );

    return (
      <div
        className={`recording-overlay recording${liveText !== null ? " with-subtitle" : ""}`}
        role="status"
        aria-label={t("Recording in progress")}
      >
        {liveText !== null ? (
          <>
            <div className="overlay-top-row">{controls}</div>
            {subtitle(liveText)}
          </>
        ) : controls}
      </div>
    );
  }

  if (phase !== "processing" && phase !== "injecting") return null;

  const compactPreview = compactOverlayPreview(preview?.text ?? "");
  // A start waiting for the model has not published its voice mode yet.
  const preparing = stage === "preparing_model";
  // The last live text until the draft or correction preview replaces it.
  const lastLiveText = !preview && !preparing && liveText ? liveText : null;
  const label = preparing
    ? t("Preparing speech model")
    : phase === "injecting"
    ? t(stage === "updating_text" ? "Updating text" : "Inserting")
    : voiceMode.mode === "selected_translate"
    ? t("Selected-text translation")
    : voiceMode.mode === "ask"
    ? t("Ask Anything")
    : voiceMode.mode === "edit"
    ? t("Editing")
    : stage === "finishing_audio"
        ? t("Finishing audio")
        : stage === "transcribing" || stage === "retrying"
          ? t("Transcribing")
          : preview?.stage === "draft"
            ? t("Transcript ready")
            : preview?.stage === "streaming"
              ? t("AI correcting")
              : preview?.stage === "fallback"
                ? t("Using transcript")
                : t("Processing");

  return (
    <div className={`recording-overlay processing${liveText !== null ? " with-subtitle" : ""}`} role="status" aria-live="polite">
      <span className="processing-spinner" aria-hidden="true" />
      <div className="processing-copy">
        <span className="recording-overlay-label">{label}</span>
        {hint ? (
          // The final paste waits for the user (for example an open IME
          // conversion), so say what to do instead of the text preview.
          <span className="correction-preview overlay-hint" role="alert">
            {translateAppMessage(language, hint)}
          </span>
        ) : lastLiveText ? subtitle(lastLiveText) : (
          <span className={`correction-preview${compactPreview && !preparing ? "" : " pending"}`}>
            {preparing
              ? t("Starts when ready")
              : compactPreview || translateAppMessage(language, message, messageCode) || t("Preparing text…")}
          </span>
        )}
      </div>
      {phase === "processing" && cancelButton}
    </div>
  );
}
