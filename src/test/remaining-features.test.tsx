import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { useState } from "react";
import { beforeEach, expect, test, vi } from "vitest";
import { defaultSettings } from "../api";
import * as api from "../api";
import { TeachStyle } from "../components/StyleLearning";
import { LocalServerSettings } from "../components/LocalServerSettings";
import { AiCorrectionSettings } from "../components/AiCorrectionSettings";
import { I18nProvider, translateAppMessage } from "../i18n";
import type { HistoryItem, LocalServerStatus, Settings } from "../types";

vi.mock("../api", async importOriginal => ({
  ...await importOriginal<typeof import("../api")>(),
  proposeStyleFromEdit: vi.fn(), setLearnedStyleRule: vi.fn(),
  getLocalServerStatus: vi.fn(), startLocalServer: vi.fn(), stopLocalServer: vi.fn(), probeLocalCorrectionEndpoint: vi.fn(),
}));
vi.mock("../components/RecentAppPicker", () => ({ RecentAppPicker: () => null }));

beforeEach(() => {
  vi.mocked(api.getLocalServerStatus).mockResolvedValue({ state: "stopped", pid: null, readyMs: null });
  vi.mocked(api.stopLocalServer).mockResolvedValue(undefined);
  vi.mocked(api.probeLocalCorrectionEndpoint).mockResolvedValue({ reachable: false, latencyMs: null, models: [], error: null });
});

const managedSettings: Settings = { ...defaultSettings, localServer: { ...defaultSettings.localServer, autoStart: true } };
const strataSettings: Settings = { ...defaultSettings, localCorrectionBaseUrl: "http://127.0.0.1:8087/v1", localCorrectionModel: "strata" };

test("edited text is submitted once and only confirmed fixed codes are persisted", async () => {
  vi.mocked(api.proposeStyleFromEdit).mockResolvedValue(["formal"]);
  const item = { id: 41, transcriptText: "記録だ。", processedText: null, appCategory: null } as HistoryItem;
  render(<I18nProvider language="en"><TeachStyle item={item} /></I18nProvider>);
  fireEvent.change(screen.getByRole("textbox", { name: "Style edit" }), { target: { value: "記録です。" } });
  expect(api.proposeStyleFromEdit).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Suggest style preferences" }));
  await screen.findByRole("button", { name: "Confirm: Prefer polite endings" });
  expect(api.setLearnedStyleRule).not.toHaveBeenCalled();
  expect(api.proposeStyleFromEdit).toHaveBeenCalledWith(41, "記録です。");
  fireEvent.click(screen.getByRole("button", { name: "Confirm: Prefer polite endings" }));
  await waitFor(() => expect(api.setLearnedStyleRule).toHaveBeenCalledWith({ preference: "formal", scope: "global", modes: ["dictate"] }, true));
});

test("stop remains available during server startup and ignores its late response", async () => {
  let finish!: (value: LocalServerStatus) => void;
  vi.mocked(api.startLocalServer).mockReturnValue(new Promise(resolve => { finish = resolve; }));
  render(<I18nProvider language="en"><LocalServerSettings settings={managedSettings} onSave={vi.fn()} recording={false} /></I18nProvider>);
  await waitFor(() => expect(api.getLocalServerStatus).toHaveBeenCalled());
  fireEvent.click(screen.getByRole("button", { name: "Start server" }));
  const stop = screen.getByRole("button", { name: "Stop server" }) as HTMLButtonElement;
  expect(stop.disabled).toBe(false);
  fireEvent.click(stop);
  await waitFor(() => expect(api.stopLocalServer).toHaveBeenCalled());
  await act(async () => { finish({ state: "ready", pid: 123, readyMs: 42 }); });
  expect(screen.getByRole("status").textContent).toBe("Server stopped");
});

test("MoE server controls and RTX 3060 / sync-strata presets save cleanly", async () => {
  const onSave = vi.fn();
  render(<I18nProvider language="en"><LocalServerSettings settings={defaultSettings} onSave={onSave} recording={false} /></I18nProvider>);
  await waitFor(() => expect(api.getLocalServerStatus).toHaveBeenCalled());
  const preset = () => screen.getByRole("combobox", { name: "MoE / runtime preset" }) as HTMLSelectElement;

  // Apply Qwen4-35B-A3B RTX 3060 12GB preset
  fireEvent.change(preset(), { target: { value: "qwen4-35b-3060" } });
  expect(onSave).toHaveBeenLastCalledWith({
    localCorrectionModel: "Qwen4-35B-A3B",
    localServer: expect.objectContaining({
      contextSize: 4096,
      gpuLayers: 99,
      flashAttn: "on",
      cacheTypeK: "q8_0",
      cacheTypeV: "q8_0",
      cpuMoe: false,
      nCpuMoe: 28,
      moeCacheFit: false,
      lazyMode: true,
      batchSize: 512,
      reasoningOff: true,
    }),
  });
  expect(preset().value).toBe("qwen4-35b-3060");

  // Manual edit of extra shards preserves spaces and trailing newlines while typing
  onSave.mockClear();
  fireEvent.click(screen.getByRole("button", { name: /MoE & KV cache tuning/ }));
  const shardsBox = screen.getByRole("textbox", { name: /Extra GGUF shards/ }) as HTMLTextAreaElement;
  fireEvent.change(shardsBox, { target: { value: "C:\\Program Files\\models\\ple.gguf \n" } });
  expect(shardsBox.value).toBe("C:\\Program Files\\models\\ple.gguf \n");
  fireEvent.click(screen.getByRole("button", { name: "Save server configuration" }));
  expect(onSave).toHaveBeenCalledWith({
    localServer: expect.objectContaining({
      extraShards: ["C:\\Program Files\\models\\ple.gguf"],
    }),
  });

  // Switching to a non-Qwen4 preset clears stale extraShards
  fireEvent.change(preset(), { target: { value: "gemma4-26b-3060" } });
  expect(onSave).toHaveBeenLastCalledWith({
    localCorrectionModel: "gemma-4-26b-a4b-it",
    localServer: expect.objectContaining({
      extraShards: [],
      cpuMoe: false,
      nCpuMoe: 20,
      moeCacheFit: false,
      lazyMode: false,
      batchSize: 512,
      reasoningOff: true,
    }),
  });

  // Apply external sync-strata loopback preset
  fireEvent.change(preset(), { target: { value: "sync-strata-external" } });
  expect(onSave).toHaveBeenLastCalledWith({
    localCorrectionBaseUrl: "http://127.0.0.1:8080/v1",
    localCorrectionModel: "strata",
    localServer: expect.objectContaining({ autoStart: false }),
  });

  // Apply strata-gemma4 external loopback preset
  fireEvent.change(preset(), { target: { value: "sync-strata-gemma4" } });
  expect(onSave).toHaveBeenLastCalledWith({
    localCorrectionBaseUrl: "http://127.0.0.1:8087/v1",
    localCorrectionModel: "gemma-4-26b-a4b-it",
    localServer: expect.objectContaining({ autoStart: false, cpuMoe: false, lazyMode: false, batchSize: null, extraShards: [] }),
  });
  expect(preset().value).toBe("sync-strata-gemma4");
});

test("the preset selector reflects the saved strata-gemma4 endpoint", async () => {
  render(<I18nProvider language="en"><LocalServerSettings settings={strataSettings} onSave={vi.fn()} recording={false} /></I18nProvider>);
  expect((screen.getByRole("combobox", { name: "MoE / runtime preset" }) as HTMLSelectElement).value).toBe("sync-strata-gemma4");
  await waitFor(() => expect(api.probeLocalCorrectionEndpoint).toHaveBeenCalledWith("http://127.0.0.1:8087/v1"));
  expect(await screen.findByText("Not connected")).toBeTruthy();
  expect(screen.getByText(/serve_gemma4\.ps1/)).toBeTruthy();
});

test("a single detected server model can replace the configured model in one click", async () => {
  vi.mocked(api.probeLocalCorrectionEndpoint).mockResolvedValue({ reachable: true, latencyMs: 8, models: ["gemma-4-26b-a4b-it"], error: null });
  const onSave = vi.fn();
  render(<I18nProvider language="en"><LocalServerSettings settings={strataSettings} onSave={onSave} recording={false} /></I18nProvider>);
  expect(await screen.findByText("Connected")).toBeTruthy();
  expect(screen.getByText("8 ms")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Use detected model" }));
  expect(onSave).toHaveBeenCalledWith({ localCorrectionModel: "gemma-4-26b-a4b-it" });
});

test("a matching detected model is shown as active without exposing the manual model field", async () => {
  vi.mocked(api.probeLocalCorrectionEndpoint).mockResolvedValue({ reachable: true, latencyMs: 5, models: ["strata"], error: null });
  render(<I18nProvider language="en"><LocalServerSettings settings={strataSettings} onSave={vi.fn()} recording={false} /></I18nProvider>);
  expect(await screen.findByText("(detected from server)")).toBeTruthy();
  expect(screen.queryByRole("button", { name: "Use detected model" })).toBeNull();
  expect(screen.queryByRole("textbox", { name: "Local correction model" })).toBeNull();
});

test("several detected server models can be picked from a list", async () => {
  vi.mocked(api.probeLocalCorrectionEndpoint).mockResolvedValue({ reachable: true, latencyMs: 12, models: ["qwen3:8b", "gemma3:12b"], error: null });
  const onSave = vi.fn();
  render(<I18nProvider language="en"><LocalServerSettings settings={defaultSettings} onSave={onSave} recording={false} /></I18nProvider>);
  const picker = await screen.findByRole("combobox", { name: "Detected server model" }) as HTMLSelectElement;
  expect(picker.value).toBe("qwen3:8b");
  fireEvent.change(picker, { target: { value: "gemma3:12b" } });
  expect(onSave).toHaveBeenCalledWith({ localCorrectionModel: "gemma3:12b" });
});

test("external mode hides llama-server fields until a llama-server preset is selected", async () => {
  render(<I18nProvider language="en"><LocalServerSettings settings={strataSettings} onSave={vi.fn()} recording={false} /></I18nProvider>);
  await waitFor(() => expect(api.probeLocalCorrectionEndpoint).toHaveBeenCalled());
  expect(screen.queryByRole("textbox", { name: "Server executable path" })).toBeNull();
  expect(screen.queryByRole("textbox", { name: "GGUF model path" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Start server" })).toBeNull();
  fireEvent.change(screen.getByRole("combobox", { name: "MoE / runtime preset" }), { target: { value: "gemma4-26b-3060" } });
  expect(screen.getByRole("textbox", { name: "Server executable path" })).toBeTruthy();
  expect(screen.getByRole("textbox", { name: "GGUF model path" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "Start server" })).toBeTruthy();
  expect(screen.getByRole("button", { name: /MoE & KV cache tuning/ }).getAttribute("aria-expanded")).toBe("false");
});

test("changing the endpoint hides the previous endpoint's status and models while the new probe runs", async () => {
  vi.mocked(api.probeLocalCorrectionEndpoint).mockImplementation(url => url === "http://127.0.0.1:8087/v1"
    ? Promise.resolve({ reachable: true, latencyMs: 8, models: ["gemma-4-26b-a4b-it"], error: null })
    : new Promise(() => {}));
  const view = render(<I18nProvider language="en"><LocalServerSettings settings={strataSettings} onSave={vi.fn()} recording={false} /></I18nProvider>);
  expect(await screen.findByText("Connected")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Use detected model" })).toBeTruthy();
  view.rerender(<I18nProvider language="en"><LocalServerSettings settings={{ ...strataSettings, localCorrectionBaseUrl: "http://127.0.0.1:8080/v1" }} onSave={vi.fn()} recording={false} /></I18nProvider>);
  expect(screen.getByText("Checking connection...")).toBeTruthy();
  expect(screen.queryByText("Connected")).toBeNull();
  expect(screen.queryByText("8 ms")).toBeNull();
  expect(screen.queryByRole("button", { name: "Use detected model" })).toBeNull();
  expect(screen.queryByText("gemma-4-26b-a4b-it")).toBeNull();
  await waitFor(() => expect(api.probeLocalCorrectionEndpoint).toHaveBeenCalledWith("http://127.0.0.1:8080/v1"));
  expect(screen.getByText("Checking connection...")).toBeTruthy();
});

test("customized llama-server settings mount in managed mode even on an external preset URL", () => {
  const variants: Partial<Settings["localServer"]>[] = [{ nCpuMoe: 18 }, { batchSize: 512 }];
  for (const server of variants) {
    const settings: Settings = { ...strataSettings, localServer: { ...defaultSettings.localServer, autoStart: false, ...server } };
    const view = render(<I18nProvider language="en"><LocalServerSettings settings={settings} onSave={vi.fn()} recording={false} /></I18nProvider>);
    expect((screen.getByRole("combobox", { name: "MoE / runtime preset" }) as HTMLSelectElement).value).toBe("custom-managed");
    expect(screen.getByRole("textbox", { name: "Server executable path" })).toBeTruthy();
    expect(screen.getByRole("textbox", { name: "GGUF model path" })).toBeTruthy();
    expect(screen.getByRole("button", { name: "Start server" })).toBeTruthy();
    view.unmount();
  }
  const withPaths: Settings = { ...defaultSettings, localServer: { ...defaultSettings.localServer, autoStart: false, executablePath: "C:\\llama\\llama-server.exe", modelPath: "C:\\models\\model.gguf" } };
  render(<I18nProvider language="en"><LocalServerSettings settings={withPaths} onSave={vi.fn()} recording={false} /></I18nProvider>);
  expect((screen.getByRole("combobox", { name: "MoE / runtime preset" }) as HTMLSelectElement).value).toBe("custom-managed");
});

test("custom external server stays selected with its manual section open after saving a model ID", async () => {
  function Harness() {
    const [settings, setSettings] = useState<Settings>(strataSettings);
    return <I18nProvider language="en"><LocalServerSettings settings={settings} onSave={patch => setSettings(current => ({ ...current, ...patch }))} recording={false} /></I18nProvider>;
  }
  render(<Harness />);
  const preset = () => screen.getByRole("combobox", { name: "MoE / runtime preset" }) as HTMLSelectElement;
  fireEvent.change(preset(), { target: { value: "custom-external" } });
  const model = screen.getByRole("textbox", { name: "Local correction model" });
  fireEvent.change(model, { target: { value: "my-model" } });
  fireEvent.blur(model);
  await waitFor(() => expect(screen.getByText("my-model")).toBeTruthy());
  expect(preset().value).toBe("custom-external");
  expect(screen.getByRole("textbox", { name: "Local correction model" })).toBeTruthy();
});

test("the probe's invalid-URL error is translated into Japanese", () => {
  expect(translateAppMessage("ja", "Use a numeric loopback URL ending in /v1.")).toBe("末尾が /v1 の数値ループバックURLを使用してください。");
});

test("local AI correction shows the preset and connection status without opening Advanced", async () => {
  render(<I18nProvider language="en"><AiCorrectionSettings settings={{ ...strataSettings, correctionProvider: "local" }} onSave={vi.fn()} /></I18nProvider>);
  const preset = screen.getByRole("combobox", { name: "MoE / runtime preset" });
  expect(preset.closest("[hidden]")).toBeNull();
  expect(await screen.findByText("Not connected")).toBeTruthy();
  expect(screen.getByRole("button", { name: "Check connection" }).closest("[hidden]")).toBeNull();
  expect(screen.getByRole("button", { name: "Advanced" }).getAttribute("aria-expanded")).toBe("false");
  expect(screen.queryByRole("textbox", { name: "Local correction model" })).toBeNull();
});
