import { ShortcutField } from "../components/ShortcutField";
import { useState } from "react";
import { SetupTests } from "../components/SetupTests";
import { HelpHint, IconButton, ModelProgressBar, SettingRow } from "../components/ui";
import type { AppState, AudioDevice, GpuDiagnostics, ModelProgress, ModelStatus, Settings, UiLanguage } from "../types";
import { translateAppMessage, useI18n, type MessageKey } from "../i18n";
import { catalogEntryFor } from "../modelCatalog";
import { speechApiConsentKey } from "../privacy";

function gpuSummary(gpu: GpuDiagnostics | null, t: (key: MessageKey) => string, language: UiLanguage) {
  if (!gpu) return t("Checking GPU automatically...");
  const recommendation = translateAppMessage(language, gpu.recommendation);
  if (gpu.status !== "available") return `${t("Checked automatically.")} ${recommendation}`;

  const hardware = [
    gpu.adapterName,
    gpu.memoryTotalMb ? `${gpu.memoryTotalMb} MB VRAM` : null,
    gpu.driverVersion ? `${t("driver")} ${gpu.driverVersion}` : null,
  ]
    .filter(Boolean)
    .join(" · ");
  return `${t("Detected automatically:")} ${hardware}. ${recommendation}`;
}

function endpointHost(baseUrl: string) {
  try {
    return new URL(baseUrl).host;
  } catch {
    return "";
  }
}

export function SetupPage({
  settings,
  devices,
  gpu,
  gpuChecking,
  onSettingsChange,
  onConfigureModel,
  onOpenPrivacy,
  onLoadModel,
  modelLoading = false,
  modelReady = false,
  model,
  progress = null,
  onDiagnoseGpu,
  onFinish,
  onRefreshDevices,
  appState,
  testsDisabled = false,
  onPrepareTest,
}: {
  settings: Settings;
  devices: AudioDevice[];
  gpu: GpuDiagnostics | null;
  gpuChecking: boolean;
  onSettingsChange: (settings: Settings) => void;
  onConfigureModel: () => void;
  onOpenPrivacy?: () => void;
  onLoadModel?: () => void;
  modelLoading?: boolean;
  modelReady?: boolean;
  model?: ModelStatus | null;
  progress?: ModelProgress | null;
  onDiagnoseGpu: () => void;
  onFinish: () => void;
  onRefreshDevices?: () => void;
  appState?: AppState;
  testsDisabled?: boolean;
  onPrepareTest?: () => Promise<boolean>;
}) {
  const { t, language } = useI18n();
  const [testing, setTesting] = useState(false);
  const usesSpeechApi = settings.asrBackend === "openai-compatible";
  const catalog = catalogEntryFor(settings.asrBackend, settings.modelId);
  const catalogName = catalog?.entry.displayName ?? t("ASR model");
  const selectedModel = usesSpeechApi || catalog?.custom ? settings.modelId || catalogName : catalogName;
  const modelError = model?.state === "error" && !modelLoading;
  const consents = settings.cloudConsents ?? [];
  const speechAllowed = consents.includes(speechApiConsentKey(settings.apiBaseUrl));
  const cloudStatus = (allowed: boolean) => t(settings.offlineOnly ? "Blocked by offline mode"
    : allowed ? "Cloud consent granted" : "Cloud consent required");
  const speechLocation = usesSpeechApi
    ? [t("API connection"), endpointHost(settings.apiBaseUrl), cloudStatus(speechAllowed)].filter(Boolean).join(" · ")
    : t("On this device");
  const correctionProvider = settings.correctionProvider;
  const correctionLocation = !settings.textCorrectionEnabled ? t("Off")
    : correctionProvider === "local" ? t("On this device")
    : [correctionProvider === "openai" ? "OpenAI" : "Gemini", cloudStatus(consents.includes(correctionProvider))].join(" · ");
  const loadLabel = modelLoading ? "Model loading" : modelError ? "Retry"
    : usesSpeechApi ? "Prepare API connection" : "Download and load speech model";
  const apiBlocked = usesSpeechApi && (settings.offlineOnly || !speechAllowed);
  const readyForSetup = modelReady && !apiBlocked;
  return (
    <section className="panel">
      <div className="setting-title section-title"><h2>{t("Configure local dictation")}</h2><HelpHint label={t("Configure local dictation")}>{t("Speech recognition is local by default. Cloud services require consent; downloads begin only when you load a model.")}</HelpHint></div>
      <div className="setup-step"><h3><span>1</span>{t("Microphone and shortcut")}</h3><div className="steps">
        <SettingRow
          title={t("Microphone")}
          detail={t("Captured only while recording.")}
          control={
            <div className="inline-control"><select
              value={settings.microphoneId ?? ""}
              onChange={(e) =>
                onSettingsChange({ ...settings, microphoneId: e.target.value || null })
              }
            >
              <option value="">{t("System default")}</option>
              {settings.microphoneId && !devices.some((device) => device.id === settings.microphoneId) && <option value={settings.microphoneId}>{t("Unavailable device")}</option>}
              {devices.map((device) => (
                <option key={device.id} value={device.id}>
                  {device.name}
                  {device.isDefault ? ` (${t("default")})` : ""}
                </option>
              ))}
            </select>{onRefreshDevices && <IconButton icon="refresh" label={t("Refresh microphones")} onClick={onRefreshDevices} />}</div>
          }
        />
        <SettingRow
          title={t("Global hotkey")}
          detail={t(settings.holdToTalk.dictate ? "Hold the shortcut to record. Release it to stop." : "Press once to record. Press again to stop.")}
          detailMode="inline"
          control={
            <ShortcutField label={t("Global hotkey")} value={settings.shortcuts.dictate[0]} onChange={(value) => onSettingsChange({ ...settings, shortcuts: { ...settings.shortcuts, dictate: [value, ...settings.shortcuts.dictate.slice(1)] } })} />
          }
        />
      </div></div>
      <div className="setup-step"><h3><span>2</span>{t("Prepare speech model")}</h3><div className="steps">
        <SettingRow
          title={t("ASR model")}
          detail={selectedModel}
          detailMode="inline"
          control={apiBlocked ? onOpenPrivacy && (
            <button className="secondary" onClick={onOpenPrivacy}>{t("Review consent")}</button>
          ) : readyForSetup && !modelLoading ? <span role="status">{t("Ready")}</span> : onLoadModel && (
            <button className="secondary" disabled={modelLoading || testsDisabled || testing} onClick={onLoadModel}>
              {t(loadLabel)}
            </button>
          )}
        />
        <dl className="data-flow">
          <div><dt>{t("Speech recognition")}</dt><dd>{speechLocation}</dd></div>
          <div><dt>{t("AI text correction")}</dt><dd>{correctionLocation}</dd></div>
        </dl>
        {!readyForSetup && model?.state === "ready" && !apiBlocked && !modelLoading &&
          <p role="status">{t("Load the selected speech model to finish setup.")}</p>}
        {apiBlocked ? <p role="status">{settings.offlineOnly
          ? translateAppMessage(language, "Offline mode blocks cloud speech. Select a local speech model.")
          : t("Cloud consent required")}</p>
          : modelError && <p role="alert">{translateAppMessage(language, model.detail) || t("Model error")}</p>}
        <details className="utility-disclosure"><summary>{t("Model options")}</summary>
          <button type="button" className="secondary" disabled={modelLoading || testing} onClick={onConfigureModel}>
            {t("Configure model")}
          </button>
          <SettingRow
            title={t("GPU")}
            detail={gpuSummary(gpu, t, language)}
            control={
              <button className="secondary" onClick={onDiagnoseGpu} disabled={gpuChecking}>
                {gpuChecking ? t("Checking") : t("Recheck GPU")}
              </button>
            }
          />
        </details>
      </div>
      {progress && <ModelProgressBar progress={progress} />}
      </div>
      <div className="setup-step"><h3><span>3</span>{t("Check your setup")}</h3>
      {appState && onPrepareTest && <SetupTests state={appState} modelReady={readyForSetup} disabled={testsDisabled || modelLoading} onPrepare={onPrepareTest} onBusyChange={setTesting} />}
      </div>
      <div className="action-icons">
      <button className="primary" disabled={!readyForSetup || modelLoading || testing || testsDisabled} onClick={onFinish}>
        {t("Finish setup")}
      </button>
      {!readyForSetup && <HelpHint label={t("Finish setup")}>{t("Load the selected speech model before finishing setup.")}</HelpHint>}
      </div>
    </section>
  );
}
