export type AppPhase =
  | "idle"
  | "recording"
  | "processing"
  | "injecting"
  | "completed"
  | "error";

export interface AppState {
  phase: AppPhase;
  stage: AppStage;
  operation: "recording" | "selected_text" | "retry" | "dictation_test" | "insertion_test" | null;
  operationId: number | null;
  message: string | null;
  messageCode: string | null;
  lastResult: string | null;
  updatedAt: string;
}

export type AppStage = "idle" | "preparing_model" | "recording" | "finishing_audio" | "transcribing" | "translating" | "correcting" | "planning" | "inserting" | "updating_text" | "retrying" | "completed" | "error";

export interface AudioDevice {
  id: string;
  name: string;
  isDefault: boolean;
}

// The current live recognition text, sent only to the recording overlay.
export interface LiveSubtitle {
  text: string;
}

export interface AudioLevel {
  rms: number;
  peak: number;
}

export interface RecordingResult {
  text: string;
  insertion: string;
  durationMs: number;
  latencyMs: number;
}

export interface Settings {
  uiLanguage: UiLanguage;
  theme: Theme;
  interactionSounds: boolean;
  speechLocale: SpeechLocale | null;
  setupComplete: boolean;
  cloudConsents: string[];
  livePreviewEnabled: boolean | null;
  cloudLivePreviewEnabled: boolean;
  shortcuts: VoiceShortcuts;
  holdToTalk: Record<ShortcutMode, boolean>;
  translationHotkey: string;
  translationInstruction: string;
  translationTargetLanguages: string[];
  translationTargetLanguage: string;
  microphoneId: string | null;
  historyRetention: HistoryRetention;
  deleteAudioAfterProcessing: boolean;
  /** Keep a failed take with its audio for 24 hours for Retry, even where History or audio retention is off. */
  keepFailedTakes: boolean;
  autoStart: boolean;
  clipboardRestore: boolean;
  automaticVoiceMode: boolean;
  smartDictateEdit: boolean;
  decisionModel: string;
  decisionQuantization: string;
  liveTargetInsertion: boolean;
  noiseSuppression: NoiseSuppression;
  inputGainPercent: number;
  automaticGain: boolean;
  /** Opt-in: tune local gain, noise suppression and speech detection for quiet or whispered speech. */
  quietMode: boolean;
  modelId: string | null;
  modelQuantization: ModelQuantization;
  asrBackend: AsrBackend;
  asrDevice: "auto" | "cpu" | "cuda" | null;
  /** Enables custom vocabulary keyword boosting from user-registered dictionary entries on Haas models (speech.cpp). */
  speechCppCustomVocabBoost: boolean;
  /** speech.cpp Haas-ja-v1.5 transcript mode: "verbatim" (default) or "intended". */
  speechCppTranscriptMode: SpeechCppTranscriptMode;
  /** Optional speech.cpp Haas-ja-v1.5 streaming chunk size in ms (80..=160). */
  speechCppChunkSizeMs: number | null;
  /** Optional Focus Mode voiceprint (.gguf) or reference recording (.wav) path for speech.cpp Haas-ja-v1.5. */
  speechCppFocusVoicePath: string | null;
  apiBaseUrl: string;
  apiKeyEnvVar: string;
  textCorrectionEnabled: boolean;
  /** Dictate with AI correction: correct the last live hypothesis after stop; used only on an exact match. */
  speculativeCorrection: boolean;
  correctionProvider: CorrectionProvider;
  openaiCorrectionModel: string;
  openaiReasoningEffort: OpenAIReasoningEffort;
  openaiApiKeyEnvVar: string;
  geminiCorrectionModel: string;
  geminiApiKeyEnvVar: string;
  localCorrectionBaseUrl: string;
  localCorrectionModel: string;
  localCorrectionMaxTokens: number;
  correctionInstruction: string;
  correctionMode: CorrectionMode;
  correctionRemoveFillers: boolean;
  correctionRemoveRepetitions: boolean;
  correctionResolveSelfCorrections: boolean;
  correctionAutoFormat: boolean;
  correctionImproveClarity: boolean;
  customModels: CustomModel[];
  personalizationEnabled: boolean;
  /** Opt-in: a submitted History edit may propose a spelling suggestion. */
  personalizationLearning: boolean;
  globalStyleProfile: StyleProfile | null;
  scopedStyleProfiles: ScopedStyleProfile[];
  /** Live preview only: greedy (single-candidate) decoding on faster-whisper. */
  livePreviewFastDecode: boolean;
  /** Dictate/Translate: recognize finished ranges while recording (local speech backends only). */
  incrementalFinalAsr: boolean;
  statefulStreaming: boolean;
  qwenDemoStreaming: boolean;
  offlineOnly: boolean;
  learnedStyleRules: LearnedStyleRule[];
  localServer: LocalServerConfig;
}
export type LocalServerFlashAttn = "auto" | "on" | "off";
export type LocalServerCacheType = "f16" | "bf16" | "q8_0" | "q4_0" | "q4_1" | "q5_0" | "q5_1";
export interface LocalServerConfig {
  executablePath: string;
  modelPath: string;
  autoStart: boolean;
  contextSize: number;
  gpuLayers: number;
  flashAttn?: LocalServerFlashAttn | null;
  cacheTypeK?: LocalServerCacheType | null;
  cacheTypeV?: LocalServerCacheType | null;
  cpuMoe?: boolean;
  nCpuMoe?: number | null;
  moeCacheMib?: number | null;
  moeCacheFit?: boolean;
  lazyMode?: boolean;
  batchSize?: number | null;
  extraShards?: string[];
  reasoningOff?: boolean;
}
export interface LocalServerStatus { state: "stopped" | "starting" | "ready"; pid: number | null; readyMs: number | null; }
export interface LocalEndpointProbe {
  reachable: boolean;
  latencyMs: number | null;
  models: string[];
  error: string | null;
}
export type StylePreference = "formal" | "casual" | "bullets" | "paragraphs";
export interface LearnedStyleRule { preference: StylePreference; scope: string; modes: DictionaryMode[]; }
/**
 * Stored settings with the backend revision of the write that stored them.
 * Revisions only grow, so a newer snapshot is one with a higher revision.
 */
export interface SettingsSnapshot { settings: Settings; revision: number; }
export interface StyleProfile { formality: "formal" | "casual"; detail: "concise" | "detailed"; guidance?: string | null; }
export interface ScopedStyleProfile { scope: string; profile: StyleProfile; }
export interface RecentApp { appKey: string; category: string; }

export const uiLocaleRegistry = [
  { tag: "en", label: "English" },
  { tag: "ja", label: "Japanese" },
] as const;
export type UiLanguage = (typeof uiLocaleRegistry)[number]["tag"];
export type Theme = "system" | "light" | "dark";
export type ShortcutMode = "dictate" | "translate" | "ask" | "edit";
/** Voice mode chords (one to four each) and the optional Paste last result chords (zero to four). */
export type VoiceShortcuts = Record<ShortcutMode, string[]> & { pasteLast: string[] };
export type ShortcutAction = ShortcutMode | "pasteLast";
export const speechLocaleRegistry = [
  { tag: "ja-JP", label: "Japanese (Japan)" },
  { tag: "en-US", label: "English (United States)" },
  { tag: "en-GB", label: "English (United Kingdom)" },
  { tag: "zh-CN", label: "Chinese (Simplified)" },
  { tag: "zh-TW", label: "Chinese (Traditional)" },
  { tag: "ko-KR", label: "Korean (South Korea)" },
  { tag: "es-ES", label: "Spanish (Spain)" },
  { tag: "es-MX", label: "Spanish (Mexico)" },
  { tag: "fr-FR", label: "French (France)" },
  { tag: "fr-CA", label: "French (Canada)" },
  { tag: "de-DE", label: "German (Germany)" },
  { tag: "pt-BR", label: "Portuguese (Brazil)" },
  { tag: "pt-PT", label: "Portuguese (Portugal)" },
] as const;
export type SpeechLocale = (typeof speechLocaleRegistry)[number]["tag"];
/** Translation target codes the UI offers, with their English catalogue labels. */
export const translationLanguageRegistry = [
  { code: "en", label: "English" }, { code: "ja", label: "Japanese" }, { code: "zh", label: "Chinese" }, { code: "es", label: "Spanish" },
  { code: "fr", label: "French" }, { code: "pt", label: "Portuguese" }, { code: "de", label: "German" }, { code: "ko", label: "Korean" },
] as const;
export type HistoryRetention = "never" | "24_hours" | "one_week" | "one_month" | "three_months" | "one_year" | "forever";

export type HistoryTextAction = { kind: "correct"; profile: string | null } | { kind: "translate"; target: string };
export type HistoryFilter = "all" | "dictate" | "translate" | "edit" | "ask";

export type AsrBackend = "vibevoice" | "faster-whisper" | "openai-compatible" | "speech-cpp" | "sherpa-onnx" | "transformers-asr";
export type SpeechCppTranscriptMode = "verbatim" | "intended";
export type ModelQuantization = "4bit" | "8bit" | "bf16";
export type NoiseSuppression = "off" | "low" | "medium" | "high";
export type CorrectionProvider = "openai" | "gemini" | "local";
export type CorrectionMode = "conservative" | "intent_aware";
export type OpenAIReasoningEffort = "none" | "low" | "medium" | "high" | "xhigh" | "max";

export interface CustomModel {
  asrBackend: AsrBackend;
  modelId: string;
}

export interface HistoryItem {
  id: number;
  transcriptText: string;
  processedText: string | null;
  sourceText: string | null;
  instructionText: string | null;
  actionKind: string | null;
  searchSite: string | null;
  mode: string;
  asrProvider: string;
  llmProvider: string | null;
  targetLanguage: string | null;
  appCategory: string | null;
  durationMs: number | null;
  latencyMs: number | null;
  createdAt: string;
  hasAudio: boolean;
  retryOfId: number | null;
  insertionResult: string | null;
  insertionDetail: string | null;
  /** Set only on a failed take kept for Retry outside the History settings: when it is deleted. */
  expiresAt: string | null;
}

export interface HistoryAudioPayload {
  bytes: ArrayBuffer;
  filename: string;
  mimeType: string;
}

export interface ModelStatus {
  modelId: string | null;
  quantization: string;
  installed: boolean;
  state: "not_configured" | "not_installed" | "not_loaded" | "loading" | "ready" | "error";
  detail: string;
}

// Progress reported while the ASR worker prepares the model. Byte counts are
// absent until the download size is known, and for backends that cannot
// measure it.
export interface ModelProgress {
  stage: "setup" | "download" | "load" | "warmup" | "cpu_fallback";
  model: string | null;
  completedBytes: number | null;
  totalBytes: number | null;
}

export interface GpuDiagnostics {
  speechCppSupported?: boolean;
  status: "available" | "unavailable" | "unsupported";
  adapterName: string | null;
  driverVersion: string | null;
  memoryTotalMb: number | null;
  recommendation: string;
}

export interface StorageDiagnostics {
  databaseOk: boolean;
  schemaVersion: number;
  summaries: {
    eventType: string;
    provider: string | null;
    mode: string | null;
    appCategory: string | null;
    count: number;
    successes: number;
    timedCount: number;
    p50Ms: number | null;
    p95Ms: number | null;
  }[];
  outcomes: {
    eventType: string;
    provider: string | null;
    mode: string | null;
    appCategory: string | null;
    success: boolean;
    code: string | null;
    count: number;
  }[];
  /** Per-take spans by outcome cohort; separate from `summaries`. Fixed codes only, no take ids. */
  takes: {
    mode: string | null;
    /** Smart Dictate/Edit route (`edit`, `dictate`, `copy_only`); null when not Smart-routed. The `key_presses` span entry is a count, not milliseconds. */
    route: string | null;
    outcome: string;
    stage: string | null;
    count: number;
    spans: {
      span: string;
      timedCount: number;
      missingCount: number;
      p50Ms: number | null;
      p95Ms: number | null;
    }[];
  }[];
}

export interface WorkerHealth {
  pythonPath: string;
  pythonVersion: string;
  fasterWhisperVersion: string | null;
  ctranslate2Version: string | null;
  backend: string;
  loaded: boolean;
  device: string | null;
  computeType: string | null;
  /** Physical GPU the loaded model runs on, when the runtime reports it. */
  deviceName?: string;
  /** Runtime library and execution provider that actually ran. */
  runtime?: string;
}

export type CredentialProvider = "openai" | "gemini" | "speech";
export interface CredentialStatus {
  provider: CredentialProvider;
  alias: string;
  source: "credential_manager" | "environment" | "missing";
  storeAvailable: boolean;
}

export interface DictionaryEntry {
  id: number;
  reading: string;
  surface: string;
  category: string | null;
  aliases: string[];
  priority: number;
  appScope: string | null;
  source: "manual" | "auto" | "learned";
  createdAt: string;
  /** Modes whose AI text step uses the entry; empty or missing means every mode. */
  modes?: DictionaryMode[];
}

export type DictionaryMode = "dictate" | "edit" | "ask";
export const dictionaryModes: DictionaryMode[] = ["dictate", "edit", "ask"];

export interface CandidateScope {
  appScope: string | null;
  modes: DictionaryMode[];
}

export interface EditProposal {
  outcome: "proposed" | "no_term_change" | "already_known";
  candidate: DictionaryCandidate | null;
}

export interface DictionaryEntryInput {
  reading: string;
  surface: string;
  category?: string | null;
  aliases?: string[];
  priority?: number;
  appScope?: string | null;
  modes?: DictionaryMode[];
}

export interface DictionaryCandidate {
  id: number;
  originalSpan: string;
  preferredSpan: string;
  /** Fixed marker of the rule-based detector, not a measured probability; do not display it as one. */
  confidence: number;
  historyId: number | null;
  createdAt: string;
  /** `user_edit`: from an edit the user submitted; `correction`: from an AI correction. */
  origin?: "correction" | "user_edit";
}

/** Unvalidated, in-progress Ask generation shown only in the answer panel; `active: false` withdraws it. */
export interface AskAnswerPreview {
  operationId: number;
  text: string;
  active: boolean;
}

export interface ManagedModelCache {
  modelId: string;
  /** `present`: expected size (SHA256 is verified again at load). */
  state: "present" | "incomplete" | "missing" | "unsafe";
  sizeBytes: number | null;
  expectedBytes: number;
}
