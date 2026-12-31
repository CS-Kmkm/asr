import { useEffect, useRef, useState } from "react";
import { getLocalServerStatus, startLocalServer, stopLocalServer } from "../api";
import { useI18n, translateAppMessage } from "../i18n";
import type { LocalServerCacheType, LocalServerConfig, LocalServerFlashAttn, LocalServerStatus, Settings } from "../types";
import { HelpHint, Toggle } from "./ui";

const FLASH_ATTN_OPTIONS: LocalServerFlashAttn[] = ["auto", "on", "off"];
const CACHE_TYPE_OPTIONS: LocalServerCacheType[] = ["f16", "bf16", "q8_0", "q4_0", "q4_1", "q5_0", "q5_1"];

interface LocalPreset {
  id: string;
  label: string;
  baseUrl?: string;
  model?: string;
  server: Partial<LocalServerConfig>;
}

const LOCAL_MOE_PRESETS: LocalPreset[] = [
  {
    id: "edama-petit-3060",
    label: "edama-petit-0.1-31b-a3b (llama-server · RTX 3060 12GB)",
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
  {
    id: "qwen4-35b-3060",
    label: "Qwen4-35B-A3B (llama-server · RTX 3060 12GB · add PLE shard)",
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
    id: "gemma4-26b-3060",
    label: "Gemma-4-26B-A4B-it (llama-server · RTX 3060 12GB)",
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
    id: "sync-strata-external",
    label: "sync-strata (external loopback http://127.0.0.1:8080/v1)",
    baseUrl: "http://127.0.0.1:8080/v1",
    model: "strata",
    server: {
      autoStart: false,
      cpuMoe: false,
      lazyMode: false,
      batchSize: null,
      extraShards: [],
    },
  },
  {
    id: "sync-strata-gemma4",
    label: "strata-gemma4 · Gemma-4-26B-A4B-it (external loopback http://127.0.0.1:8087/v1)",
    baseUrl: "http://127.0.0.1:8087/v1",
    model: "gemma-4-26b-a4b-it",
    server: {
      autoStart: false,
      cpuMoe: false,
      lazyMode: false,
      batchSize: null,
      extraShards: [],
    },
  },
];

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

function parseOptionalInt(value: string): number | null {
  const trimmed = value.trim();
  if (!trimmed) return null;
  const parsed = Number(trimmed);
  return Number.isInteger(parsed) && parsed >= 0 ? parsed : null;
}

function parseExtraShards(text: string): string[] {
  return text.split(/\r?\n/).map(line => line.trim()).filter(Boolean);
}

export function LocalServerSettings({ settings, onSave, recording }: { settings: Settings; onSave: (patch: Partial<Settings>) => void; recording: boolean }) {
  const { language, t } = useI18n();
  const [draft, setDraft] = useState<LocalServerConfig>(() => normalizeServer(settings.localServer));
  const [shardsText, setShardsText] = useState<string>(() => (settings.localServer.extraShards ?? []).join("\n"));
  const [status, setStatus] = useState<LocalServerStatus | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const generation = useRef(0);
  useEffect(() => {
    const normalized = normalizeServer(settings.localServer);
    setDraft(normalized);
    setShardsText((normalized.extraShards ?? []).join("\n"));
  }, [settings.localServer]);
  useEffect(() => { let active = true; void getLocalServerStatus().then(value => { if (active) setStatus(value ?? null); }).catch(() => {}); return () => { active = false; }; }, []);
  const draftWithShards = { ...draft, extraShards: parseExtraShards(shardsText) };
  const unsaved = JSON.stringify(draftWithShards) !== JSON.stringify(normalizeServer(settings.localServer));
  async function manage(action: "start" | "stop" | "refresh") {
    const request = ++generation.current;
    setBusy(true); setError("");
    try {
      if (action === "stop") await stopLocalServer();
      const next = action === "start" ? await startLocalServer() : await getLocalServerStatus();
      if (request === generation.current) setStatus(next);
    } catch (failure) { if (request === generation.current) setError(translateAppMessage(language, String(failure)) ?? String(failure)); }
    finally { if (request === generation.current) setBusy(false); }
  }
  function applyPreset(presetId: string) {
    const preset = LOCAL_MOE_PRESETS.find((item) => item.id === presetId);
    if (!preset) return;
    const nextServer = normalizeServer({
      ...normalizeServer(settings.localServer),
      executablePath: draft.executablePath,
      modelPath: draft.modelPath,
      ...preset.server,
    });
    setDraft(nextServer);
    setShardsText((nextServer.extraShards ?? []).join("\n"));
    const patch: Partial<Settings> = { localServer: nextServer };
    if (preset.baseUrl) patch.localCorrectionBaseUrl = preset.baseUrl;
    if (preset.model) patch.localCorrectionModel = preset.model;
    onSave(patch);
  }
  return <section className="panel local-server">
    <div className="setting-title">
      <h3 className="subsection-title">{t("Local AI server")}</h3>
      <HelpHint label={t("Local AI server")}>{[t("Manage an existing llama.cpp llama-server and GGUF model on this computer. No server or model is downloaded. vLLM can be used through a separately operated OpenAI-compatible endpoint; Windows-native vLLM is not supported."), t("Uses the local endpoint and model name configured above. Bind to numeric loopback HTTP with /v1. GPU layers 0 uses CPU; higher values share GPU memory with speech recognition. Stop this app's server before changing its configuration."), t("To use sync-strata (strata-gemma4 for gemma-4-26b-a4b-it at http://127.0.0.1:8087/v1 or strata-nemotron for edama-petit with prefix-state caching, or Qwen4-35B-A3B at http://127.0.0.1:8080/v1), start it separately, keep automatic startup off, and point the local endpoint to its loopback /v1 URL.")].join("\n\n")}</HelpHint>
    </div>
    <fieldset className="local-server-fields" disabled={busy || recording}>
      <div className="form-grid">
        <label className="form-field wide">
          <span>{t("MoE / runtime preset")}</span>
          <select aria-label={t("MoE / runtime preset")} value="" onChange={event => applyPreset(event.target.value)}>
            <option value="">{t("Apply a preset")}</option>
            {LOCAL_MOE_PRESETS.map(preset => <option key={preset.id} value={preset.id}>{preset.label}</option>)}
          </select>
        </label>
        <label className="form-field wide"><span>{t("Server executable path")}</span><input value={draft.executablePath} onChange={event => setDraft({ ...draft, executablePath: event.target.value })} /></label>
        <label className="form-field wide"><span>{t("GGUF model path")}</span><input value={draft.modelPath} onChange={event => setDraft({ ...draft, modelPath: event.target.value })} /></label>
        <label className="form-field"><span>{t("Context size")}</span><input type="number" min={512} max={32768} value={draft.contextSize} onChange={event => setDraft({ ...draft, contextSize: Number(event.target.value) })} /></label>
        <label className="form-field"><span>{t("GPU layers")}</span><input type="number" min={0} max={999} value={draft.gpuLayers} onChange={event => setDraft({ ...draft, gpuLayers: Number(event.target.value) })} /></label>
        <label className="form-field">
          <span>{t("Flash Attention")}</span>
          <select aria-label={t("Flash Attention")} value={draft.flashAttn ?? ""} onChange={event => setDraft({ ...draft, flashAttn: (event.target.value || null) as LocalServerFlashAttn | null })}>
            <option value="">{t("Server default")}</option>
            {FLASH_ATTN_OPTIONS.map(mode => <option key={mode} value={mode}>{mode}</option>)}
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
      <div className="form-toggle-row">
        <span>{t("Start local server when AI is needed")}</span>
        <Toggle label={t("Start local server when AI is needed")} checked={draft.autoStart} onChange={autoStart => setDraft({ ...draft, autoStart })} />
      </div>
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
  </section>;
}
