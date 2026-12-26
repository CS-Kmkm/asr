//! Prefix-state v1 client (`docs/tasks/issue-132-prefix-state-contract.md`).
//! A prefill only saves work: every outcome other than `Ready` means the chat
//! request runs a full prefill. States contain screen text, so requests,
//! responses and state IDs stay in memory and are never logged or stored.
use reqwest::{redirect::Policy, Client, Response};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashSet,
    future::Future,
    sync::{Mutex, PoisonError},
    time::Duration,
};
use tokio::sync::watch;
use url::{Host, Url};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
/// The server answers once the snapshot is ready, which can take seconds.
const PREFILL_TIMEOUT: Duration = Duration::from_secs(60);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;
const MAX_STATE_ID_CHARS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct PrefixStateResponse {
    pub state_id: String,
    pub status: String,
    #[serde(default)]
    pub prefix_tokens: usize,
    #[serde(default)]
    pub reused_tokens: usize,
    #[serde(default)]
    pub prefill_ms: u64,
    #[serde(default)]
    pub state_bytes: u64,
    #[serde(default)]
    pub expires_in_ms: u64,
}

/// What the server reports about state reuse for one chat request. Recorded
/// only; the request never depends on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrefixStateUsage {
    pub result: String,
    pub cached_tokens: usize,
    pub evaluated_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PrefillOutcome {
    Ready(PrefixStateResponse),
    /// `413 prefix_too_long`: the caller may drop screen terms and retry once.
    TooLong,
    /// The server has no prefix-state extension. Later calls skip it.
    Unsupported,
    /// Busy, invalid, cancelled, refused or failed. Do not retry.
    Skipped,
}

pub(crate) struct PrefixStateClient {
    client: Option<Client>,
    /// Prefix-state endpoints that answered 404, kept for the process lifetime.
    unsupported: Mutex<HashSet<String>>,
}

impl Default for PrefixStateClient {
    fn default() -> Self {
        Self::new()
    }
}

impl PrefixStateClient {
    pub(crate) fn new() -> Self {
        let client = Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .redirect(Policy::none())
            .no_proxy()
            .build()
            .ok();
        Self {
            client,
            unsupported: Mutex::new(HashSet::new()),
        }
    }

    pub(crate) fn is_unsupported(&self, base_url: &str) -> bool {
        prefix_states_url(base_url).is_some_and(|url| self.endpoint_unsupported(&url))
    }

    fn endpoint_unsupported(&self, endpoint: &Url) -> bool {
        self.unsupported
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .contains(endpoint.as_str())
    }

    /// `POST /v1/prefix_states`. Cancelling, or dropping the returned future,
    /// closes the connection, which cancels the prefill on the server.
    pub(crate) async fn prefill_outcome(
        &self,
        base_url: &str,
        model: &str,
        system_prompt: &str,
        enable_thinking: bool,
        ttl_ms: u64,
        mut cancel: watch::Receiver<bool>,
    ) -> PrefillOutcome {
        let (Some(client), Some(endpoint)) = (&self.client, prefix_states_url(base_url)) else {
            return PrefillOutcome::Skipped;
        };
        if self.endpoint_unsupported(&endpoint) {
            return PrefillOutcome::Unsupported;
        }
        let body = json!({
            "model": model,
            "messages": [{"role": "system", "content": system_prompt}],
            "chat_template_kwargs": {"enable_thinking": enable_thinking},
            "ttl_ms": ttl_ms,
        });
        let request = async {
            let response = client
                .post(endpoint.clone())
                .timeout(PREFILL_TIMEOUT)
                .json(&body)
                .send()
                .await
                .ok()?;
            Some(match response.status().as_u16() {
                200 => read_bounded(response)
                    .await
                    .and_then(|bytes| serde_json::from_slice::<PrefixStateResponse>(&bytes).ok())
                    .filter(|state| state.status == "ready" && valid_state_id(&state.state_id))
                    .map_or(PrefillOutcome::Skipped, PrefillOutcome::Ready),
                404 => {
                    self.unsupported
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .insert(endpoint.to_string());
                    PrefillOutcome::Unsupported
                }
                413 => PrefillOutcome::TooLong,
                // 400 prefix_invalid, 503 busy and anything else.
                _ => PrefillOutcome::Skipped,
            })
        };
        until_cancelled(request, &mut cancel)
            .await
            .flatten()
            .unwrap_or(PrefillOutcome::Skipped)
    }

    #[cfg(test)]
    pub(crate) async fn prefill(
        &self,
        base_url: &str,
        model: &str,
        system_prompt: &str,
        enable_thinking: bool,
        ttl_ms: u64,
        cancel: watch::Receiver<bool>,
    ) -> Option<PrefixStateResponse> {
        match self
            .prefill_outcome(base_url, model, system_prompt, enable_thinking, ttl_ms, cancel)
            .await
        {
            PrefillOutcome::Ready(state) => Some(state),
            _ => None,
        }
    }

    /// `DELETE /v1/prefix_states/{state_id}`, best effort. The server answers
    /// 204 also for unknown IDs; every failure is ignored.
    pub(crate) async fn release(&self, base_url: &str, state_id: &str) {
        let (Some(client), Some(mut endpoint)) = (&self.client, prefix_states_url(base_url)) else {
            return;
        };
        if !valid_state_id(state_id) || self.endpoint_unsupported(&endpoint) {
            return;
        }
        let Ok(mut segments) = endpoint.path_segments_mut() else {
            return;
        };
        segments.push(state_id);
        drop(segments);
        let _ = client
            .delete(endpoint)
            .timeout(RELEASE_TIMEOUT)
            .send()
            .await;
    }
}

/// The `prefix_state` object of the final stream chunk or of the body.
pub(crate) fn parse_prefix_state_usage(value: &Value) -> Option<PrefixStateUsage> {
    let state = value.get("prefix_state")?;
    let result = state.get("result")?.as_str()?;
    if !matches!(result, "hit" | "partial" | "miss") {
        return None;
    }
    let count = |key: &str| usize::try_from(state.get(key)?.as_u64()?).ok();
    Some(PrefixStateUsage {
        result: result.to_owned(),
        cached_tokens: count("cached_tokens")?,
        evaluated_tokens: count("evaluated_tokens")?,
    })
}

/// The prefix-state endpoint for a numeric loopback base URL, with or without
/// the trailing `/v1` of the chat base URL. Any other host gives `None`.
fn prefix_states_url(base_url: &str) -> Option<Url> {
    let mut url = Url::parse(base_url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    // Numeric loopback only, as for the chat endpoint: a name such as
    // `localhost` is resolved outside the app.
    let loopback = match url.host()? {
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
        Host::Domain(_) => false,
    };
    if !loopback {
        return None;
    }
    let base = url.path().trim_end_matches('/').to_owned();
    if base.ends_with("/v1") {
        url.set_path(&format!("{base}/prefix_states"));
    } else {
        url.set_path(&format!("{base}/v1/prefix_states"));
    }
    Some(url)
}

/// IDs become one path segment, so only a plain token is accepted.
fn valid_state_id(state_id: &str) -> bool {
    !state_id.is_empty()
        && state_id.len() <= MAX_STATE_ID_CHARS
        && state_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

async fn read_bounded(mut response: Response) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

/// `None` once `cancel` turns true; the future is dropped with its connection.
/// A dropped sender cannot cancel any more, so the future then runs to its end.
async fn until_cancelled<T>(
    future: impl Future<Output = T>,
    cancel: &mut watch::Receiver<bool>,
) -> Option<T> {
    if *cancel.borrow_and_update() {
        return None;
    }
    tokio::pin!(future);
    loop {
        tokio::select! {
            result = &mut future => return Some(result),
            changed = cancel.changed() => match changed {
                Ok(()) if *cancel.borrow_and_update() => return None,
                Ok(()) => {}
                Err(_) => return Some(future.await),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Instant;
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::oneshot,
    };

    struct Captured {
        line: String,
        body: Value,
    }

    struct Mock {
        base_url: String,
        connections: Arc<AtomicUsize>,
        requests: Arc<Mutex<Vec<Captured>>>,
    }

    impl Mock {
        fn requests(&self) -> Vec<(String, Value)> {
            self.requests
                .lock()
                .unwrap()
                .iter()
                .map(|request| (request.line.clone(), request.body.clone()))
                .collect()
        }
    }

    async fn read_request(socket: &mut TcpStream) -> Option<Captured> {
        let mut request = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let count = socket.read(&mut buffer).await.ok()?;
            if count == 0 {
                return None;
            }
            request.extend_from_slice(&buffer[..count]);
            let Some(end) = request.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&request[..end]).into_owned();
            let length: usize = head
                .to_lowercase()
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map_or(0, |value| value.trim().parse().unwrap());
            if request.len() >= end + 4 + length {
                let body = &request[end + 4..end + 4 + length];
                return Some(Captured {
                    line: head.lines().next().unwrap_or_default().to_owned(),
                    body: serde_json::from_slice(body).unwrap_or(Value::Null),
                });
            }
        }
    }

    /// Answers each connection with the next scripted response, then only
    /// counts further connections so a retry or stray request is visible.
    async fn mock(responses: Vec<(u16, String)>) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let connections = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let (seen, recorded) = (Arc::clone(&connections), Arc::clone(&requests));
        tokio::spawn(async move {
            for (status, body) in responses {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                seen.fetch_add(1, Ordering::SeqCst);
                if let Some(request) = read_request(&mut socket).await {
                    recorded.lock().unwrap().push(request);
                }
                let response = format!(
                    "HTTP/1.1 {status} Stub\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            }
            while listener.accept().await.is_ok() {
                seen.fetch_add(1, Ordering::SeqCst);
            }
        });
        Mock {
            base_url,
            connections,
            requests,
        }
    }

    fn not_cancelled() -> watch::Receiver<bool> {
        watch::channel(false).1
    }

    async fn prefill(client: &PrefixStateClient, base_url: &str) -> PrefillOutcome {
        client
            .prefill_outcome(base_url, "edama-petit", "rules", false, 120_000, not_cancelled())
            .await
    }

    fn ready_body() -> String {
        json!({
            "object": "prefix_state",
            "state_id": "ps_5f0c",
            "status": "ready",
            "prefix_tokens": 612,
            "reused_tokens": 480,
            "prefill_ms": 35,
            "state_bytes": 4096,
            "expires_in_ms": 120000,
        })
        .to_string()
    }

    #[tokio::test]
    async fn ready_prefix_state_is_parsed_from_the_contract_request() {
        let server = mock(vec![(200, ready_body())]).await;
        let client = PrefixStateClient::new();
        let state = client
            .prefill(&server.base_url, "edama-petit", "rules", false, 120_000, not_cancelled())
            .await
            .unwrap();
        assert_eq!(
            state,
            PrefixStateResponse {
                state_id: "ps_5f0c".into(),
                status: "ready".into(),
                prefix_tokens: 612,
                reused_tokens: 480,
                prefill_ms: 35,
                state_bytes: 4096,
                expires_in_ms: 120_000,
            }
        );
        let requests = server.requests();
        assert_eq!(requests[0].0, "POST /v1/prefix_states HTTP/1.1");
        assert_eq!(
            requests[0].1,
            json!({
                "model": "edama-petit",
                "messages": [{"role": "system", "content": "rules"}],
                "chat_template_kwargs": {"enable_thinking": false},
                "ttl_ms": 120000,
            })
        );
    }

    #[tokio::test]
    async fn malformed_or_unready_prefix_state_is_skipped() {
        for body in [
            "not json".to_owned(),
            json!({"state_id": "ps_1", "status": "pending"}).to_string(),
            json!({"state_id": "../x", "status": "ready"}).to_string(),
        ] {
            let server = mock(vec![(200, body)]).await;
            assert_eq!(
                prefill(&PrefixStateClient::new(), &server.base_url).await,
                PrefillOutcome::Skipped
            );
        }
    }

    #[tokio::test]
    async fn missing_prefix_state_endpoint_is_remembered_and_not_called_again() {
        let server = mock(vec![(404, String::new())]).await;
        let client = PrefixStateClient::new();
        assert_eq!(prefill(&client, &server.base_url).await, PrefillOutcome::Unsupported);
        assert!(client.is_unsupported(&server.base_url));
        assert_eq!(prefill(&client, &server.base_url).await, PrefillOutcome::Unsupported);
        client.release(&server.base_url, "ps_5f0c").await;
        assert!(client
            .prefill(&server.base_url, "m", "rules", false, 1, not_cancelled())
            .await
            .is_none());
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);
        // Other endpoints stay unaffected.
        assert!(!PrefixStateClient::new().is_unsupported(&server.base_url));
    }

    #[tokio::test]
    async fn too_long_prefix_state_reports_too_long() {
        let body = json!({"error": {"message": "m", "type": "t", "code": "prefix_too_long"}});
        let server = mock(vec![(413, body.to_string())]).await;
        assert_eq!(
            prefill(&PrefixStateClient::new(), &server.base_url).await,
            PrefillOutcome::TooLong
        );
    }

    #[tokio::test]
    async fn busy_or_invalid_prefix_state_is_skipped_without_retry() {
        for (status, code) in [(503, "busy"), (400, "prefix_invalid")] {
            let body = json!({"error": {"message": "m", "type": "t", "code": code}});
            let server = mock(vec![(status, body.to_string())]).await;
            let client = PrefixStateClient::new();
            assert_eq!(prefill(&client, &server.base_url).await, PrefillOutcome::Skipped);
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(server.connections.load(Ordering::SeqCst), 1, "{status}");
            assert!(!client.is_unsupported(&server.base_url));
        }
    }

    #[tokio::test]
    async fn prefix_state_release_sends_delete_for_the_state_only() {
        let server = mock(vec![(204, String::new())]).await;
        let client = PrefixStateClient::new();
        client.release(&server.base_url, "ps_5f0c").await;
        assert_eq!(server.requests()[0].0, "DELETE /v1/prefix_states/ps_5f0c HTTP/1.1");
        // IDs that could leave their path segment are never sent.
        for state_id in ["", "../x", "a/b", "ps?x=1"] {
            client.release(&server.base_url, state_id).await;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(server.connections.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn non_loopback_prefix_state_endpoint_is_refused_without_network() {
        let client = PrefixStateClient::new();
        for base_url in [
            "http://192.0.2.1:9/v1",
            "http://example.com/v1",
            "http://localhost:9/v1",
            "http://localhost.example.com/v1",
            "http://user@127.0.0.1:9/v1",
            "http://127.0.0.1:9/v1?x=1",
            "ftp://127.0.0.1/v1",
            "not a url",
        ] {
            let started = Instant::now();
            assert_eq!(prefill(&client, base_url).await, PrefillOutcome::Skipped, "{base_url}");
            client.release(base_url, "ps_5f0c").await;
            assert!(started.elapsed() < Duration::from_millis(100), "{base_url}");
            assert!(!client.is_unsupported(base_url));
        }
    }

    #[test]
    fn prefix_state_endpoint_accepts_chat_and_server_base_urls() {
        for (base_url, expected) in [
            ("http://127.0.0.1:8080/v1", "http://127.0.0.1:8080/v1/prefix_states"),
            ("http://127.0.0.1:8080/v1/", "http://127.0.0.1:8080/v1/prefix_states"),
            ("http://127.0.0.1:8080", "http://127.0.0.1:8080/v1/prefix_states"),
            ("http://[::1]:8080/v1", "http://[::1]:8080/v1/prefix_states"),
        ] {
            assert_eq!(prefix_states_url(base_url).unwrap().as_str(), expected);
        }
        // Names resolve outside the app, so only numeric loopback qualifies.
        for base_url in ["http://localhost:8080/v1", "http://LOCALHOST:8080"] {
            assert_eq!(prefix_states_url(base_url), None, "{base_url}");
        }
    }

    #[tokio::test]
    async fn cancelled_prefix_state_closes_the_connection() {
        let client = PrefixStateClient::new();
        let (_cancel, cancelled) = watch::channel(true);
        let server = mock(vec![]).await;
        assert_eq!(
            client
                .prefill_outcome(&server.base_url, "m", "rules", false, 1, cancelled)
                .await,
            PrefillOutcome::Skipped
        );
        assert_eq!(server.connections.load(Ordering::SeqCst), 0);

        // A server that never answers sees the connection close on cancel.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}/v1", listener.local_addr().unwrap());
        let (closed, on_close) = oneshot::channel();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_request(&mut socket).await.unwrap();
            let mut rest = [0; 64];
            while socket.read(&mut rest).await.is_ok_and(|count| count > 0) {}
            let _ = closed.send(());
        });
        let (cancel, cancelled) = watch::channel(false);
        let request = tokio::spawn(async move {
            PrefixStateClient::new()
                .prefill_outcome(&base_url, "m", "rules", false, 1, cancelled)
                .await
        });
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.send_replace(true);
        assert_eq!(request.await.unwrap(), PrefillOutcome::Skipped);
        tokio::time::timeout(Duration::from_secs(5), on_close)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn prefix_state_usage_is_parsed_from_the_final_chunk() {
        for result in ["hit", "partial", "miss"] {
            let chunk = json!({
                "choices": [],
                "prefix_state": {"result": result, "cached_tokens": 612, "evaluated_tokens": 38},
            });
            assert_eq!(
                parse_prefix_state_usage(&chunk),
                Some(PrefixStateUsage {
                    result: result.into(),
                    cached_tokens: 612,
                    evaluated_tokens: 38,
                })
            );
        }
        for invalid in [
            json!({}),
            json!({"prefix_state": {"state_id": "ps_5f0c"}}),
            json!({"prefix_state": {"result": "stale", "cached_tokens": 1, "evaluated_tokens": 1}}),
            json!({"prefix_state": {"result": "hit", "cached_tokens": -1, "evaluated_tokens": 1}}),
        ] {
            assert_eq!(parse_prefix_state_usage(&invalid), None, "{invalid}");
        }
    }
}
