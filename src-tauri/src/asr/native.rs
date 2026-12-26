//! Direct child-process adapter for speech.cpp's public JSONL v4 protocol.
//! The desktop supervisor still owns cancellation, timeouts and process reaping.

use super::{
    AsrError, WorkerCommand, WorkerError, PROTOCOL_VERSION, REQUEST_WRITE_TIMEOUT, WAV_HEADER_BYTES,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    fs,
    future::Future,
    io,
    path::{Path, PathBuf},
    sync::OnceLock,
};
use tokio::{io::AsyncWriteExt, process::ChildStdin};

pub(super) mod artifacts;
mod download;
pub(crate) mod speech_gate;
#[cfg(all(test, windows, target_arch = "x86_64"))]
mod tests;

const VERSION: &str = "0.20.0";
const MODEL_ID: &str = "haas-ja-v1.5";
/// ggml loads its Vulkan and CPU backends from DLLs beside the executable, so
/// every file is verified before the worker starts.
const RUNTIME_FILES: [(&str, &str); 14] = [
    (
        "speech.exe",
        "2c8a1399d440f9d442f7177f0d5c8f7617f84362de9bcd2f684d16215706a7c9",
    ),
    (
        "speech.dll",
        "7a5fe06359b6e7e3c06aee60c57faa1ffa87f7cd5ad330f5a8b8df320d9543df",
    ),
    (
        "ggml.dll",
        "cdcb2607487b50c45b54e9568202cc1e1cd7adbfbe28c3ee8dd3d9ae32f44883",
    ),
    (
        "ggml-base.dll",
        "3329a7a8663d449446838387cd104c6080b6585fda2b99d6aa434f6dfd5d4c8a",
    ),
    (
        "ggml-vulkan.dll",
        "fa2a696e1e0683fff3b735e0e27f57632ff1dc9cf460968f3954afd1732bb4b0",
    ),
    (
        "ggml-cpu-alderlake.dll",
        "c9b178b9122a6b4d3ae3c1a8d558b9659f93ede8f483e937e77db4e008fb3f70",
    ),
    (
        "ggml-cpu-cannonlake.dll",
        "79bc65e77f826b2771dedfb1eaf6feaf81d73c1181474565e61c2178948fd3f7",
    ),
    (
        "ggml-cpu-cascadelake.dll",
        "18fb2b0806ffd894595b4e614ac8f4da28cbb1c97ea0b498a7da404a24035b4b",
    ),
    (
        "ggml-cpu-haswell.dll",
        "81a29e216edd88d2e8999473472ee2ea994000099a11a2ea3c62678630ebc6b3",
    ),
    (
        "ggml-cpu-icelake.dll",
        "8ee1f03110723876aaf8efe2ddc9029d9d008b1b60466bab565ea87ae2f09230",
    ),
    (
        "ggml-cpu-sandybridge.dll",
        "4fad157dcdc7e77a097987292120dcf2b8688a41d808ca3be9d3c3cdbcaaf483",
    ),
    (
        "ggml-cpu-skylakex.dll",
        "a6d3741f94e5321c4a59a3c7e22e91b801b9980aa8149868d1e2db685a759a30",
    ),
    (
        "ggml-cpu-sse42.dll",
        "e795bdbc6da423d031d4bebbb829502aba15782be3ffdac921210987569f74ea",
    ),
    (
        "ggml-cpu-x64.dll",
        "716613751e8eef9f1af0fd86f8ddac219e6a2c930ed7836651b9559cf4929935",
    ),
];
/// Position of the model in `Speech::artifacts`, among the runtime files. The
/// model download reads the same position.
const MODEL_ARTIFACT: usize = 2;
const MAX_WAV_BYTES: u64 = 48_000_044;
const CHUNK_BYTES: usize = 8192;
static BUNDLED_RUNTIME: OnceLock<PathBuf> = OnceLock::new();

pub(crate) fn register_bundled_runtime(resources: &Path) {
    let runtime = resources
        .join("speech-cpp")
        .join(format!("runtime-{VERSION}"));
    if cfg!(windows) && runtime.is_dir() {
        let _ = BUNDLED_RUNTIME.set(runtime);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Speech {
    artifacts: Vec<(PathBuf, &'static str)>,
    device: &'static str,
    /// Whether a failed Vulkan start may be retried once on the CPU.
    cpu_fallback: bool,
    model_id: &'static str,
    model_size: u64,
    japanese_only: bool,
    accepts_prompt: bool,
    accepts_keywords: bool,
    transcript_mode: Option<&'static str>,
    chunk_size_ms: Option<u16>,
    focus_voice: Option<String>,
    bundled_runtime: bool,
    cache_home: PathBuf,
    offline_only: bool,
}

fn absolutize_path(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        Some(path.to_path_buf())
    } else {
        Some(std::env::current_dir().ok()?.join(path))
    }
}

pub(crate) fn resolve_focus_voice_path(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return None;
    }
    let path = Path::new(trimmed);
    let valid_ext = path
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| ext.eq_ignore_ascii_case("wav") || ext.eq_ignore_ascii_case("gguf"));
    if !valid_ext {
        return None;
    }
    let resolved = absolutize_path(path)?;
    let resolved_str = resolved.to_str()?;
    fs::metadata(&resolved)
        .ok()
        .is_some_and(|meta| meta.is_file())
        .then(|| resolved_str.to_owned())
}

/// The device the native worker starts on, and whether a failed Vulkan start
/// may fall back to the CPU. `None` selects the Python adapter.
fn select_device(
    choice: Option<&str>,
    settings: &crate::types::Settings,
) -> Option<(&'static str, bool)> {
    // The local decision model of automatic voice mode is served by the Python
    // worker only, so it also overrides a pinned device.
    if settings.automatic_voice_mode {
        return None;
    }
    match choice {
        Some("0" | "off" | "python") => None,
        Some("cpu") => Some(("CPU", false)),
        Some("vulkan") => Some(("Vulkan0", false)),
        _ if settings.asr_device == Some(crate::types::AsrDevice::Cpu) => Some(("CPU", false)),
        _ => Some(("Vulkan0", true)),
    }
}

/// The native worker is the default for pinned Q8_0 models on Windows x64.
/// `ASR_NATIVE_SPEECH_CPP` pins its device or opts out to the Python adapter;
/// automatic voice mode always uses the Python adapter.
pub(crate) fn command(settings: &crate::types::Settings) -> Option<WorkerCommand> {
    let choice = crate::environment::value_os("ASR_NATIVE_SPEECH_CPP");
    command_for(
        choice.as_deref().and_then(std::ffi::OsStr::to_str),
        settings,
    )
}

pub(crate) fn command_for(
    choice: Option<&str>,
    settings: &crate::types::Settings,
) -> Option<WorkerCommand> {
    if !crate::types::SPEECH_CPP_SUPPORTED || settings.asr_backend != "speech-cpp" {
        return None;
    }
    let model_id = settings
        .model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(MODEL_ID);
    let (device, cpu_fallback) = select_device(choice, settings)?;
    let home = crate::model_catalog::speech_cpp_home()?;
    let model = crate::model_catalog::pinned_model("speech-cpp", model_id)?;
    if model.weight_format.as_deref() != Some("Q8_0")
        || !model.inference.iter().any(|kind| kind == "batch")
    {
        return None;
    }
    let japanese_only = match model.language_scope.as_deref()? {
        "japanese_only" => true,
        "multilingual" => false,
        _ => return None,
    };
    let accepts_prompt = model.vocabulary.as_deref() == Some("prompt");
    let source = model.source.as_ref()?;
    let model_id = model.model_id.as_deref()?;
    let is_haas = model_id.starts_with("haas-");
    let is_haas_v15 = model_id == "haas-ja-v1.5";
    let accepts_keywords = is_haas && settings.speech_cpp_custom_vocab_boost;
    let transcript_mode =
        (is_haas_v15 && settings.speech_cpp_transcript_mode == "intended").then_some("intended");
    let chunk_size_ms = is_haas_v15
        .then_some(settings.speech_cpp_chunk_size_ms)
        .flatten()
        .filter(|ms| (80..=160).contains(ms));
    let focus_voice_path = is_haas_v15
        .then_some(settings.speech_cpp_focus_voice_path.as_deref())
        .flatten()
        .and_then(resolve_focus_voice_path);
    let model_size = source.size_bytes?;
    let bundled_runtime = BUNDLED_RUNTIME.get();
    let runtime = bundled_runtime
        .cloned()
        .unwrap_or_else(|| home.join(format!("runtime-{VERSION}")));
    let weights = home
        .join(source.revision.as_deref()?)
        .join(source.file.as_deref()?);
    let mut artifacts: Vec<_> = RUNTIME_FILES
        .iter()
        .map(|&(name, sha256)| (runtime.join(name), sha256))
        .collect();
    artifacts.insert(MODEL_ARTIFACT, (weights.clone(), source.sha256.as_deref()?));
    let mut args = vec![
        "worker".into(),
        weights.to_str()?.into(),
        "--device".into(),
        device.into(),
    ];
    let focus_voice = focus_voice_path.map(|voice_path| {
        args.push("--add-voice".into());
        args.push(format!("focus={voice_path}"));
        "focus".to_owned()
    });
    Some(WorkerCommand {
        program: runtime.join("speech.exe"),
        args,
        env: vec![("SPEECH_NO_UPDATE_CHECK".into(), "1".into())],
        current_dir: Some(runtime),
        quantization: Some(settings.model_quantization.clone()),
        provision: None,
        source_required: false,
        native: Some(Speech {
            artifacts,
            device,
            cpu_fallback,
            model_id,
            model_size,
            japanese_only,
            accepts_prompt,
            accepts_keywords,
            transcript_mode,
            chunk_size_ms,
            focus_voice,
            bundled_runtime: bundled_runtime.is_some(),
            cache_home: home,
            offline_only: settings.offline_only,
        }),
    })
}

#[cfg(windows)]
pub(super) async fn spawn_owned(
    command: &mut tokio::process::Command,
) -> Result<(tokio::process::Child, std::os::windows::io::OwnedHandle), AsrError> {
    use std::mem::size_of;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

    let ownership_error = || {
        worker_error(
            "speech_cpp_unavailable",
            "Unable to own the native speech.cpp worker process",
        )
    };
    // SAFETY: The null descriptor gives us a non-inheritable owned handle.
    let job = unsafe {
        OwnedHandle::from_raw_handle(
            CreateJobObjectW(None, None)
                .map_err(|_| ownership_error())?
                .0,
        )
    };
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: The information pointer and size match the information class.
    unsafe {
        SetInformationJobObject(
            HANDLE(job.as_raw_handle()),
            JobObjectExtendedLimitInformation,
            (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|_| ownership_error())?;
    let mut child = command
        .creation_flags((CREATE_NO_WINDOW | CREATE_SUSPENDED).0)
        .spawn()?;
    let result = (|| {
        let process = child.raw_handle().ok_or_else(ownership_error)?;
        // SAFETY: Both handles remain live through assignment.
        unsafe { AssignProcessToJobObject(HANDLE(job.as_raw_handle()), HANDLE(process)) }
            .map_err(|_| ownership_error())?;
        resume_primary_thread(child.id().ok_or_else(ownership_error)?)
            .map_err(|_| ownership_error())
    })();
    if let Err(error) = result {
        let _ = child.kill().await;
        return Err(error);
    }
    Ok((child, job))
}

#[cfg(windows)]
fn resume_primary_thread(pid: u32) -> io::Result<()> {
    use std::mem::size_of;
    use std::os::windows::io::{FromRawHandle, OwnedHandle};
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::Threading::{
        GetProcessIdOfThread, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
        THREAD_SUSPEND_RESUME,
    };

    // std drops the primary thread handle returned by CreateProcessW. A
    // suspended child has a single thread, which Tool Help can enumerate.
    #[repr(C)]
    struct ThreadEntry {
        size: u32,
        usage: u32,
        thread_id: u32,
        owner_pid: u32,
        base_priority: i32,
        delta_priority: i32,
        flags: u32,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateToolhelp32Snapshot(flags: u32, pid: u32) -> HANDLE;
        fn Thread32First(snapshot: HANDLE, entry: *mut ThreadEntry) -> i32;
        fn Thread32Next(snapshot: HANDLE, entry: *mut ThreadEntry) -> i32;
    }
    const TH32CS_SNAPTHREAD: u32 = 4;
    // SAFETY: Tool Help initializes entries with the specified struct size.
    // Own both handles so every return path closes them.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot.is_invalid() {
            return Err(io::Error::last_os_error());
        }
        let _snapshot_owner = OwnedHandle::from_raw_handle(snapshot.0);
        let mut entry: ThreadEntry = std::mem::zeroed();
        entry.size = size_of::<ThreadEntry>() as u32;
        let mut found = Thread32First(snapshot, &mut entry);
        while found != 0 {
            if entry.owner_pid == pid {
                let thread = OpenThread(
                    THREAD_SUSPEND_RESUME | THREAD_QUERY_LIMITED_INFORMATION,
                    false,
                    entry.thread_id,
                )?;
                let _thread_owner = OwnedHandle::from_raw_handle(thread.0);
                if GetProcessIdOfThread(thread) != pid || ResumeThread(thread) != 1 {
                    return Err(io::Error::other("Unable to resume suspended worker"));
                }
                return Ok(());
            }
            entry.size = size_of::<ThreadEntry>() as u32;
            found = Thread32Next(snapshot, &mut entry);
        }
        Err(io::Error::last_os_error())
    }
}

impl Speech {
    pub(super) fn installer(&self) -> Result<WorkerCommand, AsrError> {
        if self.offline_only {
            return Err(worker_error(
                "model_not_cached",
                "Offline mode requires the model and runtime already cached",
            ));
        }
        let settings = crate::types::Settings {
            asr_backend: "speech-cpp".into(),
            model_id: Some(self.model_id.into()),
            offline_only: false,
            ..Default::default()
        };
        let mut installer = crate::python_worker_command(&settings, None);
        if installer.source_required
            && !installer
                .current_dir
                .as_ref()
                .is_some_and(|root| root.join("asr_worker/speech_cpp.py").is_file())
        {
            return Err(worker_error(
                "worker_source_missing",
                "Speech worker resources are missing",
            ));
        }
        installer.args = vec![
            "-m".into(),
            "asr_worker.speech_cpp".into(),
            "--prepare-only".into(),
        ];
        Ok(installer)
    }

    pub(super) fn cache_home(&self) -> &std::path::Path {
        &self.cache_home
    }
}

/// Builds the `speech.exe voice` command to enroll a Haas-ja-v1.5 Focus Mode
/// voiceprint (`.gguf`) from one or more reference recordings (`.wav`, 0.5–60 s).
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn voice_enroll_command(
    settings: &crate::types::Settings,
    reference_wavs: &[PathBuf],
    output_gguf: &Path,
) -> Option<WorkerCommand> {
    if !crate::types::SPEECH_CPP_SUPPORTED || reference_wavs.is_empty() {
        return None;
    }
    let home = crate::model_catalog::speech_cpp_home()?;
    let model = crate::model_catalog::pinned_model("speech-cpp", MODEL_ID)?;
    let source = model.source.as_ref()?;
    let bundled_runtime = BUNDLED_RUNTIME.get();
    let runtime = bundled_runtime
        .cloned()
        .unwrap_or_else(|| home.join(format!("runtime-{VERSION}")));
    let weights = home
        .join(source.revision.as_deref()?)
        .join(source.file.as_deref()?);
    let mut args = vec!["voice".into(), weights.to_str()?.into()];
    for wav in reference_wavs {
        let abs_wav = absolutize_path(wav)?;
        args.push(abs_wav.to_str()?.into());
    }
    let abs_out = absolutize_path(output_gguf)?;
    args.push(abs_out.to_str()?.into());
    args.push("--device".into());
    args.push("cpu".into());
    Some(WorkerCommand {
        program: runtime.join("speech.exe"),
        args,
        env: vec![("SPEECH_NO_UPDATE_CHECK".into(), "1".into())],
        current_dir: Some(runtime),
        quantization: Some(settings.model_quantization.clone()),
        provision: None,
        source_required: false,
        native: None,
    })
}

/// The same worker on the CPU, when a failed Vulkan start may fall back.
pub(super) fn cpu_fallback(command: &WorkerCommand) -> Option<WorkerCommand> {
    let speech = command
        .native
        .as_ref()
        .filter(|speech| speech.cpu_fallback)?;
    let mut fallback = command.clone();
    let device = fallback.args.iter().position(|arg| arg == "--device")? + 1;
    *fallback.args.get_mut(device)? = "CPU".into();
    fallback.native = Some(Speech {
        device: "CPU",
        cpu_fallback: false,
        ..speech.clone()
    });
    Some(fallback)
}

pub(super) struct Protocol {
    speech: Speech,
    local: Option<Vec<u8>>,
    active: Option<(u64, u64)>,
    loaded: bool,
}

impl Protocol {
    pub(super) fn ready(speech: Speech, line: &[u8]) -> Result<Self, AsrError> {
        let ready: Value = serde_json::from_slice(line).map_err(protocol_error)?;
        if ready["type"] != "ready"
            || ready["protocol"] != 4
            || ready["version"] != VERSION
            || ready["model"]["task"] != "recognition"
            || ready["model"]["device"] != speech.device
            || ready["model"]["weight_type"] != "Q8_0"
        {
            return Err(protocol_error("invalid speech.cpp readiness response"));
        }
        if let Some(voice) = &speech.focus_voice {
            if let Some(options) = ready["model"]["options"].as_array() {
                let registered = options
                    .iter()
                    .find(|option| option["name"] == "voice")
                    .and_then(|option| option["choices"].as_array())
                    .is_some_and(|choices| choices.iter().any(|choice| choice == voice));
                if !registered {
                    return Err(protocol_error(
                        "speech.cpp worker did not register the configured focus voice",
                    ));
                }
            }
        }
        Ok(Self {
            speech,
            local: None,
            active: None,
            loaded: false,
        })
    }

    pub(super) fn take_local(&mut self) -> Option<Vec<u8>> {
        self.local.take()
    }

    pub(super) async fn send(
        &mut self,
        request: &Value,
        stdin: &mut Option<ChildStdin>,
        early_reply: impl Future<Output = Result<Vec<u8>, AsrError>>,
    ) -> Result<(), AsrError> {
        let id = request["id"]
            .as_u64()
            .ok_or_else(|| protocol_error("invalid request id"))?;
        let mut reply = json!({"id": id, "ok": true});
        match request["command"].as_str() {
            Some("hello") => {
                reply["protocol_version"] = json!(PROTOCOL_VERSION);
                reply["worker_version"] = json!(env!("CARGO_PKG_VERSION"));
            }
            Some("health") => {
                reply["health"] = health(self.loaded.then_some(self.speech.device));
            }
            // The pinned file fixes the weight format. Like the Python adapter,
            // accept the load format a profile kept from another backend.
            Some("load") => self.loaded = true,
            Some("transcribe") if self.loaded => {
                let language =
                    request["language"]
                        .as_str()
                        .unwrap_or(if self.speech.japanese_only {
                            "ja"
                        } else {
                            "auto"
                        });
                if self.speech.japanese_only && !matches!(language, "auto" | "ja" | "ja-JP") {
                    self.local = Some(
                        serde_json::to_vec(&failure(
                            id,
                            "speech_cpp_language",
                            "This native speech.cpp model recognizes Japanese only",
                        ))
                        .map_err(protocol_error)?,
                    );
                    return Ok(());
                }
                let path = request["audio_path"]
                    .as_str()
                    .ok_or_else(|| protocol_error("missing WAV path"))?;
                let path = PathBuf::from(path);
                let (wav, rate) = tokio::task::spawn_blocking(move || {
                    if fs::metadata(&path)?.len() > MAX_WAV_BYTES {
                        return Err(protocol_error("WAV exceeds the native worker input limit"));
                    }
                    crate::audio::read_pcm16_wav_file(&path).map_err(protocol_error)
                })
                .await
                .map_err(|_| AsrError::Crashed)??;
                let pipe = stdin.as_mut().ok_or(AsrError::Crashed)?;
                let target = id.to_string();
                let pcm = &wav[WAV_HEADER_BYTES as usize..];
                self.active = Some((id, (pcm.len() as u64 * 500) / u64::from(rate)));
                let upload = async {
                    // Batch chunk JSON lines into 64 KiB writes to avoid a
                    // per-chunk Value allocation, write syscall, and pipe flush.
                    const BATCH_FLUSH_BYTES: usize = 64 * 1024;
                    let mut batch = String::with_capacity(BATCH_FLUSH_BYTES + CHUNK_BYTES * 2);
                    for (seq, chunk) in pcm.chunks(CHUNK_BYTES).enumerate() {
                        use std::fmt::Write as _;
                        let _ = write!(
                            batch,
                            "{{\"type\":\"chunk\",\"id\":\"{target}\",\"seq\":{seq},\"pcm\":\""
                        );
                        STANDARD.encode_string(chunk, &mut batch);
                        batch.push_str("\"}\n");
                        if batch.len() >= BATCH_FLUSH_BYTES {
                            tokio::time::timeout(
                                REQUEST_WRITE_TIMEOUT,
                                pipe.write_all(batch.as_bytes()),
                            )
                            .await
                            .map_err(|_| AsrError::Timeout)??;
                            batch.clear();
                        }
                    }
                    if !batch.is_empty() {
                        tokio::time::timeout(
                            REQUEST_WRITE_TIMEOUT,
                            pipe.write_all(batch.as_bytes()),
                        )
                        .await
                        .map_err(|_| AsrError::Timeout)??;
                    }
                    Ok::<(), AsrError>(())
                };
                tokio::select! {
                    biased;
                    response = early_reply => {
                        let line = response?;
                        let reply = self.receive(&line)?;
                        return match reply {
                            Some(reply) => match super::JsonlTranscriber::validate_response(&reply, &json!(id)) {
                                Err(error) => Err(error),
                                Ok(_) => Err(protocol_error("native transcription ended during upload")),
                            },
                            None => Err(protocol_error("unexpected native progress during upload")),
                        };
                    }
                    result = upload => result?,
                }
                let mut options =
                    json!({"type":"transcribe","id":target,"sample_rate":rate,"language":language});
                if self.speech.accepts_prompt {
                    if let Some(prompt) = request["prompt"].as_str().filter(|p| !p.is_empty()) {
                        options["prompt"] = json!(prompt);
                    }
                } else if self.speech.accepts_keywords {
                    if let Some(keywords) = request["prompt"].as_str().filter(|p| !p.is_empty()) {
                        options["keywords"] = json!(keywords);
                        options["keywords_guard"] = json!(true);
                    }
                }
                if let Some(voice) = &self.speech.focus_voice {
                    options["voice"] = json!(voice);
                }
                if let Some(mode) = self.speech.transcript_mode {
                    options["transcript_mode"] = json!(mode);
                }
                if let Some(chunk_ms) = self.speech.chunk_size_ms {
                    options["chunk_size_ms"] = json!(chunk_ms);
                }
                send(pipe, options).await?;
                return Ok(());
            }
            Some("cancel") => {
                let target = request["target_id"]
                    .as_u64()
                    .ok_or_else(|| protocol_error("invalid cancel target"))?;
                let pipe = stdin.as_mut().ok_or(AsrError::Crashed)?;
                send(pipe, json!({"type":"cancel","id":target.to_string()})).await?;
                // The target's terminal response is still drained by the supervisor.
            }
            Some("shutdown") => {
                stdin.take();
            }
            _ => {
                reply = failure(
                    id,
                    "unsupported_operation",
                    "The operation is unavailable in the native speech worker",
                )
            }
        }
        self.local = Some(serde_json::to_vec(&reply).map_err(protocol_error)?);
        Ok(())
    }

    pub(super) fn receive(&mut self, line: &[u8]) -> Result<Option<Vec<u8>>, AsrError> {
        let response: Value = serde_json::from_slice(line).map_err(protocol_error)?;
        let (id, duration) = self
            .active
            .ok_or_else(|| protocol_error("unsolicited native worker response"))?;
        if response["id"].as_str() != Some(id.to_string().as_str()) {
            return Err(protocol_error("mismatched native worker response"));
        }
        let reply = match response["type"].as_str() {
            Some("progress") => return Ok(None),
            Some("end") if response["stop"] == "complete" => {
                let text = response["text"]
                    .as_str()
                    .ok_or_else(|| protocol_error("missing native transcript"))?;
                json!({"id":id,"ok":true,"text":text,"segments":[],"model":format!("speech.cpp:{}:Q8_0", self.speech.model_id),"duration_ms":duration})
            }
            Some("end") if response["stop"] == "model_limit" => failure(
                id,
                "transcript_truncated",
                "Native speech.cpp reached its model limit",
            ),
            Some("cancelled") => failure(id, "cancelled", "Native transcription was cancelled"),
            Some("error") if response["error"]["code"] == "out_of_memory" => {
                let code = if self.speech.device == "CPU" {
                    "native_cpu_oom"
                } else {
                    "native_gpu_oom"
                };
                return Err(worker_error(code, "Native speech.cpp ran out of memory"));
            }
            Some("error") if response["error"]["code"] == "internal" => {
                return Err(AsrError::Crashed);
            }
            Some("error") => failure(
                id,
                "speech_cpp_unavailable",
                "Native speech.cpp could not transcribe this recording",
            ),
            _ => return Err(protocol_error("unexpected native worker response")),
        };
        self.active = None;
        Ok(Some(serde_json::to_vec(&reply).map_err(protocol_error)?))
    }
}

pub(super) fn health(device: Option<&str>) -> Value {
    json!({
        "backend": "speech-cpp",
        "loaded": device.is_some(),
        "pythonPath": "Not used",
        "pythonVersion": "Native worker",
        "device": device.map(|device| if device == "CPU" { "cpu" } else { "vulkan" }),
        "computeType": device.map(|_| "Q8_0"),
        "runtime": device.map(|_| format!("speech.cpp {VERSION} (native JSONL)")),
    })
}

async fn send(stdin: &mut ChildStdin, message: Value) -> Result<(), AsrError> {
    let mut encoded = serde_json::to_vec(&message).map_err(protocol_error)?;
    encoded.push(b'\n');
    tokio::time::timeout(REQUEST_WRITE_TIMEOUT, async {
        stdin.write_all(&encoded).await?;
        stdin.flush().await
    })
    .await
    .map_err(|_| AsrError::Timeout)??;
    Ok(())
}

fn protocol_error(error: impl std::fmt::Display) -> AsrError {
    AsrError::Protocol(error.to_string())
}

fn worker_error(code: &str, message: &str) -> AsrError {
    AsrError::Worker(WorkerError {
        code: code.into(),
        message: message.into(),
    })
}

fn failure(id: u64, code: &str, message: &str) -> Value {
    json!({"id": id, "ok": false, "error": {"code": code, "message": message}})
}

#[cfg(all(test, windows))]
#[tokio::test]
#[ignore = "requires the installed pinned speech.cpp cache and a public PCM fixture"]
async fn native_speech_transcribes_through_the_desktop_supervisor() {
    use super::{JsonlTranscriber, Transcriber};
    use std::time::{Duration, Instant};

    let model = std::env::var_os("ASR_NATIVE_SPEECH_MODEL")
        .map(|value| value.into_string().expect("UTF-8 native smoke model ID"))
        .unwrap_or_else(|| MODEL_ID.into());
    let online_resources =
        std::env::var_os("ASR_NATIVE_SPEECH_ONLINE_RESOURCES").map(PathBuf::from);
    if let Some(resources) = &online_resources {
        let cache = crate::model_catalog::speech_cpp_home().expect("fresh smoke cache path");
        assert!(
            std::env::var_os("ASR_SPEECH_CPP_HOME").is_some() && !cache.exists(),
            "online smoke requires an explicit, absent cache directory"
        );
        register_bundled_runtime(resources);
    }
    let settings = crate::types::Settings {
        asr_backend: "speech-cpp".into(),
        model_id: Some(model.clone()),
        model_quantization: "8bit".into(),
        offline_only: online_resources.is_none(),
        ..Default::default()
    };
    let command = command(&settings).expect("select the native route");
    let speech = command.native.as_ref().unwrap();
    if online_resources.is_some() {
        assert!(speech.uses_bundled_runtime());
    }
    let expected_model = format!("speech.cpp:{model}:Q8_0");
    let prompt = speech.accepts_prompt.then_some("安全確認");
    let load_budget = if online_resources.is_some() { 900 } else { 60 };
    let worker = JsonlTranscriber::new(
        command,
        Duration::from_secs(15),
        Duration::from_secs(load_budget),
    );
    assert!(!worker.health().await.unwrap().loaded);
    let load_started = Instant::now();
    worker.load("8bit").await.unwrap();
    let load_elapsed = load_started.elapsed();
    let health = worker.health().await.unwrap();
    assert!(health.loaded);
    assert_eq!(health.compute_type.as_deref(), Some("Q8_0"));
    eprintln!(
        "native load: model={model}, device={:?}, elapsed_ms={}",
        health.device,
        load_elapsed.as_millis()
    );
    let wav = std::env::var_os("ASR_NATIVE_SPEECH_WAV")
        .map(PathBuf::from)
        .unwrap();
    for (index, locale) in [Some("ja-JP"), None].into_iter().enumerate() {
        let (_sender, cancel) = tokio::sync::watch::channel(false);
        let started = Instant::now();
        let result = worker
            .transcribe_with_locale(&wav, prompt, locale, cancel)
            .await
            .unwrap();
        assert!(!result.text.trim().is_empty());
        assert_eq!(result.model, expected_model);
        eprintln!(
            "native recognition: request={}, elapsed_ms={}",
            index + 1,
            started.elapsed().as_millis()
        );
    }

    // Start a long request and cancel after the complete transcribe frame was
    // sent. If the peer cannot acknowledge cancellation during decoding,
    // the normal supervisor drain must reap it and allow the next take.
    let root = tempfile::tempdir().unwrap();
    let long_clip = root.path().join("cancel.wav");
    let (mut data, _) = crate::audio::read_pcm16_wav_file(&wav).unwrap();
    let header_bytes = WAV_HEADER_BYTES as usize;
    let pcm = data[header_bytes..].repeat(20);
    data.truncate(header_bytes);
    let pcm_bytes = u32::try_from(pcm.len()).unwrap();
    data[4..8].copy_from_slice(&(36 + pcm_bytes).to_le_bytes());
    data[40..44].copy_from_slice(&pcm_bytes.to_le_bytes());
    data.extend_from_slice(&pcm);
    fs::write(&long_clip, data).unwrap();

    let mut state = worker.state.clone().lock_owned().await;
    let running = state.running.as_mut().unwrap();
    let pid = running.child.id().unwrap();
    let id = worker.next_id();
    running
        .send(&json!({
            "id": id,
            "command": "transcribe",
            "audio_path": long_clip,
            "language": "ja",
        }))
        .await
        .unwrap();
    // Let decoding begin on the real worker before exercising its cancel path.
    tokio::time::sleep(Duration::from_millis(150)).await;
    worker.drain_in_background(state, json!(id), worker.interrupt.subscribe());
    let loaded = tokio::time::timeout(Duration::from_secs(10), worker.health())
        .await
        .unwrap()
        .unwrap()
        .loaded;
    if loaded {
        eprintln!("native cancel: worker drained");
    } else {
        assert!(!crate::process_is_live(pid));
        eprintln!("native cancel: unresponsive worker reaped");
    }
    let (_sender, cancel) = tokio::sync::watch::channel(false);
    let result = worker
        .transcribe_with_locale(&wav, None, Some("ja-JP"), cancel)
        .await
        .unwrap();
    assert!(!result.text.trim().is_empty());
    assert_eq!(result.model, expected_model);
    eprintln!("native cancel: next recognition succeeded");

    worker.shutdown().await.unwrap();
    assert!(!worker.health().await.unwrap().loaded);
}
