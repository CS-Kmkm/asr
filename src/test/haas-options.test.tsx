import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, expect, test, vi } from "vitest";
import { I18nProvider } from "../i18n";
import { ModelsPage } from "../pages/ModelsPage";
import type { GpuDiagnostics, Settings } from "../types";
import * as api from "../api";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("../api", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../api")>()),
  getAsrModelCacheStatus: vi.fn(async () => []),
  getWorkerHealth: vi.fn(async () => null),
  enrollSpeechCppVoice: vi.fn(),
}));

const gpu: GpuDiagnostics = {
  status: "available",
  adapterName: "Test GPU",
  driverVersion: "1.0",
  memoryTotalMb: 8192,
  recommendation: "",
  speechCppSupported: true,
};

const options = [
  { value: "faster-whisper", label: "Whisper model" },
  { value: "speech-cpp", label: "Japanese models (Vulkan)" },
] as const;

function renderModels(
  settings: Partial<Settings>,
  language: "en" | "ja" = "en",
  onSaveSettings = vi.fn(),
) {
  return {
    onSaveSettings,
    ...render(
      <I18nProvider language={language}>
        <ModelsPage
          settings={{ ...api.defaultSettings, ...settings }}
          gpu={gpu}
          asrBackendOptions={[...options]}
          modelLoading={false}
          onConfigureModel={vi.fn()}
          onSaveCustomModel={async () => true}
          onDiagnoseGpu={vi.fn()}
          onSaveSettings={onSaveSettings}
        />
      </I18nProvider>,
    ),
  };
}

afterEach(() => {
  cleanup();
  vi.clearAllMocks();
});

test("gates Haas recognition options by backend and model version", () => {
  renderModels({ asrBackend: "faster-whisper", modelId: null });
  expect(screen.queryByText("Haas recognition options")).toBeNull();

  cleanup();
  renderModels({ asrBackend: "speech-cpp", modelId: "parakeet-tdt_ctc-0.6b-ja" });
  expect(screen.queryByText("Haas recognition options")).toBeNull();

  cleanup();
  renderModels({ asrBackend: "speech-cpp", modelId: "haas-ja-v1.0" });
  expect(screen.getByText("Haas recognition options")).toBeTruthy();
  expect(screen.getByRole("switch", { name: "Custom vocabulary boost" })).toBeTruthy();
  expect(screen.queryByRole("combobox", { name: "Transcript mode" })).toBeNull();
  expect(screen.queryByRole("combobox", { name: "Streaming chunk size" })).toBeNull();
  expect(screen.queryByRole("textbox", { name: "Focus Mode voiceprint" })).toBeNull();
  expect(screen.queryByRole("button", { name: "Enroll voiceprint" })).toBeNull();

  cleanup();
  renderModels({ asrBackend: "speech-cpp", modelId: "haas-ja-v1.5" });
  expect(screen.getByText("Haas recognition options")).toBeTruthy();
  expect(screen.getByRole("switch", { name: "Custom vocabulary boost" })).toBeTruthy();
  expect(screen.getByRole("combobox", { name: "Transcript mode" })).toBeTruthy();
  expect(screen.getByRole("combobox", { name: "Streaming chunk size" })).toBeTruthy();
  expect(screen.getByRole("textbox", { name: "Focus Mode voiceprint" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "Enroll voiceprint" })).toBeTruthy();
});

test("Haas v1.5 controls persist custom vocab, transcript mode, chunk size, and focus voice path", () => {
  const onSaveSettings = vi.fn();
  const view = renderModels(
    {
      asrBackend: "speech-cpp",
      modelId: "haas-ja-v1.5",
      speechCppCustomVocabBoost: true,
      speechCppTranscriptMode: "verbatim",
      speechCppChunkSizeMs: null,
      speechCppFocusVoicePath: null,
    },
    "en",
    onSaveSettings,
  );

  fireEvent.click(screen.getByRole("switch", { name: "Custom vocabulary boost" }));
  expect(onSaveSettings).toHaveBeenLastCalledWith({ speechCppCustomVocabBoost: false });

  fireEvent.change(screen.getByRole("combobox", { name: "Transcript mode" }), {
    target: { value: "intended" },
  });
  expect(onSaveSettings).toHaveBeenLastCalledWith({ speechCppTranscriptMode: "intended" });

  fireEvent.change(screen.getByRole("combobox", { name: "Streaming chunk size" }), {
    target: { value: "120" },
  });
  expect(onSaveSettings).toHaveBeenLastCalledWith({ speechCppChunkSizeMs: 120 });

  fireEvent.change(screen.getByRole("combobox", { name: "Streaming chunk size" }), {
    target: { value: "" },
  });
  expect(onSaveSettings).toHaveBeenLastCalledWith({ speechCppChunkSizeMs: null });

  const focusInput = screen.getByRole("textbox", { name: "Focus Mode voiceprint" });
  fireEvent.change(focusInput, { target: { value: "C:\\voices\\invalid.mp3" } });
  fireEvent.blur(focusInput);
  expect(screen.getByRole("alert").textContent).toContain(".wav or .gguf");
  expect(onSaveSettings).toHaveBeenCalledTimes(4);

  fireEvent.change(focusInput, { target: { value: "C:\\voices\\speaker.gguf" } });
  fireEvent.blur(focusInput);
  expect(onSaveSettings).toHaveBeenLastCalledWith({
    speechCppFocusVoicePath: "C:\\voices\\speaker.gguf",
  });

  view.rerender(
    <I18nProvider language="en">
      <ModelsPage
        settings={{
          ...api.defaultSettings,
          asrBackend: "speech-cpp",
          modelId: "haas-ja-v1.5",
          speechCppFocusVoicePath: "C:\\voices\\speaker.gguf",
        }}
        gpu={gpu}
        asrBackendOptions={[...options]}
        modelLoading={false}
        onConfigureModel={vi.fn()}
        onSaveCustomModel={async () => true}
        onDiagnoseGpu={vi.fn()}
        onSaveSettings={onSaveSettings}
      />
    </I18nProvider>,
  );
  fireEvent.click(screen.getByRole("button", { name: "Clear" }));
  expect(onSaveSettings).toHaveBeenLastCalledWith({ speechCppFocusVoicePath: null });
});

test("speaker enrollment invokes enroll_speech_cpp_voice and saves the enrolled voiceprint path", async () => {
  vi.mocked(api.enrollSpeechCppVoice).mockResolvedValueOnce("C:\\voices\\enrolled.gguf");
  const { onSaveSettings } = renderModels({
    asrBackend: "speech-cpp",
    modelId: "haas-ja-v1.5",
  });

  const enrollButton = screen.getByRole("button", { name: "Enroll voiceprint" }) as HTMLButtonElement;
  expect(enrollButton.disabled).toBe(true);

  fireEvent.change(screen.getByRole("textbox", { name: "Reference WAV path(s)" }), {
    target: { value: "C:\\clips\\one.wav\n\n C:\\clips\\two.wav " },
  });
  fireEvent.change(screen.getByRole("textbox", { name: "Output GGUF path" }), {
    target: { value: " C:\\voices\\enrolled.gguf " },
  });
  expect(enrollButton.disabled).toBe(false);

  await act(async () => {
    fireEvent.click(enrollButton);
  });

  expect(api.enrollSpeechCppVoice).toHaveBeenCalledWith(
    ["C:\\clips\\one.wav", "C:\\clips\\two.wav"],
    "C:\\voices\\enrolled.gguf",
  );
  expect(onSaveSettings).toHaveBeenCalledWith({
    speechCppFocusVoicePath: "C:\\voices\\enrolled.gguf",
  });
  expect(screen.getByRole("status").textContent).toContain(
    "Voiceprint enrolled and set for Focus Mode.",
  );
});

test("speaker enrollment surfaces backend errors without overwriting focus voice path", async () => {
  vi.mocked(api.enrollSpeechCppVoice).mockRejectedValueOnce(
    new Error("Haas-ja-v1.5 model is not downloaded."),
  );
  const { onSaveSettings } = renderModels({
    asrBackend: "speech-cpp",
    modelId: "haas-ja-v1.5",
  });

  fireEvent.change(screen.getByRole("textbox", { name: "Reference WAV path(s)" }), {
    target: { value: "C:\\clips\\one.wav" },
  });
  fireEvent.change(screen.getByRole("textbox", { name: "Output GGUF path" }), {
    target: { value: "C:\\voices\\enrolled.gguf" },
  });

  await act(async () => {
    fireEvent.click(screen.getByRole("button", { name: "Enroll voiceprint" }));
  });

  expect(onSaveSettings).not.toHaveBeenCalled();
  expect(screen.getByRole("alert").textContent).toContain(
    "Haas-ja-v1.5 model is not downloaded.",
  );
});

test("Haas v1.5 controls render Japanese labels when UI language is ja", () => {
  renderModels({ asrBackend: "speech-cpp", modelId: "haas-ja-v1.5" }, "ja");
  expect(screen.getByText("Haas 認識オプション")).toBeTruthy();
  expect(screen.getByRole("switch", { name: "カスタム語彙ブースト" })).toBeTruthy();
  expect(screen.getByRole("combobox", { name: "文字起こしモード" })).toBeTruthy();
  expect(screen.getByRole("combobox", { name: "ストリーミングチャンク長" })).toBeTruthy();
  expect(screen.getByRole("textbox", { name: "フォーカスモード話者プロファイル" })).toBeTruthy();
  expect(screen.getByRole("button", { name: "話者プロファイルを作成" })).toBeTruthy();
});
