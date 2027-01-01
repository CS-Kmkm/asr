import { invoke } from "@tauri-apps/api/core";
import { listen, type EventCallback, type UnlistenFn } from "@tauri-apps/api/event";
import type {
  AppState,
  AudioDevice,
  GpuDiagnostics,
  StorageDiagnostics,
  WorkerHealth,
  ManagedModelCache,
  CredentialProvider,
  CredentialStatus,
  HistoryItem,
  ModelStatus,
  Settings,
  SettingsSnapshot,
  RecordingResult,
  CandidateScope, DictionaryCandidate, DictionaryEntry, EditProposal,
  DictionaryEntryInput,
  HistoryFilter,
  HistoryAudioPayload,
  HistoryRetention,
} from "./types";

const inTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
const isTestEnv = typeof process !== "undefined" && process.env?.NODE_ENV === "test";

export function listenEvent<T>(event: string, handler: EventCallback<T>): Promise<UnlistenFn> {
  if (!inTauri && !isTestEnv) return Promise.resolve(() => {});
  return listen<T>(event, handler);
}

export async function getStorageDiagnostics(): Promise<StorageDiagnostics | null> {
  if (!inTauri) return null;
  return invoke("get_storage_diagnostics");
}

export async function getWorkerHealth(): Promise<WorkerHealth | null> {
  if (!inTauri) return null;
  return invoke("get_worker_health");
}

export async function getAsrModelCacheStatus(): Promise<ManagedModelCache[]> {
  if (!inTauri) return [];
  return invoke("get_asr_model_cache_status");
}

export async function deleteAsrModelCache(modelId: string): Promise<ManagedModelCache[]> {
  if (!inTauri) throw new Error("Model files can be removed only in the desktop app.");
  return invoke("delete_asr_model_cache", { modelId });
}

export async function enrollSpeechCppVoice(
  referenceWavs: string[],
  outputGguf: string,
): Promise<string> {
  if (!inTauri) throw new Error("Speaker enrollment requires the desktop app.");
  return invoke("enroll_speech_cpp_voice", { referenceWavs, outputGguf });
}

export async function getProviderCredentials(): Promise<CredentialStatus[]> {
  if (!inTauri) return (["openai", "gemini", "speech"] as const).map((provider) => ({ provider, alias: (provider === "openai" ? browserSettings.settings.openaiApiKeyEnvVar : provider === "gemini" ? browserSettings.settings.geminiApiKeyEnvVar : browserSettings.settings.apiKeyEnvVar).trim().toUpperCase(), source: "missing", storeAvailable: false }));
  return invoke("get_provider_credentials");
}

export async function updateProviderCredential(provider: CredentialProvider, expectedAlias: string, secret: string | null): Promise<CredentialStatus> {
  if (!inTauri) throw new Error("Windows Credential Manager is unavailable.");
  return invoke("update_provider_credential", { provider, expectedAlias, secret });
}

export async function openDiagnosticsFolder(): Promise<void> {
  if (inTauri) await invoke("open_diagnostics_folder");
}

export async function setShortcutCapture(captureId: number, active: boolean): Promise<void> {
  if (inTauri) await invoke("set_shortcut_capture", { captureId, active });
}

export async function getUiPreferences(): Promise<{ settings: Pick<Settings, "uiLanguage" | "theme">; revision: number }> {
  if (!inTauri) return { settings: defaultSettings, revision: 0 };
  return invoke("get_ui_preferences");
}

export const defaultSettings: Settings = {
  holdToTalk: { dictate: false, translate: false, ask: false, edit: false },
  uiLanguage: "ja",
  theme: "system",
  interactionSounds: false,
  speechLocale: null,
  setupComplete: false,
  cloudConsents: [],
  livePreviewEnabled: null,
  livePreviewFastDecode: false,
  incrementalFinalAsr: false,
  statefulStreaming: false,
  qwenDemoStreaming: false,
  offlineOnly: false,
  learnedStyleRules: [],
  localServer: {
    executablePath: "",
    modelPath: "",
    autoStart: false,
    contextSize: 4096,
    gpuLayers: 0,
    flashAttn: null,
    cacheTypeK: null,
    cacheTypeV: null,
    cpuMoe: false,
    nCpuMoe: null,
    moeCacheMib: null,
    moeCacheFit: false,
    lazyMode: false,
    batchSize: null,
    extraShards: [],
    reasoningOff: false,
  },
  cloudLivePreviewEnabled: false,
  shortcuts: {
    dictate: ["Ctrl+Shift+Space"],
    translate: ["Ctrl+Shift+Y"],
    ask: ["Ctrl+Shift+A"],
    edit: ["Ctrl+Shift+E"],
    pasteLast: [],
  },
  translationHotkey: "Ctrl+Shift+T",
  translationInstruction: "",
  translationTargetLanguages: ["en", "ja"],
  translationTargetLanguage: "en",
  microphoneId: null,
  historyRetention: "one_month",
  deleteAudioAfterProcessing: true,
  keepFailedTakes: true,
  autoStart: false,
  clipboardRestore: true,
  automaticVoiceMode: false,
  smartDictateEdit: false,
  decisionModel: "Cloudflare/clef-flash",
  decisionQuantization: "4bit",
  liveTargetInsertion: false,
  noiseSuppression: "medium",
  inputGainPercent: 100,
  automaticGain: true,
  quietMode: true,
  modelId: null,
  modelQuantization: "4bit",
  asrBackend: "faster-whisper",
  asrDevice: null,
  speechCppCustomVocabBoost: true,
  speechCppTranscriptMode: "verbatim",
  speechCppChunkSizeMs: null,
  speechCppFocusVoicePath: null,
  apiBaseUrl: "https://api.openai.com/v1",
  apiKeyEnvVar: "OPENAI_API_KEY",
  textCorrectionEnabled: false,
  speculativeCorrection: false,
  correctionProvider: "openai",
  openaiCorrectionModel: "gpt-5.6-luna",
  openaiReasoningEffort: "none",
  openaiApiKeyEnvVar: "OPENAI_API_KEY",
  geminiCorrectionModel: "gemini-flash-lite-latest",
  geminiApiKeyEnvVar: "GEMINI_API_KEY",
  localCorrectionBaseUrl: "http://127.0.0.1:11434/v1",
  localCorrectionModel: "qwen3:8b",
  localCorrectionMaxTokens: 4096,
  correctionInstruction: "",
  correctionMode: "conservative",
  correctionRemoveFillers: true,
  correctionRemoveRepetitions: true,
  correctionResolveSelfCorrections: true,
  correctionAutoFormat: true,
  correctionImproveClarity: true,
  customModels: [],
  personalizationEnabled: false,
  personalizationLearning: false,
  globalStyleProfile: null,
  scopedStyleProfiles: [],
};

// Settings from an older backend can lack keys added later; those take their
// defaults, and quiet mode stays on unless it was explicitly turned off.
export function normalizeSettings(settings: Partial<Settings> | Settings): Settings {
  return {
    ...defaultSettings,
    ...settings,
    quietMode: typeof settings.quietMode === "boolean" ? settings.quietMode : true,
  };
}

function normalizeSnapshot(snapshot: SettingsSnapshot): SettingsSnapshot {
  return { ...snapshot, settings: normalizeSettings(snapshot.settings) };
}

export async function getAppState(): Promise<AppState> {
  if (!inTauri) {
    return { phase: "idle", stage: "idle", operation: null, operationId: null, message: null, messageCode: null, lastResult: null, updatedAt: new Date().toISOString() };
  }
  return invoke("get_app_state");
}

export async function listAudioDevices(): Promise<AudioDevice[]> {
  if (!inTauri) return [];
  return invoke("list_audio_devices");
}

export async function startMicrophoneTest(deviceId: string | null): Promise<void> {
  if (!inTauri) return;
  await invoke("start_microphone_test", { deviceId });
}

export async function stopMicrophoneTest(): Promise<void> {
  if (!inTauri) return;
  await invoke("stop_microphone_test");
}

export async function startRecording(): Promise<void> {
  if (!inTauri) return;
  return invoke("start_recording");
}

export async function startDictationTest(): Promise<number> {
  if (!inTauri) throw new Error("Setup tests require the desktop app.");
  return invoke("start_dictation_test");
}

export async function stopDictationTest(id: number): Promise<RecordingResult> {
  if (!inTauri) throw new Error("Setup tests require the desktop app.");
  return invoke("stop_dictation_test", { id });
}

export async function testInsertion(): Promise<number> {
  if (!inTauri) throw new Error("Setup tests require the desktop app.");
  return invoke("test_insertion");
}

export async function cancelSetupTest(id: number): Promise<void> {
  if (inTauri) await invoke("cancel_setup_test", { id });
}

export async function getStartupHotkeyWarning(): Promise<string[]> {
  if (!inTauri) return [];
  const warning = await invoke<string | null>("get_startup_hotkey_warning");
  return warning === null ? [] : [warning];
}

export async function startVoiceTranslation(): Promise<void> {
  if (!inTauri) return;
  return invoke("start_voice_translation");
}

export async function startAsk(): Promise<void> {
  if (!inTauri) return;
  return invoke("start_ask");
}

export async function cycleVoiceTranslationTarget(): Promise<string> {
  if (!inTauri) return defaultSettings.translationTargetLanguage;
  return invoke("cycle_voice_translation_target");
}

export async function stopRecording(): Promise<RecordingResult | null> {
  if (!inTauri) return null;
  return invoke("stop_recording");
}

export async function cancelRecording(): Promise<void> {
  if (!inTauri) return;
  return invoke("cancel_recording");
}

export async function copyFailedInsertion(operationId: number): Promise<void> {
  if (!inTauri) return;
  return invoke("copy_failed_insertion", { operationId });
}

// Outside Tauri (a browser preview) saves are kept in memory for the page.
let browserSettings: SettingsSnapshot = { settings: defaultSettings, revision: 0 };

export async function getSettings(): Promise<SettingsSnapshot> {
  if (!inTauri) return browserSettings;
  return normalizeSnapshot(await invoke<SettingsSnapshot>("get_settings"));
}

// Lists the saved shortcuts that are inactive since startup, as
// "Action (chord)" entries; an empty list means every shortcut registered.
export async function getShortcutWarning(): Promise<string[]> {
  if (!inTauri) return [];
  return invoke("get_shortcut_warning");
}

// Content-free names of stored settings fields this version replaces with
// fallback values in memory ("unreadable" for the whole row).
export async function getSettingsRepairStatus(): Promise<string[]> {
  if (!inTauri) return [];
  return invoke("get_settings_repair_status");
}

// Saves the values shown now for those fields; returns the fields still
// replaced afterwards.
export async function persistRepairedSettings(): Promise<string[]> {
  if (!inTauri) return [];
  return invoke("persist_repaired_settings");
}

// Saves only the top-level keys in `patch` over the stored settings; the
// backend keeps every other key as stored, including changes made elsewhere.
export async function updateSettings(patch: Partial<Settings>): Promise<SettingsSnapshot> {
  if (!inTauri) {
    browserSettings = {
      settings: { ...browserSettings.settings, ...patch },
      revision: browserSettings.revision + 1,
    };
    return browserSettings;
  }
  return normalizeSnapshot(await invoke<SettingsSnapshot>("update_settings", { patch }));
}

export async function listHistory(filter: HistoryFilter = "all", options: { query?: string; before?: Pick<HistoryItem, "createdAt" | "id"> | null } = {}): Promise<HistoryItem[]> {
  return (await listHistoryPage(filter, options)).items;
}

export async function listHistoryPage(filter: HistoryFilter = "all", options: { query?: string; before?: Pick<HistoryItem, "createdAt" | "id"> | null; knownIds?: number[] } = {}): Promise<{ items: HistoryItem[]; retainedIds: number[] }> {
  if (!inTauri) return { items: [], retainedIds: [] };
  return invoke("list_history", { filter, limit: 100, query: options.query ?? "", before: options.before ?? null, knownIds: options.knownIds ?? [] });
}

export async function reprocessHistoryText(id: number, action: import("./types").HistoryTextAction): Promise<RecordingResult> {
  if (!inTauri) throw new Error("Text reprocessing requires the desktop app.");
  return invoke("reprocess_history_text", { id, action });
}

export async function listRecentApps(): Promise<import("./types").RecentApp[]> {
  if (!inTauri) return [];
  return invoke("list_recent_apps");
}

export async function clearRecentApps(): Promise<void> {
  if (inTauri) await invoke("clear_recent_apps");
}

export async function deleteHistoryItem(id: number): Promise<boolean> {
  if (!inTauri) return false;
  return invoke("delete_history_item", { id });
}

export async function deleteAllHistory(): Promise<number> {
  if (!inTauri) return 0;
  return invoke("delete_all_history");
}

/** What saving a retention would delete now: History rows and retained recordings. */
export interface HistoryPurgePreview {
  historyItems: number;
  recordings: number;
}

export async function previewHistoryRetentionPurge(retention: HistoryRetention): Promise<HistoryPurgePreview> {
  // The browser preview keeps no History, so nothing would be deleted.
  if (!inTauri) return { historyItems: 0, recordings: 0 };
  return invoke("preview_history_retention_purge", { retention });
}

// The recording crosses IPC as a raw body (an ArrayBuffer). Tauri's
// postMessage fallback, used where the IPC protocol is blocked, can deliver it
// as a number array instead. History audio is always stored as WAV, so its
// name and type follow from the id.
export async function getHistoryAudio(id: number): Promise<HistoryAudioPayload> {
  if (!inTauri) throw new Error("History audio is available only in the desktop app.");
  const body = await invoke<ArrayBuffer | number[]>("get_history_audio", { id });
  return {
    bytes: Array.isArray(body) ? new Uint8Array(body).buffer : body,
    filename: `local-voice-history-${id}.wav`,
    mimeType: "audio/wav",
  };
}

export async function retryHistoryItem(id: number): Promise<RecordingResult> {
  if (!inTauri) throw new Error("History retry requires the desktop app.");
  return invoke("retry_history_item", { id });
}

export async function copyHistoryItem(id: number): Promise<void> {
  if (!inTauri) return;
  await invoke("copy_history_item", { id });
}

export async function copyToClipboard(text: string): Promise<void> {
  if (inTauri) {
    await invoke("copy_to_clipboard", { text });
    return;
  }
  await navigator.clipboard.writeText(text);
}

export type AskAnswer = { operationId: number; payload: string; kind: "generated" | "notice" };

export async function getAskAnswer(): Promise<AskAnswer | null> {
  if (!inTauri) return null;
  return invoke<AskAnswer | null>("get_ask_answer");
}

export async function dismissAskAnswer(operationId: number): Promise<boolean> {
  if (!inTauri) return false;
  return invoke<boolean>("dismiss_ask_answer", { operationId });
}

export async function getModelStatus(): Promise<ModelStatus> {
  if (!inTauri) {
    return {
      modelId: null,
      quantization: "",
      installed: false,
      state: "not_loaded",
      detail: "Choose a local ASR model during setup.",
    };
  }
  return invoke("get_model_status");
}

export async function loadModel(
  modelId: string | null,
  quantization: Settings["modelQuantization"],
): Promise<ModelStatus> {
  if (!inTauri) return getModelStatus();
  return invoke("load_model", {
    request: { modelId, quantization },
  });
}

export async function runGpuDiagnostics(): Promise<GpuDiagnostics> {
  if (!inTauri) {
    return {
      status: "unsupported",
      speechCppSupported: false,
      adapterName: null,
      driverVersion: null,
      memoryTotalMb: null,
      recommendation: "GPU diagnostics run in the Windows desktop application.",
    };
  }
  return invoke("run_gpu_diagnostics");
}

export async function getGpuDiagnostics(): Promise<GpuDiagnostics> {
  if (!inTauri) return runGpuDiagnostics();
  return invoke("get_gpu_diagnostics");
}

export async function listDictionary(query?: string, source?: "manual" | "auto" | "learned" | "all"): Promise<DictionaryEntry[]> {
  if (!inTauri) return [];
  return invoke("list_dictionary", { query: query || null, source: source === "all" ? null : source || null });
}

export async function addDictionaryEntry(entry: DictionaryEntryInput): Promise<DictionaryEntry> {
  if (!inTauri) {
    return {
      id: Date.now(),
      reading: entry.reading,
      surface: entry.surface,
      category: entry.category ?? null,
      aliases: entry.aliases ?? [],
      priority: entry.priority ?? 0,
      appScope: entry.appScope ?? null,
      source: "manual",
      createdAt: new Date().toISOString(),
      modes: entry.modes ?? [],
    };
  }
  return invoke("add_dictionary_entry", { entry });
}

export async function updateDictionaryEntry(id: number, entry: DictionaryEntryInput): Promise<DictionaryEntry> {
  if (!inTauri) return { ...(await addDictionaryEntry(entry)), id };
  return invoke("update_dictionary_entry", { id, entry });
}

export async function importDictionaryCsv(csv: string): Promise<number> {
  if (!inTauri) return 0;
  return invoke("import_dictionary_csv", { input: { csv } });
}

export async function listDictionaryCandidates(): Promise<DictionaryCandidate[]> {
  if (!inTauri) return [];
  return invoke("list_dictionary_candidates");
}

export async function confirmDictionaryCandidate(id: number, scope?: CandidateScope): Promise<DictionaryEntry> {
  if (!inTauri) throw new Error("Dictionary candidates require the desktop application.");
  return invoke("confirm_dictionary_candidate", { id, scope: scope ?? null });
}

/** Submits the user's edit of a History dictation; only the changed term pair is kept. */
export async function proposeDictionaryCandidateFromEdit(historyId: number, editedText: string): Promise<EditProposal> {
  if (!inTauri) throw new Error("Learning from edits requires the desktop application.");
  return invoke("propose_dictionary_candidate_from_edit", { historyId, editedText });
}

export async function proposeStyleFromEdit(historyId: number, editedText: string): Promise<import("./types").StylePreference[]> {
  if (!inTauri) return [];
  return invoke("propose_style_from_edit", { historyId, editedText });
}
export async function setLearnedStyleRule(rule: import("./types").LearnedStyleRule, enabled: boolean): Promise<SettingsSnapshot> {
  if (!inTauri) return browserSettings;
  return invoke("set_learned_style_rule", { rule, enabled });
}
export async function getLocalServerStatus(): Promise<import("./types").LocalServerStatus> {
  if (!inTauri) return { state: "stopped", pid: null, readyMs: null };
  return invoke("get_local_server_status");
}
export async function startLocalServer(): Promise<import("./types").LocalServerStatus> {
  if (!inTauri) throw new Error("The local server can be started only in the desktop app.");
  return invoke("start_local_server");
}
export async function stopLocalServer(): Promise<void> {
  if (!inTauri) return;
  return invoke("stop_local_server");
}
export async function probeLocalCorrectionEndpoint(baseUrl: string): Promise<import("./types").LocalEndpointProbe> {
  if (!inTauri) return { reachable: false, latencyMs: null, models: [], error: null };
  return invoke("probe_local_correction_endpoint", { baseUrl });
}

/** Deletes suggestions from edits and learned entries; returns the number of deleted rows. */
export async function deleteLearnedPersonalization(): Promise<number> {
  if (!inTauri) return 0;
  return invoke("delete_learned_personalization");
}

export async function rejectDictionaryCandidate(id: number): Promise<void> {
  if (!inTauri) return;
  await invoke("reject_dictionary_candidate", { id });
}

export async function deleteDictionaryEntry(id: number): Promise<void> {
  if (!inTauri) return;
  await invoke("delete_dictionary_entry", { id });
}
