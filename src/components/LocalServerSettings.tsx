import { useCallback, useEffect, useRef, useState } from "react";
import { getLocalServerStatus, probeLocalCorrectionEndpoint, startLocalServer, stopLocalServer } from "../api";
import { useI18n, translateAppMessage, type MessageKey } from "../i18n";
import type { LocalEndpointProbe, LocalServerCacheType, LocalServerConfig, LocalServerFlashAttn, LocalServerStatus, Settings } from "../types";
import { CommitField, validateLocalEndpoint, validateModel } from "./CommitField";
import { CollapsibleSection, HelpHint, Toggle } from "./ui";

const FLASH_ATTN_OPTIONS: LocalServerFlashAttn[] = ["auto", "on", "off"];
const CACHE_TYPE_OPTIONS: LocalServerCacheType[] = ["f16", "bf16", "q8_0", "q4_0", "q4_1", "q5_0", "q5_1"];

type LocalMode = "external" | "managed";
type PresetId = string;

interface LocalPreset {
  id: PresetId;
  label: string;
  mode: LocalMode;
  baseUrl?: string;
  model?: string;
  server: Partial<LocalServerConfig>;
}

// External presets reset llama-server-only flags so a stale managed configuration is not mistaken for the active one.
const EXTERNAL_SERVER_FLAGS: Partial<LocalServerConfig> = {
  autoStart: false,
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
};

const LOCAL_PRESETS: LocalPreset[] = [
  {
    id: "sync-strata-gemma4",
    label: "strata-gemma4 · Gemma-4-26B-A4B-it (Recommended · :8087)",
    mode: "external",
    baseUrl: "http://127.0.0.1:8087/v1",
    model: "gemma-4-26b-a4b-it",
    server: EXTERNAL_SERVER_FLAGS,
  },
  {
    id: "sync-strata-external",
    label: "sync-strata · edama-petit / external (:8080)",
    mode: "external",
    baseUrl: "http://127.0.0.1:8080/v1",
    model: "strata",
    server: EXTERNAL_SERVER_FLAGS,
  },
  {
    id: "gemma4-26b-3060",
    label: "Gemma-4-26B-A4B-it (llama-server · RTX 3060 12GB)",
    mode: "managed",
    model: "gemma-4-26b-a4b-it",
    server: {
      contextSize: 4096,
      gpuLayers: 99,
      flashAttn: "on",
      cacheTypeK: "q8_0",
      cacheTypeV: "q8_0",
      cpuMoe: false,
      nCpuMoe: 20,
      moeCacheMib: null,
      moeCacheFit: false,
      lazyMode: false,
      batchSize: 512,
      extraShards: [],
      reasoningOff: true,
    },
  },
  {
    id: "qwen4-35b-3060",
    label: "Qwen4-35B-A3B (llama-server · RTX 3060 12GB · add PLE shard)",
    mode: "managed",
    model: "Qwen4-35B-A3B",
    server: {
      contextSize: 4096,
      gpuLayers: 99,
      flashAttn: "on",
      cacheTypeK: "q8_0",
      cacheTypeV: "q8_0",
      cpuMoe: false,
      nCpuMoe: 28,
      moeCacheMib: null,
      moeCacheFit: false,
      lazyMode: true,
      batchSize: 512,
      reasoningOff: true,
    },
  },
  {
    id: "edama-petit-3060",
    label: "edama-petit-0.1-31b-a3b (llama-server · RTX 3060 12GB)",
    mode: "managed",
    model: "edama-petit-0.1-31b-a3b",
    server: {
      contextSize: 4096,
      gpuLayers: 99,
      flashAttn: "on",
      cacheTypeK: "q8_0",
      cacheTypeV: "q8_0",
      cpuMoe: true,
      nCpuMoe: null,
      moeCacheMib: 6144,
      moeCacheFit: false,
      lazyMode: false,
      batchSize: 512,
      extraShards: [],
      reasoningOff: true,
    },
  },
];

const CUSTOM_EXTERNAL = "custom-external";
const CUSTOM_MANAGED = "custom-managed";

const PRESET_SUMMARIES: Record<PresetId, MessageKey> = {
  "sync-strata-gemma4": "Connects to strata-gemma4 started separately. Prefix-state caching gives the highest correction quality at low latency.",
  "sync-strata-external": "Connects to sync-strata started separately (edama-petit or another external model).",
  [CUSTOM_EXTERNAL]: "Connects to any OpenAI-compatible server you run, such as Ollama, LM Studio, or vLLM.",
  "qwen4-35b-3060": "This app starts llama-server with your GGUF model when AI correction is needed. Add the Qwen4 PLE shard under MoE & KV cache tuning.",
};

const OFFLINE_HINTS: Record<PresetId, MessageKey> = {
  "sync-strata-gemma4": "Start strata-gemma4 with serve_gemma4.ps1, then check the connection.",
  "sync-strata-external": "Start sync-strata separately, then check the connection.",
  [CUSTOM_EXTERNAL]: "Start your local server and confirm the endpoint under Manual connection & model ID.",
};

function modeOf(presetId: PresetId): LocalMode {
  if (presetId === CUSTOM_MANAGED) return "managed";
  return LOCAL_PRESETS.find(preset => preset.id === presetId)?.mode ?? "external";
}

function normalizeServer(config: LocalServerConfig): LocalServerConfig {
  return {
    executablePath: config.executablePath,
    modelPath: config.modelPath,
    autoStart: config.autoStart,
    contextSize: config.contextSize,
    gpuLayers: config.gpuLayers,
    flashAttn: config.flashAttn ?? null,
    cacheTypeK: config.cacheTypeK ?? null,
    cacheTypeV: config.cacheTypeV ?? null,
    cpuMoe: config.cpuMoe ?? false,
    nCpuMoe: config.nCpuMoe ?? null,
    moeCacheMib: config.moeCacheMib ?? null,
    moeCacheFit: config.moeCacheFit ?? false,
    lazyMode: config.lazyMode ?? false,
    batchSize: config.batchSize ?? null,
    extraShards: config.extraShards ?? [],
    reasoningOff: config.reasoningOff ?? false,
  };
}

/** Infers the preset that describes the saved configuration; managed presets match on their llama-server flags. */
function derivePreset(settings: Settings): PresetId {
  const server = normalizeServer(settings.localServer);
  const managed = LOCAL_PRESETS.find(preset => preset.mode === "managed"
    && Object.entries(preset.server).every(([key, value]) => key === "extraShards" || server[key as keyof LocalServerConfig] === value));
  if (managed) return managed.id;
  // External presets reset these flags, so any of them marks an active or tuned llama-server configuration.
  if (isTunedManaged(server)) return CUSTOM_MANAGED;
  const baseUrl = settings.localCorrectionBaseUrl.trim().replace(/\/$/, "");
  const external = LOCAL_PRESETS.find(preset => preset.mode === "external" && preset.baseUrl === baseUrl);
  if (external) return external.id;
  return server.executablePath.trim() !== "" || server.modelPath.trim() !== "" ? CUSTOM_MANAGED : CUSTOM_EXTERNAL;
}

function isTunedManaged(server: LocalServerConfig): boolean {
  return server.autoStart || server.batchSize != null || Boolean(server.cpuMoe) || server.nCpuMoe != null || server.moeCacheMib != null
    || Boolean(server.moeCacheFit) || Boolean(server.lazyMode) || Boolean(server.reasoningOff) || (server.extraShards ?? []).length > 0;
}

/** Keeps a user-chosen mode until the saved configuration clearly describes another preset. */
function reconcilePreset(current: PresetId, settings: Settings): PresetId {
  const derived = derivePreset(settings);
  if (current === CUSTOM_EXTERNAL) {
    // Leftover llama-server paths alone do not pull a custom external setup back into managed mode mid-edit.
    if (modeOf(derived) === "external" || (derived === CUSTOM_MANAGED && !isTunedManaged(normalizeServer(settings.localServer)))) return CUSTOM_EXTERNAL;
  }
  return modeOf(derived) === "external" && modeOf(current) === "managed" ? CUSTOM_MANAGED : derived;
}

function parseOptionalInt(value: string): number | null {
  const trimmed = value.trim();
  if (!trimmed) return null;
  const parsed = Number(trimmed);
  return Number.isInteger(parsed) && parsed >= 0 ? parsed : null;
}

function parseExtraShards(text: string): string[] {
  return text.split(/\r?\n/).map(line => line.trim()).filter(Boolean);
}

function tuningSummary(server: LocalServerConfig, shardCount: number): string {
  const parts = [`ctx ${server.contextSize}`, `GPU ${server.gpuLayers}`];
  if (server.nCpuMoe != null) parts.push(`-ncmoe ${server.nCpuMoe}`);
  else if (server.cpuMoe) parts.push("--cpu-moe");
  if (server.moeCacheMib != null) parts.push(`MoE cache ${server.moeCacheMib} MiB`);
  if (server.cacheTypeK || server.cacheTypeV) parts.push(`KV ${server.cacheTypeK ?? "-"}/${server.cacheTypeV ?? "-"}`);
  if (shardCount > 0) parts.push(`+${shardCount} shard${shardCount > 1 ? "s" : ""}`);
  return parts.join(" · ");
}

export function LocalServerSettings({ settings, onSave, recording }: { settings: Settings; onSave: (patch: Partial<Settings>) => void; recording: boolean }) {
  const { language, t } = useI18n();
  const [draft, setDraft] = useState<LocalServerConfig>(() => normalizeServer(settings.localServer));
  const [shardsText, setShardsText] = useState<string>(() => (settings.localServer.extraShards ?? []).join("\n"));
  const [selected, setSelected] = useState<PresetId>(() => derivePreset(settings));
  const [status, setStatus] = useState<LocalServerStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [probeState, setProbeState] = useState<{ url: string; result: LocalEndpointProbe | null } | null>(null);
  const [checking, setChecking] = useState(false);
  const generation = useRef(0);
  const probeGeneration = useRef(0);
  const baseUrl = settings.localCorrectionBaseUrl;
  useEffect(() => {
    const normalized = normalizeServer(settings.localServer);
    setDraft(normalized);
    setShardsText((normalized.extraShards ?? []).join("\n"));
  }, [settings.localServer]);
  useEffect(() => {
    setSelected(current => reconcilePreset(current, settings));
  }, [settings.localCorrectionBaseUrl, settings.localCorrectionModel, settings.localServer]);
  useEffect(() => { let active = true; void getLocalServerStatus().then(value => { if (active) setStatus(value ?? null); }).catch(() => {}); return () => { active = false; }; }, []);
  const checkConnection = useCallback(async () => {
    const request = ++probeGeneration.current;
    setChecking(true);
    try {
      const result = await probeLocalCorrectionEndpoint(baseUrl);
      if (request === probeGeneration.current) setProbeState({ url: baseUrl, result: result ?? null });
    } catch (failure) {
      if (request === probeGeneration.current) setProbeState({ url: baseUrl, result: { reachable: false, latencyMs: null, models: [], error: String(failure) } });
    } finally {
      if (request === probeGeneration.current) setChecking(false);
    }
  }, [baseUrl]);
  useEffect(() => {
    void checkConnection();
    return () => { probeGeneration.current++; };
  }, [checkConnection]);
  const draftWithShards = { ...draft, extraShards: parseExtraShards(shardsText) };
  const unsaved = JSON.stringify(draftWithShards) !== JSON.stringify(normalizeServer(settings.localServer));
  const mode = modeOf(selected);
  async function manage(action: "start" | "stop" | "refresh") {
    const request = ++generation.current;
    setBusy(true); setError("");
    try {
      if (action === "stop") await stopLocalServer();
      const next = action === "start" ? await startLocalServer() : await getLocalServerStatus();
      if (request === generation.current) setStatus(next);
    } catch (failure) { if (request === generation.current) setError(translateAppMessage(language, String(failure)) ?? String(failure)); }
    finally {
      if (request === generation.current) {
        setBusy(false);
        if (action !== "refresh") void checkConnection();
      }
    }
  }
  function applyPreset(presetId: PresetId) {
    if (presetId === CUSTOM_MANAGED) { setSelected(presetId); return; }
    const preset = LOCAL_PRESETS.find((item) => item.id === presetId);
    if (!preset && presetId !== CUSTOM_EXTERNAL) return;
    const current = normalizeServer(settings.localServer);
    const nextServer = normalizeServer({
      ...current,
      executablePath: draft.executablePath,
      modelPath: draft.modelPath,
      ...(preset ? preset.server : EXTERNAL_SERVER_FLAGS),
    });
    setSelected(presetId);
    setDraft(nextServer);
    setShardsText((nextServer.extraShards ?? []).join("\n"));
    const patch: Partial<Settings> = {};
    if (preset || JSON.stringify(nextServer) !== JSON.stringify(current)) patch.localServer = nextServer;
    if (preset?.baseUrl) patch.localCorrectionBaseUrl = preset.baseUrl;
    if (preset?.model) patch.localCorrectionModel = preset.model;
    if (Object.keys(patch).length > 0) onSave(patch);
  }

  const summary = PRESET_SUMMARIES[selected] ?? (mode === "managed"
    ? "This app starts llama-server with your GGUF model when AI correction is needed."
    : PRESET_SUMMARIES[CUSTOM_EXTERNAL]);
  const offlineHint = OFFLINE_HINTS[selected] ?? (mode === "managed"
    ? "Set the server executable and GGUF model paths, then click Start server."
    : OFFLINE_HINTS[CUSTOM_EXTERNAL]);
  // A probe of a previous endpoint never describes the current one, so its status and models are hidden.
  const probed = probeState?.url === baseUrl;
  const probe = probed ? probeState.result : null;
  const connection = (checking || !probed) && !probe ? "checking" : probe?.reachable ? "connected" : "offline";
  const detected = probe?.reachable ? probe.models : [];
  const configuredModel = settings.localCorrectionModel;
  const probeError = probe?.error ? translateAppMessage(language, probe.error) ?? probe.error : "";

  return <section className="panel local-server local-ai-panel">
    <div className="setting-title">
      <h3 className="subsection-title">{t("Local AI setup")}</h3>
      <HelpHint label={t("Local AI setup")}>{[t("Connect to a local server you already run, or let this app start llama-server with a GGUF model. No server or model is downloaded."), t("Manage an existing llama.cpp llama-server and GGUF model on this computer. No server or model is downloaded. vLLM can be used through a separately operated OpenAI-compatible endpoint; Windows-native vLLM is not supported."), t("To use sync-strata (strata-gemma4 for gemma-4-26b-a4b-it at http://127.0.0.1:8087/v1 or strata-nemotron for edama-petit with prefix-state caching, or Qwen4-35B-A3B at http://127.0.0.1:8080/v1), start it separately, keep automatic startup off, and point the local endpoint to its loopback /v1 URL.")].join("\n\n")}</HelpHint>
    </div>

    <div className="local-preset-picker">
      <select aria-label={t("MoE / runtime preset")} value={selected} disabled={busy || recording} onChange={event => applyPreset(event.target.value)}>
        <optgroup label={t("External server (recommended)")}>
          {LOCAL_PRESETS.filter(preset => preset.mode === "external").map(preset => <option key={preset.id} value={preset.id}>{preset.label}</option>)}
          <option value={CUSTOM_EXTERNAL}>{t("Custom external server (Ollama / LM Studio / vLLM)")}</option>
        </optgroup>
        <optgroup label={t("App-managed llama-server (GGUF)")}>
          {LOCAL_PRESETS.filter(preset => preset.mode === "managed").map(preset => <option key={preset.id} value={preset.id}>{preset.label}</option>)}
          <option value={CUSTOM_MANAGED}>{t("Custom llama-server settings")}</option>
        </optgroup>
      </select>
      <p className="local-preset-summary">{t(summary)}</p>
    </div>

    <div className={`local-endpoint-card ${connection}`}>
      <div className="local-endpoint-status" aria-live="polite">
        <span className="local-endpoint-dot" aria-hidden="true" />
        <div className="local-endpoint-copy">
          <p className="local-endpoint-state">
            <strong>{connection === "checking" ? t("Checking connection...") : connection === "connected" ? t("Connected") : t("Not connected")}</strong>
            {connection === "connected" && probe?.latencyMs != null && <span className="local-endpoint-latency">{probe.latencyMs} ms</span>}
          </p>
          <code className="local-endpoint-url">{baseUrl}</code>
          {connection === "offline" && <p className="local-endpoint-hint">{t(offlineHint)}</p>}
          {connection === "offline" && probeError && <p className="local-endpoint-hint">{probeError}</p>}
        </div>
      </div>
      <button type="button" onClick={() => void checkConnection()}>{t("Check connection")}</button>
    </div>

    <div className="local-model-banner">
      {detected.length === 1 && detected[0] === configuredModel && <p>
        <span>{t("Active model")}:</span> <code>{configuredModel}</code> <span className="local-model-note">{t("(detected from server)")}</span>
      </p>}
      {detected.length === 1 && detected[0] !== configuredModel && <>
        <p><span>{t("Server reports")}:</span> <code>{detected[0]}</code> <span className="local-model-note">{t("Configured model")}: {configuredModel}</span></p>
        <button type="button" className="primary" onClick={() => onSave({ localCorrectionModel: detected[0] })}>{t("Use detected model")}</button>
      </>}
      {detected.length > 1 && <label className="local-model-select">
        <span>{t("Detected server model")}</span>
        <select aria-label={t("Detected server model")} value={configuredModel} onChange={event => { if (event.target.value !== configuredModel) onSave({ localCorrectionModel: event.target.value }); }}>
          {!detected.includes(configuredModel) && <option value={configuredModel} disabled>{`${configuredModel} (${t("Not listed by server")})`}</option>}
          {detected.map(model => <option key={model} value={model}>{model}</option>)}
        </select>
      </label>}
      {detected.length === 0 && <p><span>{t("Configured model")}:</span> <code>{configuredModel}</code></p>}
    </div>

    {mode === "managed" && <>
      <fieldset className="local-server-fields" disabled={busy || recording}>
        <div className="form-grid">
          <label className="form-field wide"><span>{t("Server executable path")}</span><input value={draft.executablePath} onChange={event => setDraft({ ...draft, executablePath: event.target.value })} /></label>
          <label className="form-field wide"><span>{t("GGUF model path")}</span><input value={draft.modelPath} onChange={event => setDraft({ ...draft, modelPath: event.target.value })} /></label>
        </div>
        <div className="form-toggle-row">
          <span>{t("Start local server when AI is needed")}</span>
          <Toggle label={t("Start local server when AI is needed")} checked={draft.autoStart} onChange={autoStart => setDraft({ ...draft, autoStart })} />
        </div>
        <CollapsibleSection title={t("MoE & KV cache tuning")} summary={tuningSummary(draft, parseExtraShards(shardsText).length)}>
          <div className="form-grid local-tuning-grid">
            <label className="form-field"><span>{t("Context size")}</span><input type="number" min={512} max={32768} value={draft.contextSize} onChange={event => setDraft({ ...draft, contextSize: Number(event.target.value) })} /></label>
            <label className="form-field"><span>{t("GPU layers")}</span><input type="number" min={0} max={999} value={draft.gpuLayers} onChange={event => setDraft({ ...draft, gpuLayers: Number(event.target.value) })} /></label>
            <label className="form-field">
              <span>{t("Flash Attention")}</span>
              <select aria-label={t("Flash Attention")} value={draft.flashAttn ?? ""} onChange={event => setDraft({ ...draft, flashAttn: (event.target.value || null) as LocalServerFlashAttn | null })}>
                <option value="">{t("Server default")}</option>
                {FLASH_ATTN_OPTIONS.map(flashMode => <option key={flashMode} value={flashMode}>{flashMode}</option>)}
              </select>
            </label>
            <label className="form-field">
              <span>{t("KV cache type (K)")}</span>
              <select aria-label={t("KV cache type (K)")} value={draft.cacheTypeK ?? ""} onChange={event => setDraft({ ...draft, cacheTypeK: (event.target.value || null) as LocalServerCacheType | null })}>
                <option value="">{t("Server default")}</option>
                {CACHE_TYPE_OPTIONS.map(cacheType => <option key={cacheType} value={cacheType}>{cacheType}</option>)}
              </select>
            </label>
            <label className="form-field">
              <span>{t("KV cache type (V)")}</span>
              <select aria-label={t("KV cache type (V)")} value={draft.cacheTypeV ?? ""} onChange={event => setDraft({ ...draft, cacheTypeV: (event.target.value || null) as LocalServerCacheType | null })}>
                <option value="">{t("Server default")}</option>
                {CACHE_TYPE_OPTIONS.map(cacheType => <option key={cacheType} value={cacheType}>{cacheType}</option>)}
              </select>
            </label>
            <label className="form-field">
              <span>{t("CPU MoE layers (-ncmoe)")}</span>
              <input type="number" min={0} max={999} placeholder={t("Server default")} value={draft.nCpuMoe ?? ""} onChange={event => setDraft({ ...draft, nCpuMoe: parseOptionalInt(event.target.value) })} />
            </label>
            <label className="form-field">
              <span>{t("MoE GPU cache (MiB)")}</span>
              <input type="number" min={0} max={1048576} placeholder={t("Server default")} value={draft.moeCacheMib ?? ""} onChange={event => setDraft({ ...draft, moeCacheMib: parseOptionalInt(event.target.value) })} />
            </label>
            <label className="form-field wide">
              <span>{t("Extra GGUF shards (Qwen4 PLE, one path per line)")}</span>
              <textarea rows={2} value={shardsText} placeholder="C:\models\Qwen4-35B-A3B-ple-Q4_0.gguf" onChange={event => setShardsText(event.target.value)} />
            </label>
          </div>
          <div className="form-toggle-row">
            <span>{t("Auto-fit MoE GPU cache (--moe-cache-fit)")}</span>
            <Toggle label={t("Auto-fit MoE GPU cache (--moe-cache-fit)")} checked={Boolean(draft.moeCacheFit)} onChange={moeCacheFit => setDraft({ ...draft, moeCacheFit })} />
          </div>
          <div className="form-toggle-row">
            <span>{t("Disable reasoning (--reasoning off)")}</span>
            <Toggle label={t("Disable reasoning (--reasoning off)")} checked={Boolean(draft.reasoningOff)} onChange={reasoningOff => setDraft({ ...draft, reasoningOff })} />
          </div>
        </CollapsibleSection>
        <div className="button-row">
          <button className="primary" disabled={!unsaved || !Number.isInteger(draft.contextSize) || !Number.isInteger(draft.gpuLayers)} onClick={() => onSave({ localServer: draftWithShards })}>{t("Save server configuration")}</button>
          <button disabled={unsaved} onClick={() => void manage("start")}>{t("Start server")}</button>
          <button onClick={() => void manage("refresh")}>{t("Refresh")}</button>
        </div>
      </fieldset>
      <div className="local-server-status">
        <button disabled={recording} onClick={() => void manage("stop")}>{t("Stop server")}</button>
        <p role="status">{status?.state === "ready" ? t("Ready") : status?.state === "starting" ? t("Starting server") : t("Server stopped")}{status?.readyMs != null ? ` · ${status.readyMs} ms` : ""}</p>
      </div>
      {error && <p className="settings-error" role="alert">{error}</p>}
    </>}

    <CollapsibleSection key={selected === CUSTOM_EXTERNAL ? CUSTOM_EXTERNAL : mode} title={t("Manual connection & model ID")} defaultOpen={selected === CUSTOM_EXTERNAL}>
      <div className="form-grid local-manual-grid">
        <label className="form-field wide">
          <span>{t("Local endpoint base URL")}</span>
          <CommitField label={t("Local endpoint base URL")} value={settings.localCorrectionBaseUrl} onCommit={(value) => onSave({ localCorrectionBaseUrl: value })} validate={validateLocalEndpoint} />
          <small>{t("Use a numeric loopback URL ending in /v1. Requests bypass proxies and redirects are rejected.")}</small>
        </label>
        <label className="form-field wide">
          <span>{t("Local correction model")}</span>
          <CommitField label={t("Local correction model")} value={settings.localCorrectionModel} onCommit={(value) => onSave({ localCorrectionModel: value })} validate={validateModel} />
          <small>{t("Optional override when the server does not list models at /v1/models. No API key is sent.")}</small>
        </label>
        <label className="form-field">
          <span>{t("Local output token limit")}</span>
          <CommitField label={t("Local output token limit")} value={String(settings.localCorrectionMaxTokens)} onCommit={(value) => onSave({ localCorrectionMaxTokens: Number(value) })} validate={(value) => Number.isInteger(Number(value)) && Number(value) >= 128 && Number(value) <= 32768 ? null : "Enter a token limit between 128 and 32768."} />
          <small>{t("Includes thinking tokens. Increase for reasoning models; supported range is 128 to 32768.")}</small>
        </label>
      </div>
    </CollapsibleSection>
  </section>;
}
