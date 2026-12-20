import type { ReactNode } from "react";
import { CollapsibleSection, SettingRow, SettingsGroup, Toggle } from "./ui";
import { ApiKeySettings } from "./ApiKeySettings";
import { CommitField, StepSlider, validateModel, validateEnvironmentName, validateLocalEndpoint } from "./CommitField";
import { LocalServerSettings } from "./LocalServerSettings";
import type { Settings } from "../types";
import { useI18n } from "../i18n";

interface AiCorrectionSettingsProps {
  settings: Settings;
  onSave: (patch: Partial<Settings>) => void;
  recording?: boolean;
  afterCorrection?: ReactNode;
}

export function AiCorrectionSettings({ settings, onSave, recording = false, afterCorrection }: AiCorrectionSettingsProps) {
  const { t } = useI18n();
  const status = settings.textCorrectionEnabled ? t("On") : t("Off");
  const advancedActiveCount = Number(settings.correctionMode === "intent_aware") + Number(settings.speculativeCorrection);
  const consents = settings.cloudConsents ?? [];
  const changeConsent = (key: string, allowed: boolean) => onSave({
    cloudConsents: allowed
      ? [...new Set([...consents, key])]
      : consents.filter((saved) => saved !== key),
  });
  return (
    <div className="settings-stack ai-correction-panel">
      <SettingsGroup
        title={t("AI provider")}
        description={t("Used for AI text correction, translation, editing, and Ask.")}
      >
        <SettingRow
          title={t("Provider")}
          control={
            <select
              value={settings.correctionProvider}
              onChange={(event) =>
                onSave({
                  correctionProvider: event.target.value as Settings["correctionProvider"],
                })
              }
            >
              <option value="openai">OpenAI</option>
              <option value="gemini">Google Gemini</option>
              <option value="local">{t("Local (OpenAI-compatible)")}</option>
            </select>
          }
        />

        {settings.correctionProvider === "openai" && (
          <SettingRow
            title={t("OpenAI model")}
            detail={t("Model ID used through the OpenAI Responses API.")}
            control={
              <CommitField label={t("OpenAI model")} value={settings.openaiCorrectionModel} onCommit={(value) => onSave({ openaiCorrectionModel: value })} validate={validateModel} />
            }
          />
        )}
        {settings.correctionProvider === "gemini" && (
          <SettingRow
            title={t("Gemini model")}
            detail={t("Model ID used through the Gemini Interactions API.")}
            control={
              <CommitField label={t("Gemini model")} value={settings.geminiCorrectionModel} onCommit={(value) => onSave({ geminiCorrectionModel: value })} validate={validateModel} />
            }
          />
        )}
        {settings.correctionProvider === "local" && (
          <SettingRow
            title={t("Local correction model")}
            detail={t("Model ID exposed by the local OpenAI-compatible Chat Completions server. No API key is sent.")}
            control={
              <CommitField label={t("Local correction model")} value={settings.localCorrectionModel} onCommit={(value) => onSave({ localCorrectionModel: value })} validate={validateModel} />
            }
          />
        )}
        {(settings.correctionProvider === "openai" || settings.correctionProvider === "gemini") && (
          <>
            <SettingRow
              title={t("Cloud provider consent")}
              detail={t("Allow text to be sent to this provider.")}
              detailMode="inline"
              control={
                <Toggle
                  label={`${settings.correctionProvider === "openai" ? "OpenAI" : "Gemini"}: ${t("Cloud provider consent")}`}
                  checked={consents.includes(settings.correctionProvider)}
                  onChange={(allowed) => changeConsent(settings.correctionProvider, allowed)}
                />
              }
            />
            <ApiKeySettings settings={settings} providers={[settings.correctionProvider]} inline />
          </>
        )}
      </SettingsGroup>

      <SettingsGroup title={t("AI text correction")}>
        <SettingRow
          title={t("AI text correction")}
          help={[settings.textCorrectionEnabled
            ? t("AI correction is applied before text is inserted. If the API fails, the original transcript is used.")
            : t("AI correction requests are disabled for Dictation. Translate, Speak to edit, and Ask still use the selected provider when invoked."),
            t("Dictation sends text only when AI correction is on; Translate, Edit, and Ask always send their text (and any selection) to the selected provider. Audio is only sent if a cloud speech backend is selected.")].join("\n\n")}
          control={
            <div className="ai-correction-master">
              <span className={`ai-correction-status ${settings.textCorrectionEnabled ? "on" : ""}`}>
                {status}
              </span>
              <Toggle
                checked={settings.textCorrectionEnabled}
                onChange={(value) => onSave({ textCorrectionEnabled: value })}
                label={`${settings.textCorrectionEnabled ? t("Disable") : t("Enable")} ${t("AI text correction")}`}
              />
            </div>
          }
        />

        <div className={`correction-options${settings.textCorrectionEnabled ? "" : " is-inactive"}`}>
          <div className="correction-options-heading">
            <strong>{t("Automatic editing")}</strong>
          </div>
          <div className="toggle-grid">
            <SettingRow
              title={t("Remove filler words")}
              detail={t("Remove empty hesitations such as ‘えーと’, ‘あのー’, ‘um’, and ‘uh’, while preserving meaningful hesitation or emphasis.")}
              control={
                <Toggle label={t("Remove filler words")}
                  checked={settings.correctionRemoveFillers}
                  onChange={(value) => onSave({ correctionRemoveFillers: value })}
                />
              }
            />
            <SettingRow
              title={t("Remove accidental repetition")}
              detail={t("Collapse unintended repeated words and false starts, while retaining deliberate rhetorical repetition.")}
              control={
                <Toggle label={t("Remove accidental repetition")}
                  checked={settings.correctionRemoveRepetitions}
                  onChange={(value) => onSave({ correctionRemoveRepetitions: value })}
                />
              }
            />
            <SettingRow
              title={t("Apply spoken self-corrections")}
              detail={t("For phrases such as ‘Tuesday—actually, Wednesday’, keep the speaker’s final intended revision.")}
              control={
                <Toggle label={t("Apply spoken self-corrections")}
                  checked={settings.correctionResolveSelfCorrections}
                  onChange={(value) => onSave({ correctionResolveSelfCorrections: value })}
                />
              }
            />
            <SettingRow
              title={t("Automatic formatting")}
              detail={t("Turn spoken lists, steps, action items, and key points into paragraphs, bullets, or numbered lists when appropriate.")}
              control={
                <Toggle label={t("Automatic formatting")}
                  checked={settings.correctionAutoFormat}
                  onChange={(value) => onSave({ correctionAutoFormat: value })}
                />
              }
            />
            <SettingRow
              title={t("Improve clarity")}
              detail={t("Lightly repair spontaneous-speech grammar and unclear phrasing without changing meaning, tone, or formality.")}
              control={
                <Toggle label={t("Improve clarity")}
                  checked={settings.correctionImproveClarity}
                  onChange={(value) => onSave({ correctionImproveClarity: value })}
                />
              }
            />
          </div>

          <SettingRow
            title={t("Additional style and tone guidance")}
            detail={t("Customize the editing style. Safety constraints, enabled operations, and dictionary spellings are applied automatically.")}
            control={
              <CommitField
                label={t("Additional style and tone guidance")}
                multiline
                maxLength={500}
                value={settings.correctionInstruction}
                placeholder={t("For example: Keep my tone concise and friendly.")}
                onCommit={(value) => onSave({ correctionInstruction: value })}
              />
            }
          />
        </div>
      </SettingsGroup>

      {afterCorrection}

      <CollapsibleSection
        title={t("Advanced")}
        badge={advancedActiveCount > 0 ? String(advancedActiveCount) : undefined}
      >
        <SettingRow
          title={t("Correction mode")}
          detail={settings.correctionMode === "intent_aware"
            ? t("Intent-aware: limited checks; names are unchecked. Failed checks keep the original.")
            : t("Keep utterance order; intent-aware may reorganize phrasing.")}
          detailMode={settings.correctionMode === "intent_aware" ? "inline" : "hint"}
          help={t("Conservative keeps utterance order; Intent-aware may rephrase using only the current transcript and profile. Intent-aware checks numbers, URLs, code, and uncertainty (not names) and falls back to the original if a check fails.")}
          control={
            <select
              value={settings.correctionMode}
              onChange={(event) =>
                onSave({ correctionMode: event.target.value as Settings["correctionMode"] })
              }
            >
              <option value="conservative">{t("Conservative")}</option>
              <option value="intent_aware">{t("Intent-aware")}</option>
            </select>
          }
        />
        <SettingRow
          title={t("Speculative correction (experimental)")}
          detail={t("Dictate starts correcting the last live preview right after you stop. Used only if the final transcript is identical.")}
          detailMode="inline"
          help={t("After you stop recording, the last preview text is corrected while final transcription finishes. If anything differs, it is discarded and re-corrected, which costs an extra AI request; if you cancel after stopping, it may already have been sent.")}
          control={
            <Toggle label={t("Speculative correction (experimental)")}
              checked={settings.speculativeCorrection}
              onChange={(value) => onSave({ speculativeCorrection: value })}
            />
          }
        />
        {settings.correctionProvider === "openai" && (
          <>
            <SettingRow
              title={t("Reasoning effort")}
              detail={t("Choose the quality, latency, and cost tradeoff. None is fastest; high and above spend more time reasoning. Availability depends on the selected model.")}
              control={
                <StepSlider label={t("Reasoning effort")} value={settings.openaiReasoningEffort}
                  options={[{ value: "none", label: t("None — fastest") }, { value: "low", label: t("Low") }, { value: "medium", label: t("Medium — balanced") }, { value: "high", label: t("High") }, { value: "xhigh", label: t("XHigh") }, { value: "max", label: t("Max — quality first") }] as const}
                  onCommit={openaiReasoningEffort => onSave({ openaiReasoningEffort })} />
              }
            />
            <SettingRow
              title={t("OpenAI API key environment variable")}
              detail={t("The key itself is not saved. Restart the app after setting this variable.")}
              control={
                <CommitField label={t("OpenAI API key environment variable")} value={settings.openaiApiKeyEnvVar} onCommit={(value) => onSave({ openaiApiKeyEnvVar: value })} validate={validateEnvironmentName} />
              }
            />
          </>
        )}
        {settings.correctionProvider === "gemini" && (
          <SettingRow
            title={t("Gemini API key environment variable")}
            detail={t("The key itself is not saved. Restart the app after setting this variable.")}
            control={
              <CommitField label={t("Gemini API key environment variable")} value={settings.geminiApiKeyEnvVar} onCommit={(value) => onSave({ geminiApiKeyEnvVar: value })} validate={validateEnvironmentName} />
            }
          />
        )}
        {settings.correctionProvider === "local" && (
          <>
            <SettingRow
              title={t("Local endpoint base URL")}
              detail={t("Use a numeric loopback URL ending in /v1. Requests bypass proxies and redirects are rejected.")}
              control={
                <CommitField label={t("Local endpoint base URL")} value={settings.localCorrectionBaseUrl} onCommit={(value) => onSave({ localCorrectionBaseUrl: value })} validate={validateLocalEndpoint} />
              }
            />
            <SettingRow
              title={t("Local output token limit")}
              detail={t("Includes thinking tokens. Increase for reasoning models; supported range is 128 to 32768.")}
              control={
                <CommitField label={t("Local output token limit")} value={String(settings.localCorrectionMaxTokens)} onCommit={(value) => onSave({ localCorrectionMaxTokens: Number(value) })} validate={(value) => Number.isInteger(Number(value)) && Number(value) >= 128 && Number(value) <= 32768 ? null : "Enter a token limit between 128 and 32768."} />
              }
            />
            <LocalServerSettings settings={settings} onSave={onSave} recording={recording} />
          </>
        )}
      </CollapsibleSection>
    </div>
  );
}
