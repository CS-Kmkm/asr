import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, test, vi } from "vitest";
import { defaultSettings } from "../api";
import * as api from "../api";
import { TeachStyle } from "../components/StyleLearning";
import { LocalServerSettings } from "../components/LocalServerSettings";
import { I18nProvider } from "../i18n";
import type { HistoryItem, LocalServerStatus } from "../types";

vi.mock("../api", async importOriginal => ({
  ...await importOriginal<typeof import("../api")>(),
  proposeStyleFromEdit: vi.fn(), setLearnedStyleRule: vi.fn(),
  getLocalServerStatus: vi.fn(), startLocalServer: vi.fn(), stopLocalServer: vi.fn(),
}));
vi.mock("../components/RecentAppPicker", () => ({ RecentAppPicker: () => null }));

beforeEach(() => {
  vi.mocked(api.getLocalServerStatus).mockResolvedValue({ state: "stopped", pid: null, readyMs: null });
  vi.mocked(api.stopLocalServer).mockResolvedValue(undefined);
});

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
  render(<I18nProvider language="en"><LocalServerSettings settings={defaultSettings} onSave={vi.fn()} recording={false} /></I18nProvider>);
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

  // Apply Qwen4-35B-A3B RTX 3060 12GB preset
  fireEvent.change(screen.getByRole("combobox", { name: "MoE / runtime preset" }), { target: { value: "qwen4-35b-3060" } });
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

  // Apply external sync-strata loopback preset
  fireEvent.change(screen.getByRole("combobox", { name: "MoE / runtime preset" }), { target: { value: "sync-strata-external" } });
  expect(onSave).toHaveBeenLastCalledWith({
    localCorrectionBaseUrl: "http://127.0.0.1:8080/v1",
    localCorrectionModel: "strata",
    localServer: expect.objectContaining({ autoStart: false }),
  });

  // Apply strata-gemma4 external loopback preset
  fireEvent.change(screen.getByRole("combobox", { name: "MoE / runtime preset" }), { target: { value: "sync-strata-gemma4" } });
  expect(onSave).toHaveBeenLastCalledWith({
    localCorrectionBaseUrl: "http://127.0.0.1:8087/v1",
    localCorrectionModel: "gemma-4-26b-a4b-it",
    localServer: expect.objectContaining({ autoStart: false, cpuMoe: false, lazyMode: false, batchSize: null, extraShards: [] }),
  });

  // Manual edit of extra shards preserves spaces and trailing newlines while typing
  onSave.mockClear();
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
  fireEvent.change(screen.getByRole("combobox", { name: "MoE / runtime preset" }), { target: { value: "gemma4-26b-3060" } });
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
});
