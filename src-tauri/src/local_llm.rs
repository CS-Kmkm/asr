//! Explicit, owned llama-server lifecycle. No shell, installer or model download.
use crate::types::{Settings, LOCAL_SERVER_CACHE_TYPES, LOCAL_SERVER_FLASH_ATTN_MODES};
use serde::Serialize;
use std::{
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicU64, Ordering},
        OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    process::{Child, Command},
    sync::{watch, Mutex},
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ServerStatus {
    state: &'static str,
    pid: Option<u32>,
    ready_ms: Option<u64>,
}

#[derive(Default)]
struct Manager {
    child: Option<Child>,
    identity: Option<String>,
    ready_ms: Option<u64>,
}
static STOP_GENERATION: AtomicU64 = AtomicU64::new(0);
fn manager() -> &'static Mutex<Manager> {
    static MANAGER: OnceLock<Mutex<Manager>> = OnceLock::new();
    MANAGER.get_or_init(|| Mutex::new(Manager::default()))
}

const MAX_EXTRA_SHARDS: usize = 16;
const MAX_MOE_CACHE_MIB: u32 = 1_048_576;

pub(crate) fn validate(settings: &Settings) -> Result<(), String> {
    let cfg = &settings.local_server;
    if !(512..=32768).contains(&cfg.context_size) || cfg.gpu_layers > 999 {
        return Err("Local server context or GPU layer setting is invalid.".into());
    }
    if let Some(mode) = cfg.flash_attn.as_deref().filter(|value| !value.is_empty()) {
        if !LOCAL_SERVER_FLASH_ATTN_MODES.contains(&mode) {
            return Err("Local server Flash Attention setting must be auto, on, or off.".into());
        }
    }
    for (label, value) in [
        ("K", cfg.cache_type_k.as_deref()),
        ("V", cfg.cache_type_v.as_deref()),
    ] {
        if let Some(cache_type) = value.filter(|item| !item.is_empty()) {
            if !LOCAL_SERVER_CACHE_TYPES.contains(&cache_type) {
                return Err(format!(
                    "Local server KV cache type ({label}) is not a supported ggml type."
                ));
            }
        }
    }
    if cfg.n_cpu_moe.is_some_and(|layers| layers > 999) {
        return Err("Local server CPU MoE layer count must be between 0 and 999.".into());
    }
    if cfg.moe_cache_mib.is_some_and(|mib| mib > MAX_MOE_CACHE_MIB) {
        return Err("Local server MoE cache MiB setting is out of range.".into());
    }
    if cfg.batch_size.is_some_and(|size| !(1..=8192).contains(&size)) {
        return Err("Local server batch size must be between 1 and 8192.".into());
    }
    for path in [&cfg.executable_path, &cfg.model_path] {
        if path.len() > 32768
            || path.chars().any(char::is_control)
            || (!path.is_empty() && !Path::new(path).is_absolute())
        {
            return Err(
                "Local server paths must be absolute and contain no control characters.".into(),
            );
        }
    }
    if cfg.extra_shards.len() > MAX_EXTRA_SHARDS {
        return Err("Local server allows at most 16 extra GGUF shard paths.".into());
    }
    for shard in &cfg.extra_shards {
        let valid_ext = Path::new(shard)
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|value| value.eq_ignore_ascii_case("gguf"));
        if shard.is_empty()
            || shard.len() > 32768
            || shard.chars().any(char::is_control)
            || shard.contains(',')
            || !Path::new(shard).is_absolute()
            || !valid_ext
        {
            return Err(
                "Local server extra shard paths must be absolute .gguf file paths without commas or control characters."
                    .into(),
            );
        }
    }
    if cfg.auto_start && (cfg.executable_path.is_empty() || cfg.model_path.is_empty()) {
        return Err(
            "Choose a llama-server executable and GGUF model before enabling automatic startup."
                .into(),
        );
    }
    Ok(())
}

pub(crate) fn build_args(settings: &Settings, host: &str, port: u16) -> Vec<String> {
    let cfg = &settings.local_server;
    let mut args = vec![
        "--model".into(),
        cfg.model_path.clone(),
        "--host".into(),
        host.to_owned(),
        "--port".into(),
        port.to_string(),
        "--ctx-size".into(),
        cfg.context_size.to_string(),
        "--n-gpu-layers".into(),
        cfg.gpu_layers.to_string(),
        "--parallel".into(),
        "1".into(),
        "--alias".into(),
        settings.local_correction_model.trim().to_owned(),
    ];
    if let Some(mode) = cfg.flash_attn.as_deref().filter(|value| !value.is_empty()) {
        args.push("--flash-attn".into());
        args.push(mode.to_owned());
    }
    if let Some(cache_k) = cfg.cache_type_k.as_deref().filter(|value| !value.is_empty()) {
        args.push("--cache-type-k".into());
        args.push(cache_k.to_owned());
    }
    if let Some(cache_v) = cfg.cache_type_v.as_deref().filter(|value| !value.is_empty()) {
        args.push("--cache-type-v".into());
        args.push(cache_v.to_owned());
    }
    if cfg.cpu_moe {
        args.push("-cmoe".into());
    }
    if let Some(layers) = cfg.n_cpu_moe {
        args.push("-ncmoe".into());
        args.push(layers.to_string());
    }
    if let Some(mib) = cfg.moe_cache_mib {
        args.push("--moe-cache-mib".into());
        args.push(mib.to_string());
    }
    if cfg.moe_cache_fit {
        args.push("--moe-cache-fit".into());
    }
    if cfg.lazy_mode {
        args.push("-lzm".into());
        args.push("on".into());
    }
    if let Some(batch_size) = cfg.batch_size {
        args.push("-b".into());
        args.push(batch_size.to_string());
        args.push("-ub".into());
        args.push(batch_size.to_string());
    }
    if !cfg.extra_shards.is_empty() {
        args.push("--shard".into());
        args.push(cfg.extra_shards.join(","));
    }
    if cfg.reasoning_off {
        args.push("--reasoning".into());
        args.push("off".into());
    }
    args
}

fn address(settings: &Settings) -> Result<(String, u16), String> {
    let url = crate::correction::local_chat_completions_url(&settings.local_correction_base_url)
        .map_err(|_| "Local server needs a numeric loopback HTTP URL ending in /v1.".to_owned())?;
    if url.scheme() != "http" || url.path() != "/v1/chat/completions" {
        return Err("Local server needs a numeric loopback HTTP URL ending in /v1.".into());
    }
    let host = url.host_str().unwrap().trim_matches(['[', ']']).to_owned();
    Ok((host, url.port_or_known_default().unwrap()))
}

impl Manager {
    async fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
            let _ = child.wait().await;
        }
        self.identity = None;
        self.ready_ms = None;
    }
    fn status(&mut self) -> ServerStatus {
        let running = self
            .child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(None)));
        if !running {
            self.child = None;
            self.identity = None;
            self.ready_ms = None;
        }
        ServerStatus {
            state: if running && self.ready_ms.is_some() {
                "ready"
            } else if running {
                "starting"
            } else {
                "stopped"
            },
            pid: self.child.as_ref().and_then(Child::id),
            ready_ms: self.ready_ms,
        }
    }
    async fn start(
        &mut self,
        settings: &Settings,
        cancel: &watch::Receiver<bool>,
        generation: u64,
    ) -> Result<ServerStatus, String> {
        validate(settings)?;
        let cfg = &settings.local_server;
        let (host, port) = address(settings)?;
        let executable = Path::new(&cfg.executable_path);
        let model = Path::new(&cfg.model_path);
        if !executable.is_file()
            || !matches!(
                executable.file_name().and_then(|name| name.to_str()),
                Some("llama-server.exe" | "llama-server")
            )
            || !model.is_file()
            || model
                .extension()
                .and_then(|value| value.to_str())
                .is_none_or(|value| !value.eq_ignore_ascii_case("gguf"))
        {
            return Err("Choose an existing llama-server executable and GGUF model. No files are downloaded automatically.".into());
        }
        if cfg
            .extra_shards
            .iter()
            .any(|shard| !Path::new(shard).is_file())
        {
            return Err(
                "Choose existing GGUF files for every extra shard path. No files are downloaded automatically."
                    .into(),
            );
        }
        let args = build_args(settings, &host, port);
        let identity = serde_json::to_string(&(&cfg.executable_path, &args))
            .map_err(|_| "Local server configuration is invalid.")?;
        if self.status().state == "ready" {
            if self.identity.as_deref() == Some(&identity) {
                return Ok(self.status());
            }
            return Err("Stop the owned local server before changing its configuration.".into());
        }
        if *cancel.borrow() || STOP_GENERATION.load(Ordering::SeqCst) != generation {
            return Err("Local server startup was cancelled.".into());
        }
        let socket: std::net::SocketAddr = format!(
            "{}:{port}",
            if host.contains(':') {
                format!("[{host}]")
            } else {
                host.clone()
            }
        )
        .parse()
        .map_err(|_| "Local server address is invalid.")?;
        // Never attach to or stop an externally operated server on this port.
        let probe = std::net::TcpListener::bind(socket).map_err(|_| "The local server port is already in use. Choose another port or use the existing server without automatic startup.")?;
        drop(probe);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_millis(500))
            .build()
            .map_err(|_| "Local server readiness checks are unavailable.")?;
        let mut command = Command::new(executable);
        command
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        #[cfg(target_os = "windows")]
        command.creation_flags(0x08000000);
        let child = command.spawn().map_err(|_| {
            "The local server could not start. Check the executable and its runtime libraries."
        })?;
        self.child = Some(child);
        self.identity = Some(identity);
        let started = Instant::now();
        let health = format!("http://{}/health", socket);
        let result = loop {
            if *cancel.borrow() || STOP_GENERATION.load(Ordering::SeqCst) != generation {
                break Err("Local server startup was cancelled.".to_owned());
            }
            if self
                .child
                .as_mut()
                .is_none_or(|child| !matches!(child.try_wait(), Ok(None)))
            {
                break Err("The local server exited before becoming ready. Check the model, GPU memory and runtime libraries.".to_owned());
            }
            if let Ok(response) = client.get(&health).send().await {
                if response.status().is_success()
                    && response
                        .json::<serde_json::Value>()
                        .await
                        .ok()
                        .is_some_and(|value| value["status"] == "ok")
                    && self
                        .child
                        .as_mut()
                        .is_some_and(|child| matches!(child.try_wait(), Ok(None)))
                {
                    self.ready_ms = Some(started.elapsed().as_millis() as u64);
                    break Ok(self.status());
                }
            }
            if started.elapsed() >= Duration::from_secs(120) {
                break Err("The local server did not become ready in time. Check the model and available memory.".to_owned());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        if result.is_err() {
            self.stop().await;
        }
        result
    }
}

pub(crate) async fn start(
    settings: &Settings,
    mut cancel: watch::Receiver<bool>,
) -> Result<ServerStatus, String> {
    let generation = STOP_GENERATION.load(Ordering::SeqCst);
    let mut guard = tokio::select! {
        guard = manager().lock() => guard,
        _ = async {
            loop {
                if *cancel.borrow() { return; }
                if cancel.changed().await.is_err() { std::future::pending::<()>().await; }
            }
        } => return Err("Local server startup was cancelled.".into()),
    };
    guard.start(settings, &cancel, generation).await
}
pub(crate) async fn status() -> ServerStatus {
    manager().lock().await.status()
}
pub(crate) async fn stop() {
    STOP_GENERATION.fetch_add(1, Ordering::SeqCst);
    manager().lock().await.stop().await;
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct LocalEndpointProbe {
    pub reachable: bool,
    pub latency_ms: Option<u64>,
    pub models: Vec<String>,
    pub error: Option<String>,
}

const PROBE_MODELS_BODY_LIMIT: usize = 64 * 1024;
const PROBE_HEALTH_BODY_LIMIT: usize = 16 * 1024;
const PROBE_MAX_MODELS: usize = 32;
const PROBE_MAX_MODEL_ID_LEN: usize = 128;

/// Read-only reachability check and model discovery for a numeric-loopback
/// OpenAI-compatible server. Transport errors are never surfaced verbatim.
pub(crate) async fn probe_endpoint(base_url: &str) -> LocalEndpointProbe {
    let failed = |error: Option<String>| LocalEndpointProbe {
        reachable: false,
        latency_ms: None,
        models: Vec::new(),
        error,
    };
    let Some(chat_url) = crate::correction::local_chat_completions_url(base_url)
        .ok()
        .filter(|url| url.path().ends_with("/v1/chat/completions"))
    else {
        return failed(Some("Use a numeric loopback URL ending in /v1.".into()));
    };
    let mut models_url = chat_url.clone();
    let models_path = format!(
        "{}/models",
        chat_url.path().trim_end_matches("/chat/completions")
    );
    models_url.set_path(&models_path);
    let mut health_url = chat_url;
    health_url.set_path("/health");
    let Ok(client) = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_millis(800))
        .timeout(Duration::from_millis(1500))
        .build()
    else {
        return failed(None);
    };
    let started = Instant::now();
    if let Ok(response) = client.get(models_url).send().await {
        if response.status().is_success() {
            let models = read_bounded(response, PROBE_MODELS_BODY_LIMIT)
                .await
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
                .map(|value| model_ids(&value))
                .unwrap_or_default();
            return LocalEndpointProbe {
                reachable: true,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                models,
                error: None,
            };
        }
    }
    if let Ok(response) = client.get(health_url).send().await {
        if response.status().is_success() {
            let _ = read_bounded(response, PROBE_HEALTH_BODY_LIMIT).await;
            return LocalEndpointProbe {
                reachable: true,
                latency_ms: Some(started.elapsed().as_millis() as u64),
                models: Vec::new(),
                error: None,
            };
        }
    }
    failed(None)
}

async fn read_bounded(mut response: reqwest::Response, limit: usize) -> Option<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return None;
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > limit {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    Some(body)
}

fn model_ids(value: &serde_json::Value) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    for id in value["data"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry["id"].as_str())
    {
        let id = id.trim();
        if id.is_empty()
            || id.len() > PROBE_MAX_MODEL_ID_LEN
            || id.chars().any(char::is_control)
            || models.iter().any(|known| known == id)
        {
            continue;
        }
        models.push(id.to_owned());
        if models.len() == PROBE_MAX_MODELS {
            break;
        }
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_server_requires_numeric_loopback_and_exact_api_path() {
        let mut settings = Settings::default();
        for url in ["http://127.0.0.1:8123/v1", "http://[::1]:8123/v1"] {
            settings.local_correction_base_url = url.into();
            assert!(address(&settings).is_ok());
        }
        for url in [
            "http://localhost:8123/v1",
            "https://127.0.0.1/v1",
            "http://192.168.1.2/v1",
            "http://127.0.0.1/other",
        ] {
            settings.local_correction_base_url = url.into();
            assert!(address(&settings).is_err(), "{url}");
        }
        settings.local_server.auto_start = true;
        assert!(validate(&settings).is_err());
        settings.local_server.auto_start = false;
        settings.local_server.context_size = 1;
        assert!(validate(&settings).is_err());
    }

    #[test]
    fn moe_and_ple_flags_are_validated_and_emitted_in_argv() {
        let mut settings = Settings {
            local_correction_model: "Qwen4-35B-A3B".into(),
            ..Settings::default()
        };
        let abs_model = if cfg!(windows) {
            r"C:\models\Qwen4-35B-A3B-Q4_K_M.gguf"
        } else {
            "/models/Qwen4-35B-A3B-Q4_K_M.gguf"
        };
        let abs_ple = if cfg!(windows) {
            r"C:\models\Qwen4-35B-A3B-ple-Q4_0.gguf"
        } else {
            "/models/Qwen4-35B-A3B-ple-Q4_0.gguf"
        };
        settings.local_server.model_path = abs_model.into();
        settings.local_server.gpu_layers = 99;
        settings.local_server.flash_attn = Some("on".into());
        settings.local_server.cache_type_k = Some("q8_0".into());
        settings.local_server.cache_type_v = Some("q4_0".into());
        settings.local_server.n_cpu_moe = Some(28);
        settings.local_server.moe_cache_mib = Some(6144);
        settings.local_server.moe_cache_fit = true;
        settings.local_server.extra_shards = vec![abs_ple.into()];
        settings.local_server.reasoning_off = true;
        assert!(validate(&settings).is_ok());

        let args = build_args(&settings, "127.0.0.1", 8080);
        assert_eq!(
            args,
            vec![
                "--model",
                abs_model,
                "--host",
                "127.0.0.1",
                "--port",
                "8080",
                "--ctx-size",
                "4096",
                "--n-gpu-layers",
                "99",
                "--parallel",
                "1",
                "--alias",
                "Qwen4-35B-A3B",
                "--flash-attn",
                "on",
                "--cache-type-k",
                "q8_0",
                "--cache-type-v",
                "q4_0",
                "-ncmoe",
                "28",
                "--moe-cache-mib",
                "6144",
                "--moe-cache-fit",
                "--shard",
                abs_ple,
                "--reasoning",
                "off",
            ]
        );
    }

    #[test]
    fn moe_validation_rejects_disallowed_values_and_unsafe_shards() {
        let mut settings = Settings::default();
        settings.local_server.flash_attn = Some("invalid".into());
        assert!(validate(&settings).is_err());

        settings.local_server.flash_attn = Some("auto".into());
        settings.local_server.cache_type_k = Some("iq2_xxs".into());
        assert!(validate(&settings).is_err());

        settings.local_server.cache_type_k = Some("q8_0".into());
        settings.local_server.cache_type_v = Some("bad".into());
        assert!(validate(&settings).is_err());

        settings.local_server.cache_type_v = None;
        settings.local_server.n_cpu_moe = Some(1000);
        assert!(validate(&settings).is_err());

        settings.local_server.n_cpu_moe = Some(24);
        settings.local_server.moe_cache_mib = Some(MAX_MOE_CACHE_MIB + 1);
        assert!(validate(&settings).is_err());

        settings.local_server.moe_cache_mib = None;
        for bad_shard in [
            "relative.gguf",
            if cfg!(windows) {
                r"C:\models\not-a-gguf.bin"
            } else {
                "/models/not-a-gguf.bin"
            },
            if cfg!(windows) {
                r"C:\models\a,b.gguf"
            } else {
                "/models/a,b.gguf"
            },
            if cfg!(windows) {
                "C:\\models\\bad\n.gguf"
            } else {
                "/models/bad\n.gguf"
            },
        ] {
            settings.local_server.extra_shards = vec![bad_shard.into()];
            assert!(validate(&settings).is_err(), "{bad_shard:?}");
        }
    }

    #[test]
    fn legacy_local_server_config_deserializes_with_safe_defaults() {
        let legacy = serde_json::json!({
            "executablePath": "",
            "modelPath": "",
            "autoStart": false,
            "contextSize": 4096,
            "gpuLayers": 0
        });
        let parsed: crate::types::LocalServerConfig = serde_json::from_value(legacy).unwrap();
        assert_eq!(parsed, crate::types::LocalServerConfig::default());
        assert_eq!(parsed.flash_attn, None);
        assert_eq!(parsed.cache_type_k, None);
        assert_eq!(parsed.cache_type_v, None);
        assert!(!parsed.cpu_moe);
        assert_eq!(parsed.n_cpu_moe, None);
        assert_eq!(parsed.moe_cache_mib, None);
        assert!(!parsed.moe_cache_fit);
        assert!(!parsed.lazy_mode);
        assert_eq!(parsed.batch_size, None);
        assert!(parsed.extra_shards.is_empty());
        assert!(!parsed.reasoning_off);
    }

    #[test]
    fn rtx_3060_zero_oom_flags_are_validated_and_emitted() {
        let mut settings = Settings::default();
        settings.local_server.cpu_moe = true;
        settings.local_server.moe_cache_mib = Some(6144);
        settings.local_server.lazy_mode = true;
        settings.local_server.batch_size = Some(512);
        assert!(validate(&settings).is_ok());

        let args = build_args(&settings, "127.0.0.1", 8080);
        assert!(args.contains(&"-cmoe".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-lzm", "on"]));
        assert!(args.windows(2).any(|w| w == ["-b", "512"]));
        assert!(args.windows(2).any(|w| w == ["-ub", "512"]));

        settings.local_server.batch_size = Some(0);
        assert!(validate(&settings).is_err());
        settings.local_server.batch_size = Some(8193);
        assert!(validate(&settings).is_err());
    }

    #[tokio::test]
    async fn missing_runtime_is_recoverable_and_stop_owns_no_external_process() {
        let mut manager = Manager::default();
        let (_sender, cancel) = watch::channel(false);
        assert!(manager
            .start(
                &Settings::default(),
                &cancel,
                STOP_GENERATION.load(Ordering::SeqCst)
            )
            .await
            .is_err());
        assert_eq!(manager.status().state, "stopped");
        assert!(manager.child.is_none());
        manager.stop().await;
        assert!(manager.status().pid.is_none());
    }

    /// Serves `connections` requests, answering each by exact request path.
    fn serve_probe(
        routes: &'static [(&'static str, &'static str, &'static str)],
        connections: usize,
    ) -> (u16, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = server.local_addr().unwrap().port();
        let handler = std::thread::spawn(move || {
            let mut paths = Vec::new();
            for _ in 0..connections {
                let (mut socket, _) = server.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 4096];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = socket.read(&mut buffer).unwrap();
                    assert!(count > 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                let head = String::from_utf8_lossy(&request).into_owned();
                let path = head.split_whitespace().nth(1).unwrap_or_default().to_owned();
                assert!(head.starts_with("GET "), "{head}");
                let (status, body) = routes
                    .iter()
                    .find(|(route, _, _)| *route == path)
                    .map(|(_, status, body)| (*status, *body))
                    .unwrap_or(("404 Not Found", ""));
                socket
                    .write_all(
                        format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .unwrap();
                paths.push(path);
            }
            paths
        });
        (port, handler)
    }

    #[tokio::test]
    async fn probe_rejects_non_loopback_and_malformed_urls_without_network() {
        for url in [
            "http://localhost:8087/v1",
            "http://example.com/v1",
            "http://192.0.2.1:8087/v1",
            "ftp://127.0.0.1:8087/v1",
            "http://127.0.0.1:8087/v1?x=1",
        ] {
            let started = Instant::now();
            let probe = probe_endpoint(url).await;
            assert!(started.elapsed() < Duration::from_millis(100), "{url}");
            assert!(!probe.reachable, "{url}");
            assert_eq!(probe.latency_ms, None, "{url}");
            assert!(probe.models.is_empty(), "{url}");
            assert!(probe.error.is_some(), "{url}");
        }
    }

    #[tokio::test]
    async fn probe_lists_sanitized_deduplicated_model_ids() {
        static ROUTES: &[(&str, &str, &str)] = &[(
            "/v1/models",
            "200 OK",
            r#"{"object":"list","data":[{"id":"gemma-4-26b-a4b-it"},{"id":"gemma-4-26b-a4b-it"},{"id":"bad\nid"},{"id":"edama-petit"}]}"#,
        )];
        let (port, handler) = serve_probe(ROUTES, 1);
        let probe = probe_endpoint(&format!("http://127.0.0.1:{port}/v1")).await;
        assert_eq!(handler.join().unwrap(), vec!["/v1/models"]);
        assert!(probe.reachable);
        assert!(probe.latency_ms.is_some());
        assert_eq!(probe.models, vec!["gemma-4-26b-a4b-it", "edama-petit"]);
        assert_eq!(probe.error, None);
    }

    #[tokio::test]
    async fn probe_falls_back_to_health_when_models_is_missing() {
        static ROUTES: &[(&str, &str, &str)] = &[
            ("/v1/models", "404 Not Found", ""),
            ("/health", "200 OK", r#"{"status":"ok"}"#),
        ];
        let (port, handler) = serve_probe(ROUTES, 2);
        let probe = probe_endpoint(&format!("http://127.0.0.1:{port}/v1")).await;
        assert_eq!(handler.join().unwrap(), vec!["/v1/models", "/health"]);
        assert!(probe.reachable);
        assert!(probe.latency_ms.is_some());
        assert!(probe.models.is_empty());
        assert_eq!(probe.error, None);
    }

    #[tokio::test]
    async fn probe_reports_unreachable_loopback_port_without_raw_error() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let probe = probe_endpoint(&format!("http://127.0.0.1:{port}/v1")).await;
        assert_eq!(
            probe,
            LocalEndpointProbe {
                reachable: false,
                latency_ms: None,
                models: Vec::new(),
                error: None,
            }
        );
    }
}
