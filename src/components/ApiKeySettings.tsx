import { useEffect, useId, useRef, useState } from "react";
import { getProviderCredentials, updateProviderCredential } from "../api";
import { useI18n } from "../i18n";
import type { CredentialProvider, CredentialStatus, Settings } from "../types";
import { CollapsibleSection, IconButton, SettingsGroup } from "./ui";

const providers = ["openai", "gemini", "speech"] as const;
const credentialSubscribers = new Set<() => void>();

export function ApiKeySettings({
  settings,
  highlightedProvider = null,
  providers: requestedProviders,
  inline = false,
  showUsage = false,
}: {
  settings: Settings;
  highlightedProvider?: CredentialProvider | null;
  providers?: CredentialProvider[];
  inline?: boolean;
  showUsage?: boolean;
}) {
  const fieldId = useId();
  const { t } = useI18n();
  const [statuses, setStatuses] = useState<CredentialStatus[]>([]);
  const [drafts, setDrafts] = useState<Record<CredentialProvider, string>>({ openai: "", gemini: "", speech: "" });
  const [loading, setLoading] = useState(false);
  const [writing, setWriting] = useState(false);
  const busy = loading || writing;
  const [notice, setNotice] = useState<"saved" | "deleted" | null>(null);
  const [failed, setFailed] = useState(false);
  const generation = useRef(0);
  const statusRequest = useRef(0);
  const writingRef = useRef(false);
  const listenerRef = useRef<(() => void) | null>(null);
  const openai = settings.openaiApiKeyEnvVar;
  const gemini = settings.geminiApiKeyEnvVar;
  const speech = settings.apiKeyEnvVar;
  const aliases = { openai, gemini, speech };
  useEffect(() => {
    generation.current++;
    writingRef.current = false;
    setWriting(false);
    setFailed(false);
    setNotice(null);
    setStatuses([]);
    setDrafts({ openai: "", gemini: "", speech: "" });
    return () => { generation.current++; };
  }, [openai, gemini, speech]);

  useEffect(() => {
    // useSettings publishes a new snapshot on both optimistic edits and
    // backend confirmation. Reread on confirmation even if aliases match.
    const request = ++statusRequest.current;
    let active = true;
    setLoading(true);
    void getProviderCredentials().then((values) => {
      if (active && request === statusRequest.current) setStatuses(values);
    }, () => { if (active && request === statusRequest.current) setFailed(true); }).finally(() => {
      if (active && request === statusRequest.current) setLoading(false);
    });
    return () => { active = false; };
  }, [settings]);

  useEffect(() => {
    const refresh = () => {
      if (writingRef.current) return;
      const id = generation.current;
      const request = ++statusRequest.current;
      setLoading(true);
      void getProviderCredentials().then((values) => {
        if (id === generation.current && request === statusRequest.current) setStatuses(values);
      }, () => {
        if (id === generation.current && request === statusRequest.current) setFailed(true);
      }).finally(() => {
        if (id === generation.current && request === statusRequest.current) setLoading(false);
      });
    };
    listenerRef.current = refresh;
    credentialSubscribers.add(refresh);
    return () => {
      credentialSubscribers.delete(refresh);
      if (listenerRef.current === refresh) listenerRef.current = null;
    };
  }, []);

  async function update(provider: CredentialProvider, secret: string | null) {
    const id = generation.current;
    statusRequest.current++;
    writingRef.current = true;
    setLoading(false);
    setWriting(true);
    setFailed(false);
    setNotice(null);
    try {
      const status = await updateProviderCredential(provider, aliases[provider], secret);
      for (const listener of credentialSubscribers) {
        if (listener !== listenerRef.current) listener();
      }
      if (id !== generation.current) return;
      setDrafts((old) => ({ ...old, [provider]: "" }));
      setStatuses((old) => [...old.filter((entry) => entry.provider !== provider), status]);
      setNotice(secret === null ? "deleted" : "saved");
      // Aliases can be shared, so refresh presence for the other rows too.
      // A refresh failure must not misreport a successful key write as failed.
      try {
        const request = ++statusRequest.current;
        const values = await getProviderCredentials();
        if (id === generation.current && request === statusRequest.current) setStatuses(values);
      } catch { if (id === generation.current) setFailed(true); }
    } catch { if (id === generation.current) setFailed(true); }
    finally {
      if (id === generation.current) {
        writingRef.current = false;
        setWriting(false);
      }
    }
  }

  const activeProviders = providers.filter((provider) =>
    (provider === "openai" && settings.correctionProvider === "openai") ||
    (provider === "gemini" && settings.correctionProvider === "gemini") ||
    (provider === "speech" && settings.asrBackend === "openai-compatible"),
  );
  const inlineProviders = requestedProviders ?? (showUsage ? providers : activeProviders);
  const visibleProviders = providers.filter((provider) => activeProviders.includes(provider) || provider === highlightedProvider);
  const inactiveProviders = providers.filter((provider) => !visibleProviders.includes(provider));

  function renderProviderRow(provider: CredentialProvider) {
    const status = statuses.find((entry) => entry.provider === provider && entry.alias === aliases[provider].trim().toUpperCase());
    const label = provider === "speech" ? t("Speech API key") : provider === "openai" ? t("OpenAI API key") : t("Gemini API key");
    const isActive = activeProviders.includes(provider);
    const usageLabel = !isActive
      ? t("Not in use")
      : provider === "speech"
        ? t("In use for Speech API")
        : t("In use for AI writing");
    const valid = /^[\x21-\x7e]{1,2048}$/.test(drafts[provider]);
    return <form className="credential-row" key={provider} onSubmit={(event) => { event.preventDefault(); if (!busy && valid && status?.storeAvailable) void update(provider, drafts[provider]); }}>
      <div className="credential-identity">
        <div className="credential-heading">
          <label htmlFor={`${fieldId}-${provider}`}>{label}</label>
          {(!inline || showUsage) && <span className={`credential-usage${isActive ? " active" : ""}`}>{usageLabel}</span>}
        </div>
        <small id={`${fieldId}-${provider}-status`}>{aliases[provider]} — {t(!status ? "Not checked" : status.source === "credential_manager" ? "Saved in Credential Manager" : status.source === "environment" ? "Environment fallback" : "Not configured")}</small>
      </div>
      <input id={`${fieldId}-${provider}`} aria-describedby={`${fieldId}-${provider}-status`} type="password" autoComplete="new-password" spellCheck={false} maxLength={2048} disabled={busy || !status?.storeAvailable} value={drafts[provider]} onChange={(event) => setDrafts((old) => ({ ...old, [provider]: event.target.value }))} />
      <IconButton icon="save" label={t("Save key")} type="submit" disabled={busy || !valid || !status?.storeAvailable} />
      <IconButton icon="trash" label={t("Delete saved key")} className="danger-button" disabled={busy || !status?.storeAvailable || status.source !== "credential_manager"} onClick={() => void update(provider, null)} />
      {status && !status.storeAvailable && <p className="credential-warning">{t("Credential Manager is unavailable in this environment.")}</p>}
    </form>;
  }

  if (inline) {
    return <div className="api-key-settings api-key-settings-inline">
      {inlineProviders.map(renderProviderRow)}
      {notice && <p className="compact-note" role="status">{t(notice === "saved" ? "API key saved" : "Saved key deleted. Environment fallback may still apply.")}</p>}
      {failed && <p className="settings-error" role="alert">{t("API key status or update failed. Finish voice operations, check the saved environment variable names and Windows credentials, then reopen Settings.")}</p>}
    </div>;
  }

  return <section className="api-key-settings settings-stack" aria-label={t("Provider API keys")}>
    <SettingsGroup
      title={t("API keys")}
      description={t("Saved in Windows Credential Manager and applied immediately without restarting.")}
    >
      {visibleProviders.length > 0
        ? visibleProviders.map(renderProviderRow)
        : <p className="compact-note">{t("Active providers run locally and do not require an API key.")}</p>}
    </SettingsGroup>
    {notice && <p role="status">{t(notice === "saved" ? "API key saved" : "Saved key deleted. Environment fallback may still apply.")}</p>}
    {failed && <p role="alert">{t("API key status or update failed. Finish voice operations, check the saved environment variable names and Windows credentials, then reopen Settings.")}</p>}
    {inactiveProviders.length > 0 && (
      <CollapsibleSection title={t("Other providers")}>
        {inactiveProviders.map(renderProviderRow)}
      </CollapsibleSection>
    )}
  </section>;
}
