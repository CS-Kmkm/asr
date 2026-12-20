import type { Settings } from "../types";
import { useI18n, type MessageKey } from "../i18n";
import { catalogEntryFor } from "../modelCatalog";
import { executionPresets, executionPresetPatch, type ExecutionPreset } from "../executionPresets";
import { HelpHint, SettingRow, Toggle } from "./ui";

const names: Record<ExecutionPreset, MessageKey> = {
  fast_japanese: "Fast Japanese", live_streaming: "Live Streaming (experimental)",
  smart_local: "Smart Local", hybrid: "Hybrid", cloud_quality: "Cloud Quality", technical: "Technical",
};

export function isStreamingCapable(settings: Settings): boolean {
  const qwenService = settings.asrBackend === "openai-compatible" && settings.qwenDemoStreaming;
  return qwenService || (catalogEntryFor(settings.asrBackend, settings.modelId)?.entry.inference.includes("stateful_streaming") ?? false);
}

export function ExecutionSettings({ settings, onSave, recording, section = "all" }: {
  settings: Settings; onSave: (patch: Partial<Settings>) => void; recording: boolean;
  section?: "all" | "behavior" | "advanced";
}) {
  const { t } = useI18n();
  const qwenService = settings.asrBackend === "openai-compatible" && settings.qwenDemoStreaming;
  const streamingCapable = isStreamingCapable(settings);
  const streamingLabel = qwenService ? t("Buffered streaming (Qwen service)") : t("Stateful streaming (experimental)");
  const audioDestination = settings.asrBackend === "openai-compatible"
    ? `${settings.offlineOnly ? t("Blocked by offline mode") + ": " : ""}${settings.apiBaseUrl}`
    : t("This computer");
  const textDestination = settings.correctionProvider === "local"
    ? settings.localCorrectionBaseUrl
    : `${settings.offlineOnly ? t("Blocked by offline mode") + ": " : ""}${settings.correctionProvider === "openai" ? "OpenAI" : "Google Gemini"}`;
  return <>
    {(section === "all" || section === "behavior") && <>
      <SettingRow title={t("Execution preset")} detail={t("Apply a starting configuration, then edit speech and AI models independently in Models and Writing. Cloud presets still require separate Privacy consent and may incur API charges.")} detailMode="inline"
        control={<select aria-label={t("Execution preset")} value="" disabled={recording} onChange={event => {
          if (event.target.value) onSave(executionPresetPatch(event.target.value as ExecutionPreset));
        }}>
          <option value="">{t("Choose a preset")}</option>
          {executionPresets.map(preset => <option key={preset} value={preset} disabled={settings.offlineOnly && (preset === "hybrid" || preset === "cloud_quality")}>{t(names[preset])}</option>)}
        </select>} />
      <SettingRow title={t("Offline only")} detail={t("Blocks cloud audio, cloud text and new model downloads. Prepare local models first. A failed provider never switches to another cloud service.")} detailMode="inline"
        control={<Toggle label={t("Offline only")} checked={settings.offlineOnly} disabled={recording} onChange={offlineOnly => onSave({ offlineOnly })} />} />
      <p className="settings-note">
        <strong>{t("Audio destination")}:</strong> {audioDestination} · <strong>{t("Text and selection destination")}:</strong> {textDestination}{" "}
        <HelpHint label={t("Text and selection destination")}>{t("Text destination applies to editing, translation and answers, even when dictation correction is off. Local speech and a local LLM may compete for GPU memory; keep only the models you need loaded.")}</HelpHint>
      </p>
    </>}
    {(section === "all" || section === "advanced") && <>
      {settings.asrBackend === "openai-compatible" && <SettingRow title={t("Use Qwen official streaming service")}
        detail={t("Connects to a separately run Qwen vLLM demo service at a localhost URL (http://127.0.0.1:8000). Uses automatic language detection and requires audio consent; nothing is installed locally.")} detailMode="inline"
        control={<Toggle label={t("Use Qwen official streaming service")} checked={settings.qwenDemoStreaming} disabled={recording} onChange={qwenDemoStreaming => onSave({ qwenDemoStreaming, speechLocale: null })} />} />}
      {streamingCapable && <SettingRow title={streamingLabel} detail={qwenService ? t("Shows cumulative preview text from buffered audio and re-recognizes the full recording when you stop. Audio is sent only to your configured endpoint.") : t("Keeps recognition state while recording and inserts the verified final text once (falls back to full recognition on error). Uses fixed manual gain; noise suppression and automatic gain apply only to fallback.")} detailMode="inline"
        control={<Toggle label={streamingLabel} checked={settings.statefulStreaming} disabled={recording} onChange={statefulStreaming => onSave({ statefulStreaming })} />} />}
      {qwenService && <p className="settings-note">{t("Qwen preview also requires Live transcription preview in Privacy. When it is off, audio is sent only after stop.")}</p>}
    </>}
  </>;
}
