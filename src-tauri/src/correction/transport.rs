//! Provider HTTP execution. Endpoint/key overrides exist only in test builds.
use super::{
    api_error, api_key, await_reqwest_or_cancel, collect_response_with_usage, gemini_request,
    local_chat_completions_url, local_client, local_request_with_prefix_state,
    local_rewrite_deadline, openai_request, CorrectionError, LocalExtras, OutputBudget,
    GEMINI_INTERACTIONS_URL, OPENAI_RESPONSES_URL, REQUEST_TIMEOUT,
};
use crate::{state::PipelineMode, types::Settings};
use reqwest::{redirect::Policy, Client};
use std::{sync::OnceLock, time::Duration};
use tokio::sync::watch;

pub(crate) mod prefix_state;

pub(super) struct TextRequest<'a> {
    pub input: &'a str,
    pub instruction: &'a str,
    pub trim_output: bool,
    pub budget: OutputBudget,
}

pub(super) enum ProviderAccess {
    Configured,
    #[cfg(test)]
    Stub {
        endpoint: String,
        api_key: String,
        client: Option<Client>,
    },
}

impl ProviderAccess {
    async fn key(&self, environment: &str) -> Result<String, CorrectionError> {
        match self {
            Self::Configured => {
                let name = environment.to_owned();
                tokio::task::spawn_blocking(move || api_key(&name))
                    .await
                    .map_err(|_| CorrectionError::MissingApiKey(environment.into()))?
            }
            #[cfg(test)]
            Self::Stub { api_key, .. } => Ok(api_key.clone()),
        }
    }
    fn endpoint<'a>(&'a self, configured: &'a str) -> &'a str {
        match self {
            Self::Configured => configured,
            #[cfg(test)]
            Self::Stub { endpoint, .. } => endpoint,
        }
    }
    fn client(&self, local: bool) -> Result<Client, reqwest::Error> {
        #[cfg(test)]
        if matches!(self, Self::Stub { .. }) {
            if let Self::Stub {
                client: Some(client),
                ..
            } = self
            {
                return Ok(client.clone());
            }
            return cloud_client_with(REQUEST_TIMEOUT, true);
        }
        // Reuse connection pools. Auth headers remain per request so a changed
        // provider key never needs to rebuild or invalidate a client.
        static LOCAL: OnceLock<Client> = OnceLock::new();
        static CLOUD: OnceLock<Client> = OnceLock::new();
        let slot = if local { &LOCAL } else { &CLOUD };
        if let Some(client) = slot.get() {
            return Ok(client.clone());
        }
        let client = if local {
            local_client()?
        } else {
            cloud_client_with(REQUEST_TIMEOUT, false)?
        };
        // A concurrent first caller may have initialized the pool while this
        // client was built. Always return the canonical pooled client.
        Ok(slot.get_or_init(|| client).clone())
    }
}

/// Best-effort connection warmup while the recording is recognized. Starting
/// at stop keeps the connection fresh for the request that follows. The later
/// request may reuse the connection if the endpoint keeps it open. The probe
/// carries no credentials or text, and its response is ignored.
pub(crate) fn prewarm_connection(settings: &Settings, mode: PipelineMode) {
    let Some(endpoint) = prewarm_endpoint(settings, mode) else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        // The first use builds the shared client and its TLS configuration.
        if let Ok(client) = ProviderAccess::Configured.client(false) {
            let _ = prewarm_with_client(&client, endpoint).await;
        }
    });
}

const PREWARM_TIMEOUT: Duration = Duration::from_secs(10);

async fn prewarm_with_client(
    client: &Client,
    endpoint: &str,
) -> reqwest::Result<reqwest::Response> {
    client.head(endpoint).timeout(PREWARM_TIMEOUT).send().await
}

/// The provider endpoint to connect to for a recording that will send text to
/// a consented cloud provider. Automatic voice mode decides after recognition
/// whether a Dictate take needs the provider, so it does not warm on its own.
/// Local providers connect cheaply.
fn prewarm_endpoint(settings: &Settings, mode: PipelineMode) -> Option<&'static str> {
    let uses_provider = mode != PipelineMode::Dictate || settings.text_correction_enabled;
    if !uses_provider || crate::privacy::check_text(settings).is_err() {
        return None;
    }
    match settings.correction_provider.as_str() {
        "openai" => Some(OPENAI_RESPONSES_URL),
        "gemini" => Some(GEMINI_INTERACTIONS_URL),
        _ => None,
    }
}

fn cloud_client_with(idle_timeout: Duration, no_proxy: bool) -> Result<Client, reqwest::Error> {
    let mut builder = Client::builder()
        .connect_timeout(super::LOCAL_CONNECT_TIMEOUT)
        .read_timeout(idle_timeout)
        .redirect(Policy::none());
    if no_proxy {
        builder = builder.no_proxy();
    }
    builder.build()
}

#[cfg(test)]
pub(super) async fn request_text_with_access(
    settings: &Settings,
    task: TextRequest<'_>,
    cancel: watch::Receiver<bool>,
    on_update: impl FnMut(&str),
    access: ProviderAccess,
) -> Result<String, CorrectionError> {
    request_text_with_extras(
        settings,
        task,
        LocalExtras::default(),
        cancel,
        on_update,
        access,
    )
    .await
}

pub(super) async fn request_text_with_extras(
    settings: &Settings,
    task: TextRequest<'_>,
    extras: LocalExtras<'_>,
    mut cancel: watch::Receiver<bool>,
    mut on_update: impl FnMut(&str),
    access: ProviderAccess,
) -> Result<String, CorrectionError> {
    if *cancel.borrow() {
        return Err(CorrectionError::Cancelled);
    }
    crate::privacy::check_text(settings).map_err(|_| {
        if settings.offline_only {
            CorrectionError::Offline
        } else {
            CorrectionError::ConsentRequired
        }
    })?;
    let TextRequest {
        input,
        instruction,
        trim_output,
        budget,
    } = task;
    let provider = settings.correction_provider.as_str();
    if provider == "local" && settings.local_server.auto_start {
        crate::local_llm::start(settings, cancel.clone())
            .await
            .map_err(|error| {
                if *cancel.borrow() {
                    CorrectionError::Cancelled
                } else {
                    CorrectionError::LocalServer(error)
                }
            })?;
        if *cancel.borrow() {
            return Err(CorrectionError::Cancelled);
        }
    }
    let client = access.client(provider == "local")?;
    let (request, sent_key) = match provider {
        "openai" => {
            let key = access.key(&settings.openai_api_key_env_var).await?;
            let body = openai_request(settings, input, instruction, budget);
            let request = client
                .post(access.endpoint(OPENAI_RESPONSES_URL))
                .bearer_auth(&key)
                .json(&body);
            (request, Some(key))
        }
        "gemini" => {
            let key = access.key(&settings.gemini_api_key_env_var).await?;
            let body = gemini_request(settings, input, instruction, budget);
            let request = client
                .post(access.endpoint(GEMINI_INTERACTIONS_URL))
                .header("x-goog-api-key", &key)
                .json(&body);
            (request, Some(key))
        }
        "local" => (
            client
                .post(local_chat_completions_url(
                    &settings.local_correction_base_url,
                )?)
                .json(&local_request_with_prefix_state(
                    settings,
                    input,
                    instruction,
                    budget,
                    extras.prefix_state_id,
                )),
            None,
        ),
        provider => return Err(CorrectionError::UnsupportedProvider(provider.into())),
    };
    let template = request.build()?;
    let cloud = provider != "local";
    // A local rewrite has a short total deadline from connect to the last
    // token. A hanging server, a slow model or a reasoning stream that never
    // closes then fails promptly, and the caller falls back to the transcript.
    let local_deadline = (!cloud && matches!(budget, OutputBudget::Transcript | OutputBudget::Edit))
        .then(|| local_rewrite_deadline(input));
    let mut usage = None;
    let attempts = attempt_request(
        &client,
        &template,
        provider,
        budget,
        input,
        trim_output,
        sent_key.as_deref(),
        &mut cancel,
        &mut on_update,
        &mut usage,
    );
    let result = match local_deadline {
        Some(limit) => tokio::time::timeout(limit, attempts)
            .await
            .unwrap_or_else(|_| {
                Err(CorrectionError::InvalidResponse(format!(
                    "the local model did not finish within {} ms",
                    limit.as_millis()
                )))
            }),
        None => attempts.await,
    };
    if let Some(sink) = extras.prefix_usage {
        *sink = usage;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn attempt_request(
    client: &Client,
    template: &reqwest::Request,
    provider: &str,
    budget: OutputBudget,
    input: &str,
    trim_output: bool,
    sent_key: Option<&str>,
    cancel: &mut watch::Receiver<bool>,
    on_update: &mut impl FnMut(&str),
    usage: &mut Option<prefix_state::PrefixStateUsage>,
) -> Result<String, CorrectionError> {
    let cloud = provider != "local";
    // The read timeout measures silence. A separate generous total budget
    // scales with output size and covers both attempts together.
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs((budget.visible_tokens(input) as u64 / 2 + 60).clamp(180, 1_800));
    for attempt in 0..=1 {
        let mut request = template.try_clone().ok_or_else(|| {
            CorrectionError::InvalidResponse("provider request cannot be cloned".into())
        })?;
        if cloud {
            *request.timeout_mut() =
                Some(deadline.saturating_duration_since(tokio::time::Instant::now()));
        }
        let response = match await_reqwest_or_cancel(client.execute(request), cancel).await {
            Ok(response) => response,
            Err(CorrectionError::Request(error)) if cloud && attempt == 0 && retryable(&error) => {
                retry_wait(None, cancel).await?;
                continue;
            }
            Err(error) => return Err(error),
        };
        let status = response.status();
        if !status.is_success() {
            if cloud && attempt == 0 && (status.as_u16() == 429 || status.is_server_error()) {
                if let Some(delay) = short_retry_after(
                    response
                        .headers()
                        .get(reqwest::header::RETRY_AFTER)
                        .and_then(|value| value.to_str().ok()),
                ) {
                    drop(response);
                    retry_wait(Some(delay), cancel).await?;
                    continue;
                }
            }
            let mut body = await_reqwest_or_cancel(response.text(), cancel).await?;
            if let Some(key) = sent_key.filter(|key| !key.is_empty()) {
                body = body.replace(key, "[redacted]");
            }
            return Err(api_error(status, &body));
        }
        let mut emitted = false;
        let result = collect_response_with_usage(
            response,
            provider,
            cancel,
            &mut |delta| {
                emitted |= !delta.is_empty();
                on_update(delta);
            },
            usage,
        )
        .await;
        let result = match result {
            Err(CorrectionError::Request(error))
                if cloud && attempt == 0 && !emitted && retryable(&error) =>
            {
                retry_wait(None, cancel).await?;
                continue;
            }
            result => result?,
        };
        let result = if trim_output { result.trim() } else { &result };
        if result.is_empty() {
            return Err(CorrectionError::InvalidResponse(
                "the model returned empty text".into(),
            ));
        }
        return Ok(result.to_owned());
    }
    unreachable!("each final attempt returns its result")
}

/// Connection failures and resets are retried. A read or total timeout is
/// not: the provider may still be generating (a long silent reasoning phase),
/// so a second request would be billed again for the same work.
fn retryable(error: &reqwest::Error) -> bool {
    error.is_connect() || !error.is_timeout()
}

fn short_retry_after(value: Option<&str>) -> Option<Duration> {
    let Some(value) = value else {
        return Some(Duration::from_millis(250));
    };
    let seconds = value.parse::<u64>().ok().or_else(|| {
        let retry_at = chrono::DateTime::parse_from_rfc2822(value).ok()?;
        Some((retry_at.timestamp() - chrono::Utc::now().timestamp()).max(0) as u64)
    })?;
    // Preserve longer server backoffs by returning the original failure
    // rather than retrying earlier than requested or blocking for minutes.
    (seconds <= 2).then(|| Duration::from_secs(seconds))
}

async fn retry_wait(
    retry_after: Option<Duration>,
    cancel: &mut watch::Receiver<bool>,
) -> Result<(), CorrectionError> {
    let mut jitter = [0u8; 1];
    let _ = getrandom::fill(&mut jitter);
    let delay = retry_after.unwrap_or(Duration::from_millis(250))
        + Duration::from_millis(u64::from(jitter[0] % 100));
    if *cancel.borrow() {
        return Err(CorrectionError::Cancelled);
    }
    tokio::select! {
        _ = tokio::time::sleep(delay) => Ok(()),
        _ = cancel.changed() => Err(CorrectionError::Cancelled),
    }
}

#[cfg(test)]
mod tests;
