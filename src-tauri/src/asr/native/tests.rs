use super::*;
use crate::asr::{JsonlTranscriber, ModelResidency, Transcriber};
use std::{os::windows::io::AsRawHandle, time::Duration};
use tokio::{sync::watch, time::timeout};

const BOUND: Duration = Duration::from_secs(10);
const PEER: &str = r#"
import json, sys
if sys.argv[1] == "silent":
    sys.stdin.read()
    sys.exit(23)
device = sys.argv[sys.argv.index("--device") + 1]
if sys.argv[1] == "no_vulkan" and device != "CPU":
    print(json.dumps({"type":"fatal","error":{"code":"backend_unavailable"}}), flush=True)
    sys.exit(1)
print(json.dumps({"type":"ready","protocol":4,"version":"0.20.0",
    "model":{"task":"recognition","device":device,"weight_type":"Q8_0"}}), flush=True)
for line in sys.stdin:
    message = json.loads(line)
    if sys.argv[1] == "reject_upload" and message["type"] == "chunk":
        print(json.dumps({"type":"error","id":message["id"],
            "error":{"code":"invalid_chunk","padding":"x" * 65536}}), flush=True)
        # Keep both pipes open without draining the remaining upload.
        import threading
        threading.Event().wait()
    if message["type"] == "transcribe":
        if sys.argv[1] == "echo_options":
            echo = {k: message[k] for k in ("prompt", "keywords", "keywords_guard", "voice", "transcript_mode", "chunk_size_ms") if k in message}
            print(json.dumps({"type":"end","id":message["id"],"stop":"complete","text":json.dumps(echo, sort_keys=True, ensure_ascii=False)}, ensure_ascii=False), flush=True)
        else:
            print(json.dumps({"type":"end","id":message["id"],"stop":"complete","text":"restored"}), flush=True)
sys.exit(23)
"#;

pub(super) fn fixture(root: &Path, mode: &str) -> WorkerCommand {
    let mut cmd =
        WorkerCommand::python(std::env::var_os("ASR_PYTHON").unwrap_or_else(|| "python".into()));
    cmd.args = ["-u", "-c", PEER, mode, "--device", "CPU"]
        .map(Into::into)
        .into();
    const EXPECTED: &str = "1eec943f3fbf69947176e7c711415ad88a08184169f72cd31dca0ab071e14939";
    let artifacts = ["speech.exe", "speech.dll", "model.gguf"].map(|name| {
        let path = root.join(name);
        fs::write(&path, b"fake model").unwrap();
        (path, EXPECTED)
    });
    cmd.quantization = Some("8bit".into());
    cmd.native = Some(Speech {
        artifacts: artifacts.into(),
        device: "CPU",
        cpu_fallback: false,
        model_id: MODEL_ID,
        model_size: 10,
        japanese_only: true,
        accepts_prompt: false,
        accepts_keywords: true,
        transcript_mode: None,
        chunk_size_ms: None,
        focus_voice: None,
        bundled_runtime: true,
        cache_home: root.to_path_buf(),
        offline_only: true,
    });
    cmd
}

fn vulkan_fixture(root: &Path, mode: &str, cpu_fallback: bool) -> WorkerCommand {
    let mut cmd = fixture(root, mode);
    *cmd.args.last_mut().unwrap() = "Vulkan0".into();
    let speech = cmd.native.as_mut().unwrap();
    speech.device = "Vulkan0";
    speech.cpu_fallback = cpu_fallback;
    cmd
}

fn haas_settings() -> crate::types::Settings {
    crate::types::Settings {
        asr_backend: "speech-cpp".into(),
        model_id: Some(MODEL_ID.into()),
        ..Default::default()
    }
}

#[test]
fn runtime_pins_match_the_catalog() {
    let catalog: Value =
        serde_json::from_str(include_str!("../../../../src/asr-model-catalog.json")).unwrap();
    let runtime = &catalog["runtimes"]["speech-cpp"];
    assert_eq!(runtime["version"], VERSION);
    let files: serde_json::Map<_, _> = RUNTIME_FILES
        .iter()
        .map(|&(name, sha256)| (name.to_owned(), json!(sha256)))
        .collect();
    assert_eq!(files.len(), 14);
    assert_eq!(runtime["files"], Value::Object(files));
}

#[test]
fn native_is_the_default_and_verifies_every_pinned_file() {
    let command = command_for(None, &haas_settings()).unwrap();
    assert_eq!(command.args[0], "worker");
    assert_eq!(command.args[2..], ["--device", "Vulkan0"]);
    assert!(command
        .env
        .iter()
        .any(|(k, v)| k == "SPEECH_NO_UPDATE_CHECK" && v == "1"));
    let speech = command.native.unwrap();
    assert!(speech.cpu_fallback);
    assert!(speech.accepts_keywords);
    assert!(!speech.accepts_prompt);
    assert_eq!(speech.transcript_mode, None);
    assert_eq!(speech.chunk_size_ms, None);
    assert_eq!(speech.focus_voice, None);
    assert_eq!(speech.artifacts.len(), RUNTIME_FILES.len() + 1);
    let (weights, sha256) = &speech.artifacts[MODEL_ARTIFACT];
    assert!(weights.ends_with("Haas-629M-ja-v1.5-Q8_0.gguf"));
    assert_eq!(
        *sha256,
        "33e969d6609e7f511b2bdadbbe32630ce86ec68f179c9d8ee51639d07aea294b"
    );
    assert_eq!(speech.model_size, 683_840_800);
    for (name, sha256) in RUNTIME_FILES {
        assert!(speech
            .artifacts
            .iter()
            .any(|(path, expected)| path.ends_with(name) && *expected == sha256));
    }
}

#[test]
fn environment_choice_pins_the_device_or_opts_out() {
    use crate::types::AsrDevice;

    let mut settings = haas_settings();
    for choice in ["0", "off", "python"] {
        assert!(command_for(Some(choice), &settings).is_none(), "{choice}");
    }
    assert_eq!(select_device(None, &settings), Some(("Vulkan0", true)));
    settings.asr_device = Some(AsrDevice::Cuda);
    assert_eq!(select_device(None, &settings), Some(("Vulkan0", true)));
    settings.asr_device = Some(AsrDevice::Cpu);
    assert_eq!(select_device(None, &settings), Some(("CPU", false)));
    assert_eq!(
        select_device(Some("vulkan"), &settings),
        Some(("Vulkan0", false))
    );
    settings.asr_device = None;
    settings.automatic_voice_mode = true;
    for choice in [None, Some("cpu"), Some("vulkan"), Some("0")] {
        assert_eq!(select_device(choice, &settings), None, "{choice:?}");
        assert!(command_for(choice, &settings).is_none(), "{choice:?}");
    }

    settings = haas_settings();
    settings.asr_backend = "faster-whisper".into();
    assert!(command_for(Some("cpu"), &settings).is_none());
}

#[tokio::test]
async fn failed_vulkan_start_falls_back_to_the_cpu_only_when_allowed() {
    let root = tempfile::tempdir().unwrap();
    let mut command = vulkan_fixture(root.path(), "no_vulkan", true);
    // The load format of a profile saved for another backend is accepted.
    command.quantization = Some("4bit".into());
    let client = JsonlTranscriber::new(command, BOUND, BOUND);
    client.load("4bit").await.unwrap();
    let health = client.health().await.unwrap();
    assert!(health.loaded);
    assert_eq!(health.device.as_deref(), Some("cpu"));
    client.shutdown().await.unwrap();

    let command = vulkan_fixture(root.path(), "no_vulkan", false);
    let pinned = JsonlTranscriber::new(command, BOUND, BOUND);
    assert!(matches!(
        pinned.load("8bit").await,
        Err(AsrError::Protocol(_))
    ));

    let working = JsonlTranscriber::new(vulkan_fixture(root.path(), "ready", true), BOUND, BOUND);
    working.load("8bit").await.unwrap();
    assert_ne!(
        working.health().await.unwrap().device.as_deref(),
        Some("cpu")
    );
    working.shutdown().await.unwrap();
}

fn wav(root: &Path, pcm_bytes: u32) -> PathBuf {
    let path = root.join("audio.wav");
    let mut wav =
        b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\0\x7d\0\0\x02\0\x10\0data\0\0\0\0"
            .to_vec();
    wav[4..8].copy_from_slice(&(36 + pcm_bytes).to_le_bytes());
    wav[40..44].copy_from_slice(&pcm_bytes.to_le_bytes());
    wav.resize(44 + pcm_bytes as usize, 0);
    fs::write(&path, wav).unwrap();
    path
}

#[tokio::test]
async fn silent_child_hits_ready_budget_before_install_deadline() {
    let root = tempfile::tempdir().unwrap();
    let mut client = JsonlTranscriber::new(
        fixture(root.path(), "silent"),
        BOUND,
        Duration::from_secs(6 * 60 * 60),
    );
    client.native_ready_budget = Duration::from_millis(1);
    let result = timeout(BOUND, client.load("8bit")).await.unwrap();
    assert!(matches!(result, Err(AsrError::Timeout)));
    assert!(!client.health().await.unwrap().loaded);
}

async fn exit_idle_peer(client: &JsonlTranscriber) {
    let mut state = client.state.lock().await;
    let worker = state.running.as_mut().unwrap();
    drop(worker.stdin.take());
    let exit = timeout(BOUND, worker.child.wait()).await.unwrap().unwrap();
    assert_eq!(exit.code(), Some(23));
}

#[tokio::test]
async fn idle_exit_invalidates_residency_before_load_health_and_transcribe() {
    let root = tempfile::tempdir().unwrap();
    let client = JsonlTranscriber::new(fixture(root.path(), "ready"), BOUND, BOUND);
    client.load("8bit").await.unwrap();
    let residency = client.model_residency().unwrap();
    assert_eq!(*residency.borrow(), ModelResidency::Resident(1));

    exit_idle_peer(&client).await;
    client.load("8bit").await.unwrap();
    assert_eq!(*residency.borrow(), ModelResidency::Resident(2));

    exit_idle_peer(&client).await;
    assert!(!client.health().await.unwrap().loaded);
    assert_eq!(*residency.borrow(), ModelResidency::Absent);
    client.load("8bit").await.unwrap();

    exit_idle_peer(&client).await;
    let (_sender, cancel) = watch::channel(false);
    let result = client
        .transcribe(&wav(root.path(), 2), None, cancel)
        .await
        .unwrap();
    assert_eq!(result.text, "restored");
    assert_eq!(*residency.borrow(), ModelResidency::Resident(4));
    client.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_chunk_rejection_is_drained_while_upload_is_blocked() {
    let root = tempfile::tempdir().unwrap();
    let client = JsonlTranscriber::new(fixture(root.path(), "reject_upload"), BOUND, BOUND);
    client.load("8bit").await.unwrap();
    let (_sender, cancel) = watch::channel(false);
    let result = timeout(
        BOUND,
        client.transcribe(&wav(root.path(), 512 * 1024), None, cancel),
    )
    .await
    .unwrap();
    assert!(matches!(
        result,
        Err(AsrError::Worker(ref error)) if error.code == "speech_cpp_unavailable"
    ));
    assert!(!client.health().await.unwrap().loaded);
}

#[tokio::test]
async fn resumed_worker_is_owned_and_job_close_kills_it() {
    use crate::asr::worker_process_command;
    use windows::Win32::Foundation::{BOOL, HANDLE};
    use windows::Win32::System::JobObjects::IsProcessInJob;

    let root = tempfile::tempdir().unwrap();
    let cmd = fixture(root.path(), "ready");
    let (mut child, job) = spawn_owned(&mut worker_process_command(&cmd, false))
        .await
        .unwrap();
    let mut in_job = BOOL::default();
    // SAFETY: Both handles and the output parameter are live for this call.
    unsafe {
        IsProcessInJob(
            HANDLE(child.raw_handle().unwrap()),
            HANDLE(job.as_raw_handle()),
            &mut in_job,
        )
    }
    .unwrap();
    assert!(in_job.as_bool());
    let mut line = String::new();
    use tokio::io::AsyncBufReadExt;
    let mut stdout = tokio::io::BufReader::new(child.stdout.take().unwrap());
    timeout(BOUND, stdout.read_line(&mut line))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&line).unwrap()["type"],
        "ready"
    );
    assert!(child.stdin.is_some());
    assert!(child.try_wait().unwrap().is_none());
    drop(job);
    // Keep stdin open so the peer can only leave its read loop when killed.
    let _stdin = child.stdin.take().unwrap();
    timeout(BOUND, child.wait()).await.unwrap().unwrap();
}

#[test]
fn v20_protocol_capabilities_are_gated_per_model_and_setting() {
    let root = tempfile::tempdir().unwrap();
    let voice_file = root.path().join("speaker.gguf");
    fs::write(&voice_file, b"voiceprint").unwrap();

    // Haas-ja-v1.5 enables keywords, Focus Mode, transcript_mode, and chunk_size_ms.
    let mut settings = haas_settings();
    settings.speech_cpp_transcript_mode = "intended".into();
    settings.speech_cpp_chunk_size_ms = Some(120);
    settings.speech_cpp_focus_voice_path = Some(voice_file.to_string_lossy().into_owned());
    let cmd = command_for(None, &settings).unwrap();
    assert_eq!(
        cmd.args[4..],
        ["--add-voice", &format!("focus={}", voice_file.display())]
    );
    let speech = cmd.native.as_ref().unwrap();
    assert!(speech.accepts_keywords);
    assert!(!speech.accepts_prompt);
    assert_eq!(speech.transcript_mode, Some("intended"));
    assert_eq!(speech.chunk_size_ms, Some(120));
    assert_eq!(speech.focus_voice.as_deref(), Some("focus"));
    // CPU fallback preserves --add-voice and all v1.5 options.
    let fallback = cpu_fallback(&cmd).unwrap();
    assert_eq!(fallback.args[2..4], ["--device", "CPU"]);
    assert_eq!(fallback.args[4..], cmd.args[4..]);
    assert_eq!(
        fallback.native.as_ref().unwrap().focus_voice.as_deref(),
        Some("focus")
    );

    // Disabling custom vocab boost turns off accepts_keywords.
    settings.speech_cpp_custom_vocab_boost = false;
    assert!(
        !command_for(None, &settings)
            .unwrap()
            .native
            .unwrap()
            .accepts_keywords
    );
    settings.speech_cpp_custom_vocab_boost = true;

    // Missing focus voice file is gracefully ignored rather than breaking startup.
    settings.speech_cpp_focus_voice_path = Some(
        root.path()
            .join("missing.gguf")
            .to_string_lossy()
            .into_owned(),
    );
    let missing_cmd = command_for(None, &settings).unwrap();
    assert!(!missing_cmd.args.iter().any(|arg| arg == "--add-voice"));
    assert_eq!(missing_cmd.native.unwrap().focus_voice, None);
    settings.speech_cpp_focus_voice_path = Some(voice_file.to_string_lossy().into_owned());

    // Haas-ja-v1.0 accepts keywords only (no v1.5 Focus Mode, transcript_mode, or chunk_size_ms).
    settings.model_id = Some("haas-ja-v1.0".into());
    let v10 = command_for(None, &settings).unwrap();
    assert!(!v10.args.iter().any(|arg| arg == "--add-voice"));
    let v10_speech = v10.native.unwrap();
    assert!(v10_speech.accepts_keywords);
    assert!(!v10_speech.accepts_prompt);
    assert_eq!(v10_speech.transcript_mode, None);
    assert_eq!(v10_speech.chunk_size_ms, None);
    assert_eq!(v10_speech.focus_voice, None);

    // Parakeet accepts neither prompt nor keywords nor v1.5 options.
    settings.model_id = Some("parakeet-tdt_ctc-0.6b-ja".into());
    let parakeet = command_for(None, &settings).unwrap().native.unwrap();
    assert!(!parakeet.accepts_keywords);
    assert!(!parakeet.accepts_prompt);
    assert_eq!(parakeet.transcript_mode, None);
    assert_eq!(parakeet.chunk_size_ms, None);
    assert_eq!(parakeet.focus_voice, None);

    // Qwen3-ASR accepts prompt only (no keywords or v1.5 options).
    settings.model_id = Some("qwen3-asr-0.6b".into());
    let qwen = command_for(None, &settings).unwrap().native.unwrap();
    assert!(qwen.accepts_prompt);
    assert!(!qwen.accepts_keywords);
    assert_eq!(qwen.transcript_mode, None);
    assert_eq!(qwen.chunk_size_ms, None);
    assert_eq!(qwen.focus_voice, None);

    // voice_enroll_command builds `speech voice <haas-v1.5> <wav> <out.gguf> --device cpu`.
    let ref_wav = root.path().join("ref.wav");
    let out_gguf = root.path().join("enrolled.gguf");
    let enroll =
        voice_enroll_command(&settings, std::slice::from_ref(&ref_wav), &out_gguf).unwrap();
    assert_eq!(enroll.args[0], "voice");
    assert!(enroll.args[1].ends_with("Haas-629M-ja-v1.5-Q8_0.gguf"));
    assert_eq!(enroll.args[2], ref_wav.to_string_lossy());
    assert_eq!(enroll.args[3], out_gguf.to_string_lossy());
    assert_eq!(enroll.args[4..], ["--device", "cpu"]);

    // Relative paths for voice_enroll_command and resolve_focus_voice_path are
    // resolved against current_dir (since speech.exe runs with current_dir = runtime).
    let cwd = std::env::current_dir().unwrap();
    let rel_wav = PathBuf::from("rel_ref.wav");
    let rel_out = PathBuf::from("rel_out.gguf");
    let rel_enroll =
        voice_enroll_command(&settings, std::slice::from_ref(&rel_wav), &rel_out).unwrap();
    assert_eq!(rel_enroll.args[2], cwd.join(&rel_wav).to_string_lossy());
    assert_eq!(rel_enroll.args[3], cwd.join(&rel_out).to_string_lossy());
    assert!(!rel_enroll.args[2].starts_with(r"\\?\"));

    let temp_in_cwd = tempfile::Builder::new()
        .prefix(".test-focus-voice-")
        .suffix(".gguf")
        .tempfile_in(&cwd)
        .unwrap();
    let rel_name = temp_in_cwd
        .path()
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let resolved = resolve_focus_voice_path(&rel_name).unwrap();
    assert_eq!(resolved, cwd.join(&rel_name).to_string_lossy());
    assert!(!resolved.starts_with(r"\\?\"));
}

#[tokio::test]
async fn transcribe_forwards_v20_keywords_focus_mode_transcript_mode_and_chunk_size() {
    let root = tempfile::tempdir().unwrap();
    let mut cmd = fixture(root.path(), "echo_options");
    let speech = cmd.native.as_mut().unwrap();
    speech.accepts_keywords = true;
    speech.accepts_prompt = false;
    speech.transcript_mode = Some("intended");
    speech.chunk_size_ms = Some(160);
    speech.focus_voice = Some("focus".into());

    let client = JsonlTranscriber::new(cmd, BOUND, BOUND);
    client.load("8bit").await.unwrap();
    let (_sender, cancel) = watch::channel(false);
    let result = client
        .transcribe_with_locale(
            &wav(root.path(), 32),
            Some("LocalVoice=ローカルボイス\nHaas=ハース"),
            Some("ja-JP"),
            cancel,
        )
        .await
        .unwrap();
    let sent: Value = serde_json::from_str(&result.text).unwrap();
    assert_eq!(sent["keywords"], "LocalVoice=ローカルボイス\nHaas=ハース");
    assert_eq!(sent["keywords_guard"], true);
    assert_eq!(sent["voice"], "focus");
    assert_eq!(sent["transcript_mode"], "intended");
    assert_eq!(sent["chunk_size_ms"], 160);
    assert!(sent.get("prompt").is_none());
    client.shutdown().await.unwrap();
}
