import { CollapsibleSection, SettingRow, SettingsGroup, Toggle } from "../components/ui";
import { ApiKeySettings } from "../components/ApiKeySettings";
import { HistoryRetentionSelect } from "../components/HistoryRetentionSelect";
import type { Settings } from "../types";
import { useI18n } from "../i18n";
import { speechApiConsentKey } from "../privacy";

export function PrivacyPage({
  settings,
  settingsLoaded,
  onSave,
}: {
  settings: Settings;
  settingsLoaded: boolean;
  onSave: (patch: Partial<Settings>) => void;
}) {
  const { t } = useI18n();
  const consents = settings.cloudConsents ?? [];
  const changeConsent = (key: string, allowed: boolean) => onSave({ cloudConsents: allowed
    ? [...new Set([...consents, key])] : consents.filter((saved) => saved !== key) });
  const asrConsent = speechApiConsentKey(settings.apiBaseUrl);
  return (
    <div className="settings-stack">
      <SettingsGroup title={t("Recording and history")}>
        <SettingRow
          title={t("Delete audio after processing")}
          detail={t("New audio is deleted; failed-take exceptions and existing History still apply.")}
          detailMode="inline"
          help={t("Deletes new recordings after processing (except failed takes kept below). Recordings already saved in History remain until deleted or expired.")}
          control={
            <Toggle label={t("Delete audio after processing")}
              checked={settings.deleteAudioAfterProcessing}
              onChange={(value) => onSave({ deleteAudioAfterProcessing: value })}
            />
          }
        />
        <SettingRow
          title={t("History retention")}
          detail={t("History retention also covers saved audio; shortening it deletes older items.")}
          detailMode="inline"
          help={[t("How long History and its saved recordings are kept. Shortening it deletes older entries immediately."), t("Usage metrics follow History retention and are removed by Delete all. Failed recordings kept for Retry follow the separate 24-hour setting above.")].join("\n\n")}
          control={
            <HistoryRetentionSelect
              value={settings.historyRetention}
              disabled={!settingsLoaded}
              onChange={(historyRetention) => onSave({ historyRetention })}
            />
          }
        />
        <SettingRow
          title={t("Keep failed recordings for 24 hours")}
          detail={t("Failed audio and Edit selections are retained even with History off. Disabling deletes retry-only data.")}
          detailMode="inline"
          help={t("Keeps failed recordings (and Edit selections) for 24 hours for Retry, even if History is off or audio deletion is on, then removes them after expiry or a successful Retry. Turning this off deletes retry-only data.")}
          control={
            <Toggle label={t("Keep failed recordings for 24 hours")}
              checked={settings.keepFailedTakes}
              onChange={(value) => onSave({ keepFailedTakes: value })}
            />
          }
        />
      </SettingsGroup>
      <SettingsGroup title={t("Cloud consent")} description={t("Cloud modes send transcripts or selections, even with correction off.")}>
        {([["openai", "OpenAI"], ["gemini", "Gemini"]] as const).map(([provider, name]) => (
          <SettingRow key={provider} title={name}
            control={<Toggle label={`${name}: ${t("Cloud provider consent")}`} checked={consents.includes(provider)} onChange={(allowed) => changeConsent(provider, allowed)} />} />
        ))}
        {settings.asrBackend === "openai-compatible" && <SettingRow
          title={t("Cloud speech provider")}
          detail={`${t("Allow recordings to be sent to this endpoint:")} ${settings.apiBaseUrl}`}
          detailMode="inline"
          control={<Toggle label={t("Cloud speech provider")} checked={consents.includes(asrConsent)} onChange={(allowed) => changeConsent(asrConsent, allowed)} />} />}
      </SettingsGroup>
      <SettingsGroup title={t("Live preview")}>
        <SettingRow title={t("Live transcription preview")}
          detail={settings.asrBackend === "openai-compatible" ? t("Cloud preview uploads audio repeatedly.") : undefined}
          detailMode="inline"
          help={t("Preview can transcribe the same audio more than once. With a cloud speech backend, each preview sends another audio upload. Off by default for cloud speech.")}
          control={<Toggle label={t("Live transcription preview")} checked={settings.asrBackend === "openai-compatible" ? settings.cloudLivePreviewEnabled : settings.livePreviewEnabled ?? true} onChange={(enabled) => onSave(settings.asrBackend === "openai-compatible" ? { cloudLivePreviewEnabled: enabled } : { livePreviewEnabled: enabled })} />} />
        {settings.asrBackend === "faster-whisper" && <SettingRow title={t("Faster live preview")}
          detail={t("Greedy decoding for the preview only; the final text is unchanged.")}
          detailMode="inline"
          help={t("Uses faster greedy decoding for preview to lower GPU/CPU load while recording. Preview may be less accurate; final transcription is unchanged.")}
          control={<Toggle label={t("Faster live preview")} checked={settings.livePreviewFastDecode} disabled={!(settings.livePreviewEnabled ?? true)} onChange={(enabled) => onSave({ livePreviewFastDecode: enabled })} />} />}
      </SettingsGroup>
      <CollapsibleSection title={t("Saved API keys")}>
        <p className="compact-note">{t("Saved in Windows Credential Manager and applied immediately without restarting.")}</p>
        <ApiKeySettings settings={settings} inline showUsage />
      </CollapsibleSection>
    </div>
  );
}
