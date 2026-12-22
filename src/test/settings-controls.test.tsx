import { act, fireEvent, render, renderHook, screen } from "@testing-library/react";
import { afterEach, beforeEach, expect, test, vi } from "vitest";
import { CommitField, GainSlider, StepSlider, validateEnvironmentName, validateModel } from "../components/CommitField";
import { normalizeShortcutText, ShortcutField, shortcutFromEvent } from "../components/ShortcutField";
import { AiCorrectionSettings } from "../components/AiCorrectionSettings";
import { SettingsRepairBanner } from "../components/SettingsRepairBanner";
import { SettingsPage } from "../pages/SettingsPage";
import { I18nProvider, translateAppMessage } from "../i18n";
import { defaultSettings, getSettingsRepairStatus, setShortcutCapture } from "../api";
import { useNoticeQueue } from "../hooks/useNoticeQueue";

vi.mock("@tauri-apps/api/event", () => ({ listen: vi.fn(async () => () => {}) }));
vi.mock("../api", async (original) => ({ ...await original<typeof import("../api")>(), setShortcutCapture: vi.fn(async () => {}), getSettingsRepairStatus: vi.fn(async () => []) }));
beforeEach(() => { vi.clearAllMocks(); vi.mocked(setShortcutCapture).mockResolvedValue(undefined); vi.mocked(getSettingsRepairStatus).mockResolvedValue([]); });
afterEach(() => vi.useRealTimers());

function expand(name: string | RegExp, index = 0) {
  const trigger = screen.getAllByRole("button", { name })[index];
  if (trigger.getAttribute("aria-expanded") === "false") fireEvent.click(trigger);
}

test("automatic routing requires opt-in and its controls cannot change during recording", () => {
  const save = vi.fn();
  const view = render(<I18nProvider language="en"><SettingsPage section="input" settings={defaultSettings} onSave={save} devices={[]} recording={false} /></I18nProvider>);
  expand(/^Advanced/);
  const toggle = screen.getByRole("switch", { name: "Automatic voice mode" });
  expect(toggle.getAttribute("aria-checked")).toBe("false");
  expect(screen.queryByRole("combobox", { name: "Decision model" })).toBeNull();
  fireEvent.click(toggle);
  expect(save).toHaveBeenCalledWith({ automaticVoiceMode: true });
  view.rerender(<I18nProvider language="en"><SettingsPage section="input" settings={{ ...defaultSettings, automaticVoiceMode: true }} onSave={save} devices={[]} recording={true} /></I18nProvider>);
  expect((screen.getByRole("switch", { name: "Automatic voice mode" }) as HTMLButtonElement).disabled).toBe(true);
  expect((screen.getByRole("combobox", { name: "Decision model" }) as HTMLSelectElement).disabled).toBe(true);
  expect((screen.getByRole("combobox", { name: "Decision model quantization" }) as HTMLSelectElement).disabled).toBe(true);
});

test("Smart Dictate/Edit is opt-in, fixed while recording and yields to automatic voice mode", () => {
  const save = vi.fn();
  const view = (settings: typeof defaultSettings, recording = false) => <I18nProvider language="en"><SettingsPage section="input" settings={settings} onSave={save} devices={[]} recording={recording} /></I18nProvider>;
  const app = render(view(defaultSettings));
  expand(/^Advanced/);
  const toggle = screen.getByRole("switch", { name: "Smart Dictate/Edit" });
  expect(toggle.getAttribute("aria-checked")).toBe("false");
  fireEvent.click(toggle);
  expect(save).toHaveBeenCalledWith({ smartDictateEdit: true });
  app.rerender(view({ ...defaultSettings, smartDictateEdit: true }, true));
  expect((screen.getByRole("switch", { name: "Smart Dictate/Edit" }) as HTMLButtonElement).disabled).toBe(true);
  app.rerender(view({ ...defaultSettings, smartDictateEdit: true, automaticVoiceMode: true }));
  expect((screen.getByRole("switch", { name: "Smart Dictate/Edit" }) as HTMLButtonElement).disabled).toBe(true);
  app.rerender(<I18nProvider language="ja"><SettingsPage section="input" settings={defaultSettings} onSave={save} devices={[]} recording={false} /></I18nProvider>);
  expect(screen.getByRole("switch", { name: "スマート入力/編集" })).toBeTruthy();
});

test("incremental final transcription is an opt-in for local speech backends only", () => {
  const save = vi.fn();
  const name = "Incremental final transcription (experimental)";
  const view = (settings: typeof defaultSettings) => <I18nProvider language="en"><SettingsPage section="input" settings={settings} onSave={save} devices={[]} recording={false} /></I18nProvider>;
  const app = render(view(defaultSettings));
  expand(/^Advanced/);
  const toggle = screen.getByRole("switch", { name });
  expect(toggle.getAttribute("aria-checked")).toBe("false");
  fireEvent.click(toggle);
  expect(save).toHaveBeenCalledWith({ incrementalFinalAsr: true });
  app.rerender(view({ ...defaultSettings, incrementalFinalAsr: true }));
  expect(screen.getByRole("switch", { name }).getAttribute("aria-checked")).toBe("true");
  app.rerender(view({ ...defaultSettings, asrBackend: "vibevoice" }));
  expect(screen.getByRole("switch", { name })).toBeTruthy();
  app.rerender(view({ ...defaultSettings, asrBackend: "openai-compatible", incrementalFinalAsr: true }));
  expect(screen.queryByRole("switch", { name })).toBeNull();
});

test("Quiet / whisper mode is on by default and for legacy settings, can be turned off, and is fixed while recording", () => {
  const save = vi.fn();
  const name = "Quiet / whisper mode";
  const view = (settings: typeof defaultSettings, recording = false) => <I18nProvider language="en"><SettingsPage section="input" settings={settings} onSave={save} devices={[]} recording={recording} /></I18nProvider>;
  const quiet = () => screen.getByRole("switch", { name }) as HTMLButtonElement;
  expect(defaultSettings.quietMode).toBe(true);
  const app = render(view(defaultSettings));
  expect(quiet().getAttribute("aria-checked")).toBe("true");
  expect(quiet().disabled).toBe(false);
  fireEvent.click(quiet());
  expect(save).toHaveBeenLastCalledWith({ quietMode: false });
  // Settings saved before quiet mode existed have no quietMode key.
  const legacy: Partial<typeof defaultSettings> = { ...defaultSettings };
  delete legacy.quietMode;
  app.rerender(view(legacy as typeof defaultSettings));
  expect(quiet().getAttribute("aria-checked")).toBe("true");
  app.rerender(view({ ...defaultSettings, quietMode: false }));
  expect(quiet().getAttribute("aria-checked")).toBe("false");
  fireEvent.click(quiet());
  expect(save).toHaveBeenLastCalledWith({ quietMode: true });
  app.rerender(view({ ...defaultSettings, quietMode: true }, true));
  expect(quiet().disabled).toBe(true);
  fireEvent.click(quiet());
  expect(save).toHaveBeenCalledTimes(2);
  // The existing input processing controls stay alongside it.
  expect(screen.getByRole("slider", { name: "Noise suppression" })).toBeTruthy();
  expand(/^Advanced/);
  expect(screen.getByRole("switch", { name: "Automatic gain" })).toBeTruthy();
  expect(screen.getByRole("slider", { name: "Input gain" })).toBeTruthy();
});

test("Quiet / whisper mode copy states local-only processing, unchanged Normal mode and the noisy-room caveat", () => {
  const view = (language: "en" | "ja") => <I18nProvider language={language}><SettingsPage section="input" settings={defaultSettings} onSave={vi.fn()} devices={[]} recording={false} /></I18nProvider>;
  const app = render(view("en"));
  expect(screen.getByRole("switch", { name: "Quiet / whisper mode" })).toBeTruthy();
  expect(screen.getByText("Tunes gain, noise suppression and speech detection locally for normal, quiet and whispered speech. On by default. Turn it off to return to the earlier Normal mode if a noisy room is picked up or very short words are missed.")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Help: Quiet / whisper mode" }));
  const help = screen.getByRole("tooltip").textContent;
  expect(help).toContain("if a cloud speech backend is selected, recordings accepted by this mode are sent to that provider as usual");
  expect(help).toContain("Normal mode works exactly as before");
  expect(help).toContain("breath, rustling and other faint sounds are picked up more easily");
  app.unmount();
  render(view("ja"));
  expect(screen.getByRole("switch", { name: "小声・囁きモード" })).toBeTruthy();
  expect(screen.getByText("通常の声から小声・囁き声まで、ゲイン・ノイズ抑制・発話検出をローカルで調整します。既定でオンです。騒がしい場所で雑音を拾う場合や、ごく短い発話が認識されない場合は、オフにすると従来の通常モードに戻ります。")).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "ヘルプ: 小声・囁きモード" }));
  const jaHelp = screen.getByRole("tooltip").textContent;
  expect(jaHelp).toContain("クラウド音声認識バックエンドを選択している場合、このモードで検出された録音は通常どおりその送信先へ送られます。");
  expect(jaHelp).toContain("オフのときは通常モードの動作は変わりません。");
  expect(jaHelp).toContain("騒がしい場所では背景の息づかいや衣擦れなどの小さな音を拾いやすくなる");
});

test.each([["en", "Quiet / whisper mode"], ["ja", "小声・囁きモード"]] as const)("the settings repair notice names quietMode by its %s label", async (language, label) => {
  vi.mocked(getSettingsRepairStatus).mockResolvedValue(["quietMode"]);
  const { container } = render(<I18nProvider language={language}><SettingsRepairBanner settings={defaultSettings} /></I18nProvider>);
  expect(await screen.findByText(label)).toBeTruthy();
  expect(container.textContent).not.toContain("quietMode");
});

test("hold to talk is off by default and each mode saves its own choice", () => {
  const save = vi.fn();
  render(<I18nProvider language="en"><SettingsPage settings={defaultSettings} onSave={save} devices={[]} recording={false} /></I18nProvider>);
  const dictate = screen.getByRole("switch", { name: "Dictation shortcuts: Hold to talk" });
  expect(dictate.getAttribute("aria-checked")).toBe("false");
  fireEvent.click(dictate);
  expect(save).toHaveBeenCalledWith({ holdToTalk: { dictate: true, translate: false, ask: false, edit: false } });
});

test("free text stays a draft, rejects invalid commits, and saves Enter exactly once", () => {
  const save = vi.fn();
  render(<I18nProvider language="ja"><CommitField label="Model" value="old-model" onCommit={save} validate={validateModel} /></I18nProvider>);
  const input = screen.getByRole("textbox", { name: "Model" });
  fireEvent.focus(input);
  fireEvent.change(input, { target: { value: "" } });
  expect(save).not.toHaveBeenCalled();
  fireEvent.blur(input);
  expect(screen.getByRole("alert").textContent).toContain("モデル ID");
  expect((input as HTMLInputElement).value).toBe("");
  fireEvent.focus(input);
  fireEvent.change(input, { target: { value: "new-model" } });
  fireEvent.keyDown(input, { key: "Enter" });
  expect(save.mock.calls).toEqual([["new-model"]]);
});

test("IME Enter never commits and composition finishing after blur commits its final value", () => {
  const save = vi.fn();
  render(<CommitField label="Guidance" value="" onCommit={save} />);
  const input = screen.getByRole("textbox", { name: "Guidance" });
  fireEvent.compositionStart(input);
  fireEvent.change(input, { target: { value: "にほん" } });
  fireEvent.keyDown(input, { key: "Enter", isComposing: true, keyCode: 229 });
  fireEvent.blur(input);
  expect(save).not.toHaveBeenCalled();
  fireEvent.change(input, { target: { value: "日本" } });
  fireEvent.compositionEnd(input);
  expect(save.mock.calls).toEqual([["日本"]]);
});

test("an unrelated saved snapshot cannot discard an incomplete environment-name draft", () => {
  const view = render(<CommitField label="Environment" value="OPENAI_API_KEY" onCommit={vi.fn()} validate={validateEnvironmentName} />);
  const input = screen.getByRole("textbox", { name: "Environment" });
  fireEvent.change(input, { target: { value: "INVALID-" } });
  view.rerender(<CommitField label="Environment" value="GEMINI_API_KEY" onCommit={vi.fn()} validate={validateEnvironmentName} />);
  expect((input as HTMLInputElement).value).toBe("INVALID-");
  fireEvent.blur(input);
  expect(screen.getByRole("alert")).toBeTruthy();
});

test("AI model, key variable and guidance fields never save per keystroke", () => {
  const save = vi.fn();
  render(<I18nProvider language="en"><AiCorrectionSettings settings={defaultSettings} onSave={save} /></I18nProvider>);
  expand(/^Advanced/);
  for (const [name, value, key] of [["OpenAI model", "new-model", "openaiCorrectionModel"], ["OpenAI API key environment variable", "NEW_KEY", "openaiApiKeyEnvVar"], ["Additional style and tone guidance", "New guidance", "correctionInstruction"]]) {
    const input = screen.getByRole("textbox", { name });
    save.mockClear();
    fireEvent.change(input, { target: { value } });
    expect(save).not.toHaveBeenCalled();
    fireEvent.blur(input);
    expect(save.mock.calls).toEqual([[{ [key]: value }]]);
  }
});

test("speculative correction is an opt-in whose copy states the extra request and post-stop sending", () => {
  const save = vi.fn();
  const name = "Speculative correction (experimental)";
  const view = (settings: typeof defaultSettings) => <I18nProvider language="en"><AiCorrectionSettings settings={settings} onSave={save} /></I18nProvider>;
  const app = render(view(defaultSettings));
  expand(/^Advanced/);
  const toggle = screen.getByRole("switch", { name });
  expect(toggle.getAttribute("aria-checked")).toBe("false");
  fireEvent.click(toggle);
  expect(save).toHaveBeenCalledWith({ speculativeCorrection: true });
  app.rerender(view({ ...defaultSettings, speculativeCorrection: true }));
  expect(screen.getByRole("switch", { name }).getAttribute("aria-checked")).toBe("true");
  fireEvent.click(screen.getByRole("button", { name: `Help: ${name}` }));
  expect(document.body.innerHTML).toContain("costs an extra AI request");
  expect(document.body.innerHTML).toContain("may already have been sent");
});

test("gain commits only once after dragging and once after a keyboard adjustment", () => {
  const save = vi.fn();
  render(<GainSlider label="Gain" value={100} onCommit={save} />);
  const slider = screen.getByRole("slider", { name: "Gain" });
  fireEvent.change(slider, { target: { value: "150" } });
  fireEvent.change(slider, { target: { value: "200" } });
  expect(save).not.toHaveBeenCalled();
  fireEvent.pointerUp(slider); fireEvent.blur(slider);
  expect(save.mock.calls).toEqual([[200]]);
  fireEvent.change(slider, { target: { value: "205" } }); fireEvent.keyUp(slider, { key: "ArrowRight" });
  expect(save.mock.calls).toEqual([[200], [205]]);
});

test("discrete sliders map stored values, defer commits and accept external updates", () => {
  const save = vi.fn();
  const options = [{ value: "off", label: "Off" }, { value: "low", label: "Low" }, { value: "medium", label: "Medium" }, { value: "high", label: "High" }] as const;
  const view = render(<StepSlider label="Noise" value="off" options={options} onCommit={save} />);
  const slider = screen.getByRole("slider", { name: "Noise" });
  fireEvent.change(slider, { target: { value: "1" } });
  fireEvent.change(slider, { target: { value: "3" } });
  expect(slider.getAttribute("aria-valuetext")).toBe("High");
  expect(save).not.toHaveBeenCalled();
  fireEvent.pointerUp(slider); fireEvent.blur(slider);
  expect(save.mock.calls).toEqual([["high"]]);
  fireEvent.change(slider, { target: { value: "2" } }); fireEvent.keyUp(slider, { key: "ArrowLeft" });
  expect(save.mock.calls).toEqual([["high"], ["medium"]]);
  view.rerender(<StepSlider label="Noise" value="low" options={options} onCommit={save} />);
  expect(slider).toHaveProperty("value", "1");
  expect(slider.getAttribute("aria-valuetext")).toBe("Low");
  fireEvent.blur(slider);
  expect(save).toHaveBeenCalledTimes(2);
});

test("noise and reasoning sliders preserve every existing enum value", () => {
  const save = vi.fn();
  const view = render(<I18nProvider language="en"><SettingsPage section="input" settings={defaultSettings} onSave={save} devices={[]} recording={false} /></I18nProvider>);
  const noise = screen.getByRole("slider", { name: "Noise suppression" });
  for (const [index, noiseSuppression] of ["off", "low", "medium", "high"].entries()) {
    fireEvent.change(noise, { target: { value: String(index) } }); fireEvent.pointerUp(noise);
    if (noiseSuppression !== defaultSettings.noiseSuppression || index > 0) expect(save).toHaveBeenLastCalledWith({ noiseSuppression });
  }
  view.rerender(<I18nProvider language="en"><AiCorrectionSettings settings={{ ...defaultSettings, correctionProvider: "openai" }} onSave={save} /></I18nProvider>);
  expand(/^Advanced/);
  const reasoning = screen.getByRole("slider", { name: "Reasoning effort" });
  save.mockClear();
  for (const [index, openaiReasoningEffort] of ["none", "low", "medium", "high", "xhigh", "max"].entries()) {
    fireEvent.change(reasoning, { target: { value: String(index) } }); fireEvent.keyUp(reasoning, { key: "ArrowRight" });
    if (openaiReasoningEffort !== defaultSettings.openaiReasoningEffort || index > 0) expect(save).toHaveBeenLastCalledWith({ openaiReasoningEffort });
  }
});

test("recorder normalizes physical keys and legacy aliases", async () => {
  expect(shortcutFromEvent({ code: "KeyA", ctrlKey: true, altKey: false, shiftKey: true, metaKey: false })).toBe("Ctrl+Shift+A");
  expect(normalizeShortcutText("shift+control+KeyA")).toBe("Ctrl+Shift+A");
  expect(normalizeShortcutText("Ctrl+Ctrl+A")).toBeNull();
  expect(normalizeShortcutText("unfinished")).toBeNull();
  const change = vi.fn();
  render(<I18nProvider language="en"><ShortcutField label="Test shortcut" value="Ctrl+T" onChange={change} /></I18nProvider>);
  await act(async () => { fireEvent.click(screen.getByRole("button", { name: "Record shortcut" })); });
  fireEvent.keyDown(screen.getByRole("textbox", { name: "Test shortcut" }), { key: "a", code: "KeyA", ctrlKey: true, shiftKey: true });
  expect(change.mock.calls).toEqual([["Ctrl+Shift+A"]]);
});

test("missing microphone remains selectable and settings controls have accessible names", () => {
  const refresh = vi.fn();
  render(<I18nProvider language="en"><SettingsPage settings={{ ...defaultSettings, microphoneId: "disconnected-usb" }} onSave={vi.fn()} devices={[]} recording={false} onRefreshDevices={refresh} /></I18nProvider>);
  const microphone = screen.getByRole("combobox", { name: "Microphone" }) as HTMLSelectElement;
  expect(microphone.value).toBe("disconnected-usb");
  expect(screen.getByRole("option", { name: "Unavailable device" })).toBeTruthy();
  fireEvent.click(screen.getByRole("button", { name: "Refresh microphones" }));
  expect(refresh).toHaveBeenCalledOnce();
  expand(/^Advanced/, 0);
  expect(screen.getByRole("switch", { name: "Automatic gain" })).toBeTruthy();
  expect(screen.getByRole("combobox", { name: "Language" })).toBeTruthy();
  expect(document.documentElement.lang).toBe("en");
});

test("errors survive later success; queued success expires after dismissal", () => {
  vi.useFakeTimers();
  const { result } = renderHook(() => useNoticeQueue());
  act(() => { result.current.push({ message: "failed", severity: "error" }); result.current.push({ message: "copied", severity: "success" }); });
  act(() => { vi.advanceTimersByTime(10000); });
  expect(result.current.notice?.message).toBe("failed");
  act(() => result.current.dismiss());
  expect(result.current.notice?.message).toBe("copied");
  act(() => { vi.advanceTimersByTime(4000); });
  expect(result.current.notice).toBeNull();
});

test("shortcut icon switches to cancel and releases capture without restarting", async () => {
  render(<I18nProvider language="en"><ShortcutField label="Shortcut" value="Ctrl+T" onChange={vi.fn()} /></I18nProvider>);
  const record = screen.getByRole("button", { name: "Record shortcut" });
  expect(record.textContent).toBe("");
  expect(record.title).toBe("Record shortcut");
  await act(async () => { fireEvent.click(record); });
  const cancel = screen.getByRole("button", { name: "Cancel" });
  expect(cancel.title).toBe("Cancel");
  expect(document.activeElement).toBe(screen.getByRole("textbox", { name: "Shortcut" }));
  expect(fireEvent.mouseDown(cancel)).toBe(false);
  await act(async () => { fireEvent.click(cancel); });
  expect(screen.getByRole("button", { name: "Record shortcut" })).toBeTruthy();
  expect(vi.mocked(setShortcutCapture).mock.calls.map(([, active]) => active)).toEqual([true, false]);
});

test("a recorder unmounted during activation releases the late native lease", async () => {
  let complete!: () => void;
  vi.mocked(setShortcutCapture).mockImplementationOnce(() => new Promise<void>((resolve) => { complete = resolve; }));
  const view = render(<I18nProvider language="en"><ShortcutField label="Shortcut" value="Ctrl+T" onChange={vi.fn()} /></I18nProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Record shortcut" }));
  const id = vi.mocked(setShortcutCapture).mock.calls[0][0];
  view.unmount();
  await act(async () => complete());
  expect(vi.mocked(setShortcutCapture).mock.calls).toEqual([[id, true], [id, false], [id, false]]);
});

test("grouped selects and profile guidance have distinct accessible names", () => {
  render(<I18nProvider language="en"><SettingsPage settings={{ ...defaultSettings, personalizationEnabled: true, globalStyleProfile: { formality: "formal", detail: "concise", guidance: "" } }} onSave={vi.fn()} devices={[]} recording={false} /></I18nProvider>);
  expand(/^Style and personalization/);
  for (const name of ["Current translation target", "Translation source language", "Global profile formality", "Global profile detail"]) expect(screen.getByRole("combobox", { name })).toBeTruthy();
  expect(screen.getByRole("textbox", { name: "Global profile guidance" })).toBeTruthy();
});

test("scoped profile fields show captions matching their names with Remove last in keyboard order", () => {
  const save = vi.fn();
  const settings = { ...defaultSettings, personalizationEnabled: true, scopedStyleProfiles: [{ scope: "app:code", profile: { formality: "casual" as const, detail: "concise" as const, guidance: "" } }] };
  render(<I18nProvider language="en"><SettingsPage section="writing" settings={settings} onSave={save} devices={[]} recording={false} /></I18nProvider>);
  expand(/^Style and personalization/);
  const scope = screen.getByRole("textbox", { name: "Applies to 1" });
  const row = scope.closest(".setting-row")!;
  expect([...row.querySelectorAll(".profile-field > span")].map(caption => caption.textContent)).toEqual(["Applies to", "Preset", "Formality", "Level of detail", "Guidance"]);
  expect(screen.getByRole("combobox", { name: "Level of detail 1" })).toBeTruthy();
  const focusable = [...row.querySelectorAll("input, select, button")];
  expect(focusable.at(-1)).toBe(screen.getByRole("button", { name: "Remove: app:code" }));
  fireEvent.click(focusable.at(-1)!);
  expect(save).toHaveBeenCalledExactlyOnceWith({ scopedStyleProfiles: [] });
});

test("disabled personalization collapses its editor while preserving the guidance draft", () => {
  const save = vi.fn();
  const settings = { ...defaultSettings, globalStyleProfile: { formality: "formal" as const, detail: "concise" as const, guidance: "Saved" } };
  const view = (enabled: boolean) => <I18nProvider language="en"><SettingsPage section="writing" settings={{ ...settings, personalizationEnabled: enabled }} onSave={save} devices={[]} recording={false} /></I18nProvider>;
  const app = render(view(false));
  expand(/^Style and personalization/);
  expect(screen.queryByRole("combobox", { name: "Global style preset" })).toBeNull();
  fireEvent.click(screen.getByRole("switch", { name: "Personalization" }));
  expect(save).toHaveBeenCalledExactlyOnceWith({ personalizationEnabled: true });
  app.rerender(view(true));
  fireEvent.change(screen.getByRole("textbox", { name: "Global profile guidance" }), { target: { value: "Draft" } });
  app.rerender(view(false));
  expect(screen.queryByRole("textbox", { name: "Global profile guidance" })).toBeNull();
  app.rerender(view(true));
  expect(screen.getByRole("textbox", { name: "Global profile guidance" })).toHaveProperty("value", "Draft");
  expect(save).toHaveBeenCalledTimes(1);
});

test("translation settings choose a distinct pair and swap direction atomically", () => {
  const save = vi.fn();
  const view = (settings = defaultSettings) => <I18nProvider language="en"><SettingsPage section="writing" settings={settings} onSave={save} devices={[]} recording={false} /></I18nProvider>;
  const app = render(view());
  const source = screen.getByRole("combobox", { name: "Translation source language" }) as HTMLSelectElement;
  const target = screen.getByRole("combobox", { name: "Current translation target" }) as HTMLSelectElement;
  expect(source.value).toBe("ja"); expect(target.value).toBe("en");
  expect([...source.options].some(option => option.value === "en")).toBe(false);
  expect([...target.options].some(option => option.value === "ja")).toBe(false);
  expect(screen.queryByRole("button", { name: "Add language" })).toBeNull();
  expect(save).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Swap languages" }));
  expect(save).toHaveBeenLastCalledWith({ translationTargetLanguages: ["en", "ja"], translationTargetLanguage: "ja" });
  app.rerender(view({ ...defaultSettings, translationTargetLanguage: "ja" }));
  expect(source.value).toBe("en"); expect(target.value).toBe("ja");
  fireEvent.change(source, { target: { value: "fr" } });
  expect(save).toHaveBeenLastCalledWith({ translationTargetLanguages: ["fr", "ja"], translationTargetLanguage: "ja" });
  fireEvent.change(target, { target: { value: "ko" } });
  expect(save).toHaveBeenLastCalledWith({ translationTargetLanguages: ["en", "ko"], translationTargetLanguage: "ko" });
});

test.each([{ candidates: ["ja"] }, { candidates: ["en", "ja", "fr"] }])("legacy translation candidates render without saving and normalize on interaction (%j)", ({ candidates }) => {
  const save = vi.fn();
  const target = candidates[candidates.length - 1];
  render(<I18nProvider language="en"><SettingsPage section="writing" settings={{ ...defaultSettings, translationTargetLanguages: candidates, translationTargetLanguage: target }} onSave={save} devices={[]} recording={false} /></I18nProvider>);
  const source = screen.getByRole("combobox", { name: "Translation source language" }) as HTMLSelectElement;
  expect(source.value).not.toBe(target);
  expect(save).not.toHaveBeenCalled();
  fireEvent.click(screen.getByRole("button", { name: "Swap languages" }));
  expect(save).toHaveBeenCalledExactlyOnceWith({ translationTargetLanguages: [target, source.value], translationTargetLanguage: source.value });
});

test("overlapping recorder starts keep only the latest activation when IPC completes in reverse", async () => {
  const activations: Array<{ id: number; resolve: () => void }> = [];
  vi.mocked(setShortcutCapture).mockImplementation((id, active) => active ? new Promise<void>((resolve) => activations.push({ id, resolve })) : Promise.resolve());
  const change = vi.fn();
  render(<I18nProvider language="en"><ShortcutField label="Shortcut" value="Ctrl+T" onChange={change} /></I18nProvider>);
  fireEvent.click(screen.getByRole("button", { name: "Record shortcut" }));
  fireEvent.click(screen.getByRole("button", { name: "Record shortcut" }));
  expect(activations).toHaveLength(2);
  expect(activations[1].id).toBeGreaterThan(activations[0].id);
  await act(async () => activations[1].resolve());
  await act(async () => activations[0].resolve());
  fireEvent.keyDown(screen.getByRole("textbox", { name: "Shortcut" }), { key: "a", code: "KeyA", ctrlKey: true });
  expect(change.mock.calls).toEqual([["Ctrl+A"]]);
  expect(vi.mocked(setShortcutCapture).mock.calls.at(-1)).toEqual([activations[1].id, false]);
});

test("Paste last result has no default shortcut and its row sets, clears and localizes it", () => {
  const save = vi.fn();
  const view = (settings: typeof defaultSettings, language: "en" | "ja" = "en") => <I18nProvider language={language}><SettingsPage section="shortcuts" settings={settings} onSave={save} devices={[]} recording={false} /></I18nProvider>;
  const saveShortcuts = () => fireEvent.click(screen.getByRole("button", { name: "Save shortcuts" }));
  expect(defaultSettings.shortcuts.pasteLast).toEqual([]);
  const app = render(view(defaultSettings));
  expect(screen.getByText("No shortcut")).toBeTruthy();
  expect(screen.queryByRole("textbox", { name: "Paste last result 1" })).toBeNull();

  fireEvent.click(screen.getByRole("button", { name: "Add shortcut: Paste last result" }));
  fireEvent.change(screen.getByRole("textbox", { name: "Paste last result 1" }), { target: { value: "Ctrl+Alt+P" } });
  saveShortcuts();
  expect(save).toHaveBeenLastCalledWith({ shortcuts: { ...defaultSettings.shortcuts, pasteLast: ["Ctrl+Alt+P"] }, translationHotkey: defaultSettings.translationHotkey });

  const withChord = { ...defaultSettings, shortcuts: { ...defaultSettings.shortcuts, pasteLast: ["Ctrl+Alt+P"] } };
  app.rerender(view(withChord));
  fireEvent.click(screen.getByRole("button", { name: "Remove shortcut Ctrl+Alt+P" }));
  expect(screen.getByText("No shortcut")).toBeTruthy();
  saveShortcuts();
  expect(save).toHaveBeenLastCalledWith({ shortcuts: { ...defaultSettings.shortcuts, pasteLast: [] }, translationHotkey: defaultSettings.translationHotkey });

  // A chord another action uses is refused before saving.
  save.mockClear();
  app.rerender(view(defaultSettings));
  fireEvent.click(screen.getByRole("button", { name: "Add shortcut: Paste last result" }));
  fireEvent.change(screen.getByRole("textbox", { name: "Paste last result 1" }), { target: { value: defaultSettings.shortcuts.edit[0] } });
  saveShortcuts();
  expect(save).not.toHaveBeenCalled();
  expect(screen.getAllByRole("alert").map((alert) => alert.textContent)).toContain("This shortcut conflicts with Paste last result.");

  app.unmount();
  render(view(withChord, "ja"));
  expect(screen.getAllByText("直前の結果を貼り付け").length).toBeGreaterThan(0);
  expect(screen.getByRole("button", { name: "ショートカットを追加: 直前の結果を貼り付け" })).toBeTruthy();
  expect(screen.getByRole("textbox", { name: "直前の結果を貼り付け 1" })).toHaveProperty("value", "Ctrl+Alt+P");
  expect(screen.getByText("直前の結果を、いまフォーカスしている入力欄にもう一度挿入します。ショートカットを追加するまでオフです。")).toBeTruthy();
});

test("backend Paste last result messages are localized", () => {
  expect(translateAppMessage("ja", "at most four shortcuts are allowed: Paste last result")).toBe("ショートカットは4個までです。: 直前の結果を貼り付け");
  expect(translateAppMessage("ja", "shortcuts must be unique across all actions: Speak to edit (Ctrl+Shift+E), Paste last result (Ctrl+Shift+E)")).toContain("直前の結果を貼り付け (Ctrl+Shift+E)");
  expect(translateAppMessage("ja", "No result to paste yet.")).toBe("貼り付ける結果がまだありません。");
  expect(translateAppMessage("ja", "Another operation is running. Try again when it finishes.")).toBe("別の処理を実行中です。終了してからもう一度お試しください。");
});
