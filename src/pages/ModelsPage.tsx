import { useEffect, useMemo, useRef, useState, type FormEvent } from "react";
import { CollapsibleSection, HelpHint, ModelProgressBar, SettingRow, SettingsGroup, Toggle } from "../components/ui";
import { ApiKeySettings } from "../components/ApiKeySettings";
import { speechApiConsentKey } from "../privacy";
import type {
  AsrBackend,
  CustomModel,
  GpuDiagnostics,
  ModelQuantization,
  Settings,
  ModelStatus,
  ModelProgress,
} from "../types";
import { translateAppMessage, useI18n } from "../i18n";
import type { MessageKey } from "../i18n";
import { ModelCatalogOverview, ModelDetails } from "../components/ModelDetails";
import {
  availableModels,
  catalogEntryFor,
  decisionConflictsWithAsr,
  isPinnedBackend,
  modelCatalog,
  type CatalogModel,
} from "../modelCatalog";

type ModelConfiguration = Pick<
  Settings,
  | "asrBackend"
  | "asrDevice"
  | "modelId"
  | "modelQuantization"
  | "apiBaseUrl"
  | "apiKeyEnvVar"
>;
const ADDITIONAL_MODEL_VALUE = "__additional_model__";
/** The model a pinned backend uses: the configured one when it is pinned, else its first catalog model. */
function pinnedModelId(backend: AsrBackend, modelId: string) {
  const models = availableModels(backend);
  return models.some((entry) => entry.modelId === modelId) ? modelId : models[0]?.modelId ?? "";
}

const japaneseModelDetails: Partial<Record<string, MessageKey>> = {
  "haas-ja-v1.5": "Japanese only. Vulkan encoder and CPU decoder; Q8_0. Downloads about 690 MB on first load.",
  "haas-ja-v1.0": "Japanese only. Haas had the fewest errors on long Japanese clips in a 12-clip CPU comparison.",
  "parakeet-tdt_ctc-0.6b-ja": "Japanese only. Parakeet had the fewest errors on mixed Japanese–English clips in a 12-clip CPU comparison.",
  "qwen3-asr-0.6b": "Multilingual. Qwen accepts dictionary words during recognition. The 0.6B model used more time and memory than Haas and Parakeet in a 12-clip CPU comparison.",
  "qwen3-asr-1.7b": "Multilingual. Qwen accepts dictionary words during recognition.",
};

const MULTILINGUAL_ORDER: string[] = [
  "faster-whisper:large-v3-turbo",
  "transformers-asr:qwen3-asr-0.6b",
  "speech-cpp:qwen3-asr-0.6b",
  "transformers-asr:qwen3-asr-1.7b",
  "speech-cpp:qwen3-asr-1.7b",
  "transformers-asr:cohere-transcribe-2.0",
  "transformers-asr:cohere-transcribe-2.0-nano",
  "sherpa-onnx:nemotron-3.5-streaming-560ms",
  "vibevoice:microsoft/VibeVoice-ASR-HF",
];

const CATALOG_SHORT_LABELS: Partial<Record<string, string>> = {
  "faster-whisper:large-v3-turbo": "Whisper large-v3-turbo",
  "vibevoice:microsoft/VibeVoice-ASR-HF": "VibeVoice-ASR (CUDA)",
  "speech-cpp:haas-ja-v1.5": "Haas v1.5 (Vulkan)",
  "speech-cpp:haas-ja-v1.0": "Haas (Vulkan)",
  "speech-cpp:parakeet-tdt_ctc-0.6b-ja": "Parakeet TDT-CTC 0.6B (Vulkan)",
  "speech-cpp:qwen3-asr-0.6b": "Qwen3-ASR 0.6B (Vulkan)",
  "speech-cpp:qwen3-asr-1.7b": "Qwen3-ASR 1.7B (Vulkan)",
  "sherpa-onnx:reazonspeech-k2-v2": "ReazonSpeech K2 v2 (ONNX)",
  "sherpa-onnx:nemotron-3.5-streaming-560ms": "Nemotron 3.5 Streaming (ONNX)",
  "transformers-asr:qwen3-asr-0.6b": "Qwen3-ASR 0.6B (CUDA)",
  "transformers-asr:qwen3-asr-1.7b": "Qwen3-ASR 1.7B (CUDA)",
  "transformers-asr:cohere-transcribe-2.0": "Cohere Transcribe 2 (CUDA)",
  "transformers-asr:cohere-transcribe-2.0-nano": "Cohere Transcribe Nano (CUDA)",
};

function catalogValue(backend: AsrBackend, modelId: string | null) {
  return `catalog:${backend}:${modelId ?? ""}`;
}

function catalogOptionLabel(entry: CatalogModel, t: (key: MessageKey) => string) {
  if (entry.backend === "openai-compatible") return t("OpenAI-compatible API");
  return CATALOG_SHORT_LABELS[entry.id] ?? entry.displayName;
}

function runtimeTag(entry: CatalogModel): string {
  switch (entry.backend) {
    case "openai-compatible": return "HTTP API";
    case "speech-cpp": return entry.decoderOnCpu ? "Vulkan · CPU" : "Vulkan";
    case "sherpa-onnx": return "ONNX · CUDA / CPU";
    case "transformers-asr": return "CUDA / CPU";
    case "faster-whisper": return "CPU / CUDA";
    case "vibevoice": return "CUDA";
    default: return entry.devices.join(" / ").toUpperCase();
  }
}

function customModelValue(model: CustomModel) {
  return `custom:${encodeURIComponent(model.asrBackend)}:${encodeURIComponent(model.modelId)}`;
}

const modelTypeOptions: Array<{ value: AsrBackend; label: MessageKey }> = [
  { value: "faster-whisper", label: "Whisper model" },
  { value: "vibevoice", label: "VibeVoice model" },
  { value: "openai-compatible", label: "OpenAI-compatible API model" },
];

function modelTypeLabel(backend: AsrBackend) {
  return modelTypeOptions.find((option) => option.value === backend)?.label ?? "Model ID";
}

function sortMultilingual(a: CatalogModel, b: CatalogModel) {
  const ai = MULTILINGUAL_ORDER.indexOf(a.id);
  const bi = MULTILINGUAL_ORDER.indexOf(b.id);
  if (ai !== -1 && bi !== -1) return ai - bi;
  if (ai !== -1) return -1;
  if (bi !== -1) return 1;
  return a.displayName.localeCompare(b.displayName);
}

export function ModelsPage({
  gpu,
  settings,
  asrBackendOptions,
  modelLoading,
  onConfigureModel,
  onSaveCustomModel,
  onDiagnoseGpu,
  model,
  progress,
  onOpenLogs,
  onSaveSettings,
}: {
  gpu: GpuDiagnostics | null;
  settings: Settings;
  asrBackendOptions: Array<{ value: AsrBackend; label: MessageKey }>;
  modelLoading: boolean;
  onConfigureModel: (configuration: ModelConfiguration) => void;
  onSaveCustomModel: (model: CustomModel) => Promise<boolean>;
  onDiagnoseGpu: () => void;
  model?: ModelStatus | null;
  progress?: ModelProgress | null;
  onOpenLogs?: () => void;
  onSaveSettings?: (patch: Partial<Settings>) => void;
}) {
  const { t, language } = useI18n();
  const consents = settings.cloudConsents ?? [];
  const changeConsent = (key: string, allowed: boolean) => onSaveSettings?.({
    cloudConsents: allowed
      ? [...new Set([...consents, key])]
      : consents.filter((saved) => saved !== key),
  });
  const asrConsent = speechApiConsentKey(settings.apiBaseUrl);
  const [backend, setBackend] = useState(settings.asrBackend);
  const [device, setDevice] = useState(settings.asrDevice);
  const [additionalModelId, setAdditionalModelId] = useState(settings.modelId ?? "");
  const [quantization, setQuantization] = useState<ModelQuantization>(
    settings.modelQuantization,
  );
  const [apiBaseUrl, setApiBaseUrl] = useState(settings.apiBaseUrl);
  const [apiKeyEnvVar, setApiKeyEnvVar] = useState(settings.apiKeyEnvVar);
  const speechConsentSaved = settings.asrBackend === "openai-compatible"
    && apiBaseUrl.trim() === settings.apiBaseUrl.trim();
  const [modalOpen, setModalOpen] = useState(false);
  const modalRef = useRef<HTMLDialogElement>(null);
  const launcherRef = useRef<HTMLSelectElement>(null);
  const modelIdRef = useRef<HTMLInputElement>(null);
  const [draftBackend, setDraftBackend] = useState<AsrBackend>(settings.asrBackend);
  const [draftModelId, setDraftModelId] = useState("");
  const [savingCustomModel, setSavingCustomModel] = useState(false);

  useEffect(() => {
    setBackend(settings.asrBackend);
    setDevice(settings.asrDevice);
    setAdditionalModelId(settings.modelId ?? "");
    setQuantization(settings.modelQuantization);
    setApiBaseUrl(settings.apiBaseUrl);
    setApiKeyEnvVar(settings.apiKeyEnvVar);
  }, [
    settings.apiBaseUrl,
    settings.apiKeyEnvVar,
    settings.asrBackend,
    settings.asrDevice,
    settings.modelId,
    settings.modelQuantization,
  ]);

  useEffect(() => {
    if (!modalOpen) return;
    const dialog = modalRef.current;
    const launcher = launcherRef.current;
    dialog?.showModal();
    modelIdRef.current?.focus();
    return () => {
      dialog?.close();
      if (launcher?.isConnected) launcher.focus();
    };
  }, [modalOpen]);

  const enabledBackends = useMemo(
    () => new Set(asrBackendOptions.map((option) => option.value)),
    [asrBackendOptions],
  );

  const selectableCatalogModels = useMemo(
    () =>
      modelCatalog.models.filter(
        (entry): entry is CatalogModel & { backend: AsrBackend } =>
          entry.availability === "available" &&
          entry.backend !== null &&
          enabledBackends.has(entry.backend),
      ),
    [enabledBackends],
  );

  const multilingualModels = useMemo(
    () =>
      selectableCatalogModels
        .filter((entry) => entry.languageScope === "multilingual")
        .sort(sortMultilingual),
    [selectableCatalogModels],
  );

  const japaneseModels = useMemo(
    () => selectableCatalogModels.filter((entry) => entry.languageScope === "japanese_only"),
    [selectableCatalogModels],
  );

  const cloudModels = useMemo(
    () => selectableCatalogModels.filter((entry) => entry.backend === "openai-compatible"),
    [selectableCatalogModels],
  );

  const customModels = useMemo(() => {
    const saved = settings.customModels.filter((entry) => !isPinnedBackend(entry.asrBackend));
    if (
      settings.modelId &&
      !isPinnedBackend(settings.asrBackend) &&
      !saved.some(
        (entry) =>
          entry.asrBackend === settings.asrBackend && entry.modelId === settings.modelId,
      )
    ) {
      saved.push({ asrBackend: settings.asrBackend, modelId: settings.modelId });
    }
    return saved;
  }, [settings.asrBackend, settings.customModels, settings.modelId]);

  const japaneseLocaleSupported = settings.speechLocale === null || settings.speechLocale === "ja-JP";
  const pinned = isPinnedBackend(backend);
  const pinnedId = pinned ? pinnedModelId(backend, additionalModelId) : null;
  const pinnedEntry = pinned ? availableModels(backend).find((entry) => entry.modelId === pinnedId) : undefined;
  const selectedModelId = pinned ? pinnedId : additionalModelId || null;
  const savedModelId = isPinnedBackend(settings.asrBackend)
    ? pinnedModelId(settings.asrBackend, settings.modelId ?? "")
    : settings.modelId;
  const resolvedEntry = catalogEntryFor(backend, selectedModelId);
  const configuration: ModelConfiguration = {
    asrBackend: backend,
    asrDevice: device,
    modelId: selectedModelId,
    modelQuantization: quantization,
    apiBaseUrl: apiBaseUrl.trim(),
    apiKeyEnvVar: apiKeyEnvVar.trim(),
  };
  const configurationChanged = backend !== settings.asrBackend || device !== settings.asrDevice
    || selectedModelId !== savedModelId || quantization !== settings.modelQuantization
    || configuration.apiBaseUrl !== settings.apiBaseUrl.trim()
    || configuration.apiKeyEnvVar !== settings.apiKeyEnvVar.trim();
  // The language scope belongs to the model: speech.cpp and sherpa-onnx serve both Japanese-only and multilingual models.
  const japaneseOnlyBlocked = !japaneseLocaleSupported && pinnedEntry?.languageScope === "japanese_only";
  const speechCppBlocked = backend === "speech-cpp" && gpu?.speechCppSupported !== true;
  const summaryWarning = speechCppBlocked || japaneseOnlyBlocked;

  const summaryGuidance = (() => {
    if (backend === "speech-cpp") {
      if (!gpu) return t("Platform support has not been checked. Open GPU and run diagnostics to enable Japanese models.");
      if (!gpu.speechCppSupported) return t("Japanese Vulkan models require Windows x64. Select faster-whisper on this system.");
      if (japaneseOnlyBlocked) return t("Japanese speech models require Japanese or automatic speech language. Select Japanese in Settings or switch to faster-whisper.");
      const modelNote = pinnedId && japaneseModelDetails[pinnedId] ? t(japaneseModelDetails[pinnedId]) : "";
      if (pinnedEntry?.languageScope === "multilingual") {
        const runtimeNote = t("Multilingual, including Japanese. Qwen3-ASR on a Vulkan GPU (not CUDA); Q8_0. Downloads 0.8 GB (0.6B) or 2.2 GB (1.7B) plus the runtime on first load.");
        return [modelNote, runtimeNote].filter(Boolean).join(" ");
      }
      return modelNote || t("Japanese only. Vulkan encoder and CPU decoder; Q8_0. Downloads about 690 MB on first load.");
    }
    if (backend === "sherpa-onnx") {
      if (japaneseOnlyBlocked) return t("Japanese speech models require Japanese or automatic speech language. Select Japanese in Settings or switch to faster-whisper.");
      return t("ONNX Runtime on CUDA or CPU. ReazonSpeech: Japanese batch, about 615 MB. Nemotron: multilingual streaming, about 682 MB. Downloads on first load.");
    }
    if (backend === "transformers-asr") {
      return t("Multilingual, including Japanese. Qwen3-ASR or Cohere Transcribe on a CUDA GPU; CPU only when selected. Downloads 1.6 GB (Qwen 0.6B), 4.1 GB (Qwen 1.7B), 0.9 GB (Cohere Nano) or 4.3 GB (Cohere 2B) on first load.");
    }
    if (backend === "vibevoice") return t("Long-form transcription on a CUDA GPU.");
    if (backend === "openai-compatible") return t("OpenAI Audio Transcriptions API or a compatible local server.");
    return t("Fast local transcription on CPU or CUDA.");
  })();

  const languageTag = resolvedEntry?.entry.languageScope === "multilingual"
    ? t("Multilingual")
    : resolvedEntry?.entry.languageScope === "japanese_only"
      ? t("Japanese only")
      : resolvedEntry?.entry.languageScope === "server_defined"
        ? t("Cloud / API")
        : t("Not confirmed");

  const decisionConflict = settings.automaticVoiceMode && decisionConflictsWithAsr(backend, device);
  const selectedValue = pinned
    ? catalogValue(backend, pinnedId)
    : additionalModelId
      ? customModelValue({ asrBackend: backend, modelId: additionalModelId })
      : catalogValue(backend, null);

  function openAdditionalModelModal() {
    setDraftBackend(isPinnedBackend(backend) ? "faster-whisper" : backend);
    setDraftModelId("");
    setModalOpen(true);
  }

  async function saveAdditionalModel(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const modelId = draftModelId.trim();
    if (!modelId || savingCustomModel) return;
    setSavingCustomModel(true);
    const saved = await onSaveCustomModel({ asrBackend: draftBackend, modelId });
    setSavingCustomModel(false);
    if (!saved) return;
    setBackend(draftBackend);
    setAdditionalModelId(modelId);
    setModalOpen(false);
  }

  return (
    <section className="grid">
      <div className="span-2 settings-stack">
        <SettingsGroup title={t("Speech recognition model")}>
          <div className="model-picker">
          <SettingRow
            title={t("Model")}
            control={
              <select
                ref={launcherRef}
                aria-label={t("Speech recognition model")}
                value={selectedValue}
                onChange={(event) => {
                  const value = event.target.value;
                  if (value === ADDITIONAL_MODEL_VALUE) {
                    openAdditionalModelModal();
                    return;
                  }
                  const catalogMatch = selectableCatalogModels.find(
                    (entry) => catalogValue(entry.backend, entry.modelId) === value,
                  );
                  if (catalogMatch) {
                    setBackend(catalogMatch.backend);
                    setAdditionalModelId(catalogMatch.modelId ?? "");
                    return;
                  }
                  const customModel = customModels.find(
                    (entry) => customModelValue(entry) === value,
                  );
                  if (customModel) {
                    setBackend(customModel.asrBackend);
                    setAdditionalModelId(customModel.modelId);
                  }
                }}
              >
                {multilingualModels.length > 0 && (
                  <optgroup label={t("Multilingual")}>
                    {multilingualModels.map((entry) => (
                      <option
                        key={entry.id}
                        value={catalogValue(entry.backend, entry.modelId)}
                        disabled={entry.backend === "speech-cpp" && gpu?.speechCppSupported !== true}
                      >
                        {catalogOptionLabel(entry, t)}
                      </option>
                    ))}
                  </optgroup>
                )}
                {japaneseModels.length > 0 && (
                  <optgroup label={t("Japanese-specialized")}>
                    {japaneseModels.map((entry) => (
                      <option
                        key={entry.id}
                        value={catalogValue(entry.backend, entry.modelId)}
                        disabled={entry.backend === "speech-cpp" && gpu?.speechCppSupported !== true}
                      >
                        {catalogOptionLabel(entry, t)}
                      </option>
                    ))}
                  </optgroup>
                )}
                {cloudModels.length > 0 && (
                  <optgroup label={t("Cloud / API")}>
                    {cloudModels.map((entry) => (
                      <option
                        key={entry.id}
                        value={catalogValue(entry.backend, entry.modelId)}
                      >
                        {catalogOptionLabel(entry, t)}
                      </option>
                    ))}
                  </optgroup>
                )}
                {customModels.length > 0 && (
                  <optgroup label={t("Additional Models")}>
                    {customModels.map((entry) => (
                      <option key={customModelValue(entry)} value={customModelValue(entry)}>
                        {entry.modelId} ({t(modelTypeLabel(entry.asrBackend))})
                      </option>
                    ))}
                  </optgroup>
                )}
                <option value={ADDITIONAL_MODEL_VALUE}>{t("+ Additional Model...")}</option>
              </select>
            }
          />
          <div className="model-summary">
            <div className="model-summary-tags">
              <span className={`model-tag${resolvedEntry?.entry.languageScope === "japanese_only" ? " warning" : resolvedEntry?.entry.languageScope === "multilingual" ? " accent" : ""}`}>
                {languageTag}
              </span>
              {resolvedEntry && (
                <span className="model-tag">{runtimeTag(resolvedEntry.entry)}</span>
              )}
              {resolvedEntry?.entry.weightFormat && backend === "speech-cpp" && (
                <span className="model-tag">{resolvedEntry.entry.weightFormat}</span>
              )}
            </div>
            <p className={`model-summary-guidance${summaryWarning ? " warning" : ""}`}>{summaryGuidance}</p>
          </div>
          </div>
          {backend === "openai-compatible" && (
            <>
              <SettingRow
                title={t("API base URL")}
                detail={t("Use https://api.openai.com/v1 for OpenAI, or a local server such as http://127.0.0.1:8000/v1.")}
                control={
                  <input
                    value={apiBaseUrl}
                    onChange={(event) => setApiBaseUrl(event.target.value)}
                    placeholder="https://api.openai.com/v1"
                    maxLength={2048}
                  />
                }
              />
              {onSaveSettings && (
                <SettingRow
                  title={t("Cloud speech provider")}
                  detail={speechConsentSaved
                    ? `${t("Allow recordings to be sent to this endpoint:")} ${settings.apiBaseUrl}`
                    : t("Load the model to apply your selection.")}
                  detailMode="inline"
                  control={
                    <Toggle
                      label={t("Cloud speech provider")}
                      checked={speechConsentSaved && consents.includes(asrConsent)}
                      disabled={!speechConsentSaved}
                      onChange={(allowed) => changeConsent(asrConsent, allowed)}
                    />
                  }
                />
              )}
              <ApiKeySettings settings={settings} providers={["speech"]} inline />
            </>
          )}
          <div className="model-actions">
            <div className="model-load-actions"><button
              className="primary"
              onClick={() => onConfigureModel(configuration)}
              disabled={modelLoading || japaneseOnlyBlocked || decisionConflict || speechCppBlocked}
            >
              {modelLoading ? t("Loading...") : model?.state === "error" && !configurationChanged ? t("Retry") : t("Load Model")}
            </button>
            {model && <div role={model.state === "error" ? "alert" : "status"}>
              <strong>{t(model.state === "ready" ? "Ready" : model.state === "loading" ? "Model loading" : model.state === "error" ? "Model error" : "Model not loaded")}</strong>
              {model.modelId && (model.state === "ready" || model.state === "loading" || model.state === "error") && <p className="compact-note">{t(
                model.state === "ready" ? "Current model" : model.state === "loading" ? "Model being loaded" : "Model that failed to load"
              )}: {model.modelId}</p>}
              {model.state === "error" || model.state === "loading" ? <p>{translateAppMessage(language, model.detail)}</p>
                : <HelpHint label={t("ASR model")}>{[translateAppMessage(language, model.detail), t("If recording starts before loading, Local Voice automatically prepares the selected backend.")].filter(Boolean).join("\n\n")}</HelpHint>}
              {model.state === "error" && onOpenLogs && <button className="secondary" onClick={onOpenLogs}>{t("Open diagnostic logs")}</button>}
            </div>}
            </div>
            {configurationChanged && <p className="compact-note">{t("Load the model to apply your selection.")}</p>}
            {decisionConflict && <p className="settings-error" role="alert">{translateAppMessage(language, "Automatic voice mode cannot share the speech worker with this ASR runtime. Choose CPU as the speech device for ONNX Runtime models, select another ASR backend, or turn off automatic voice mode.")}</p>}
            {progress && <ModelProgressBar progress={progress} />}
          </div>
        </SettingsGroup>

        <CollapsibleSection title={t("Model details and hardware")}>
          {backend !== "openai-compatible" && !pinned && (
            <SettingRow
              title={t("Load format")}
              detail={t("The recommended setting minimizes memory usage. Use bf16 only with sufficient GPU memory.")}
              control={
                <select
                  value={quantization}
                  onChange={(event) =>
                    setQuantization(event.target.value as ModelQuantization)
                  }
                >
                  <option value="4bit">{t("Memory saving (recommended)")}</option>
                  <option value="8bit">{t("8-bit")}</option>
                  <option value="bf16">{t("bf16 / float16")}</option>
                </select>
              }
            />
          )}
          {(backend === "faster-whisper" || backend === "sherpa-onnx" || backend === "transformers-asr") && <SettingRow title={t("Speech device")} help={t(backend === "transformers-asr"
            ? "Auto and CUDA require a CUDA GPU and never fall back silently. CPU works but is much slower. The environment option preserves ASR_DEVICE."
            : "Auto retries caught CUDA failures on CPU. Explicit CUDA reports an error instead. The environment option preserves ASR_DEVICE.")}
            control={<select aria-label={t("Speech device")} value={device ?? ""} onChange={(event) => setDevice((event.target.value || null) as Settings["asrDevice"])}>
              <option value="">{t("Environment (auto by default)")}</option>
              <option value="auto">{t("Auto (CUDA with CPU fallback)")}</option>
              <option value="cpu">{t("CPU only")}</option>
              <option value="cuda">{t("CUDA only")}</option>
            </select>} />}
          {backend === "openai-compatible" && (
            <SettingRow
              title={t("API key environment variable")}
              detail={t("The secret itself is not saved. OpenAI uses OPENAI_API_KEY; an unauthenticated local server needs no value set.")}
              control={
                <input
                  value={apiKeyEnvVar}
                  onChange={(event) => setApiKeyEnvVar(event.target.value)}
                  placeholder="OPENAI_API_KEY"
                  maxLength={128}
                />
              }
            />
          )}
          <ModelDetails backend={backend} modelId={selectedModelId} model={configurationChanged ? null : model} />
          <details className="panel utility-disclosure"><summary>{t("GPU")}</summary>
            <h2>{gpu?.adapterName ?? t("Not checked")}</h2>
            {gpu && <p>{translateAppMessage(language, gpu.recommendation)}</p>}
            {gpu?.memoryTotalMb && <strong>{gpu.memoryTotalMb} MB VRAM</strong>}
            <br />
            <button className="secondary" onClick={onDiagnoseGpu}>
              {t("Run diagnostics")}
            </button>
          </details>
          <ModelCatalogOverview />
        </CollapsibleSection>
      </div>

      {modalOpen && (
        <dialog ref={modalRef} className="model-dialog" aria-labelledby="additional-model-title"
          onCancel={event => { event.preventDefault(); if (!savingCustomModel) setModalOpen(false); }}
          onMouseDown={event => { if (event.target === event.currentTarget && !savingCustomModel) setModalOpen(false); }}>
          <div
            className="modal-card"
            onMouseDown={(event) => event.stopPropagation()}
          >
            <form onSubmit={(event) => void saveAdditionalModel(event)}>
              <h2 id="additional-model-title">{t("Add an ASR model")}</h2>
              <label className="modal-field">
                <strong>{t("Model type")}</strong>
                <select
                  value={draftBackend}
                  onChange={(event) => setDraftBackend(event.target.value as AsrBackend)}
                >
                  {modelTypeOptions.map((option) => (
                    <option key={option.value} value={option.value}>
                      {t(option.label)}
                    </option>
                  ))}
                </select>
              </label>
              <label className="modal-field">
                <strong>{t("Model ID")}</strong>
                <input
                  ref={modelIdRef}
                  value={draftModelId}
                  placeholder={
                    draftBackend === "openai-compatible"
                      ? t("API model ID (for example gpt-4o-mini-transcribe)")
                      : t("Model name or Hugging Face repository ID")
                  }
                  onChange={(event) => setDraftModelId(event.target.value)}
                  maxLength={512}
                  autoFocus
                />
              </label>
              <div className="modal-actions">
                <button
                  type="button"
                  className="secondary"
                  onClick={() => setModalOpen(false)}
                  disabled={savingCustomModel}
                >
                  {t("Cancel")}
                </button>
                <button
                  type="submit"
                  className="primary"
                  disabled={savingCustomModel || !draftModelId.trim()}
                >
                  {savingCustomModel ? t("Saving...") : t("Add Model")}
                </button>
              </div>
            </form>
          </div>
        </dialog>
      )}
    </section>
  );
}
