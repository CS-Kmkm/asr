//! Second opinion on a short QuietWhisper result: breath can pass the energy
//! gate and be recognized as a few characters. Silero VAD, run by the pinned
//! speech.cpp runtime, vetoes such a result when it hears no speech at all.
//! Every failure keeps the recognized text.

use super::{worker_error, AsrError, Speech, MODEL_ARTIFACT};
use crate::asr::{worker_process_command, WorkerCommand};
use serde::Deserialize;
use serde_json::Value;
use std::{
    future::Future,
    path::Path,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{io::AsyncReadExt, sync::watch, time::Instant};

const REPO: &str = "sakasegawa/silero-vad-GGUF";
const REVISION: &str = "7fcb7aa2a70c312f8579fc987b3e1cdecf9321ca";
const FILE: &str = "silero-vad-309K-v6.2-F32.gguf";
const SHA256: &str = "2fc312514e5fc4fa4ffd02b25c76a4853fa4130e8fb9777d01502183b01238cb";
const SIZE_BYTES: u64 = 1_238_624;

const MAX_DURATION: Duration = Duration::from_secs(8);
const MAX_CHARS: usize = 12;
/// Bounds file verification, process start and detection together.
const PROBE_BUDGET: Duration = Duration::from_secs(2);
const MAX_REPORT_BYTES: u64 = 64 * 1024;

static FETCHING: AtomicBool = AtomicBool::new(false);

/// Whether a take is short enough to be breath that was recognized as text.
fn is_candidate(quiet: bool, duration: Duration, text: &str) -> bool {
    quiet
        && duration <= MAX_DURATION
        && !text.trim().is_empty()
        // Whitespace and punctuation do not count.
        && text.chars().filter(|c| c.is_alphanumeric()).count() <= MAX_CHARS
}

/// `regions` is the number of detected speech regions, or `None` when the
/// detector gave no answer.
fn is_vetoed(quiet: bool, duration: Duration, text: &str, regions: Option<usize>) -> bool {
    is_candidate(quiet, duration, text) && regions == Some(0)
}

/// Polls `probe`, which starts the child process, only for a candidate.
async fn gate(
    quiet: bool,
    duration: Duration,
    text: &str,
    probe: impl Future<Output = Option<usize>>,
) -> bool {
    is_candidate(quiet, duration, text) && is_vetoed(quiet, duration, text, probe.await)
}

/// Whether the final recognition `text` of a take must be treated as no
/// speech. A quiet take without the detector model keeps its text and starts
/// a background download for later takes.
pub(crate) async fn hears_no_speech(
    settings: &crate::types::Settings,
    audio: &Path,
    duration: Duration,
    text: &str,
    cancel: watch::Receiver<bool>,
) -> bool {
    if !settings.quiet_mode {
        return false;
    }
    let Some(probe) = super::command(settings).and_then(Probe::new) else {
        return false;
    };
    if matches!(tokio::fs::try_exists(probe.model()).await, Ok(false)) {
        probe.fetch_in_background();
        return false;
    }
    gate(
        settings.quiet_mode,
        duration,
        text,
        probe.regions(audio, cancel),
    )
    .await
}

struct Probe {
    /// The native worker's runtime with the detector in the model slot.
    speech: Speech,
    command: WorkerCommand,
    budget: Duration,
}

#[derive(Deserialize)]
struct Report {
    regions: Vec<Value>,
}

impl Probe {
    fn new(worker: WorkerCommand) -> Option<Self> {
        let mut speech = worker.native.clone()?;
        let model = speech.cache_home.join(REVISION).join(FILE);
        let mut args = vec!["vad".to_owned(), model.to_str()?.to_owned()];
        args.extend(
            [
                "--format",
                "json",
                "--threshold",
                // Issue #131, dev: 0.1 stops 1 of 5 breath results, 0.2 vetoes 3% of
                // 0.5-1 s whispered fragments.
                "0.15",
                "--min-speech-duration-ms",
                "0",
                "--device",
                "cpu",
            ]
            .map(str::to_owned),
        );
        *speech.artifacts.get_mut(MODEL_ARTIFACT)? = (model, SHA256);
        speech.model_size = SIZE_BYTES;
        Some(Self {
            speech,
            command: WorkerCommand {
                args,
                // The CLI otherwise looks for newer releases online.
                env: vec![("SPEECH_NO_UPDATE_CHECK".into(), "1".into())],
                native: None,
                ..worker
            },
            budget: PROBE_BUDGET,
        })
    }

    fn model(&self) -> &Path {
        &self.speech.artifacts[MODEL_ARTIFACT].0
    }

    /// Detached, so neither recognition nor the model load waits for it.
    fn fetch_in_background(self) {
        if self.speech.offline_only || FETCHING.swap(true, Ordering::AcqRel) {
            return;
        }
        tokio::spawn(async move {
            // A failure is retried after a later quiet take.
            let _ = self.speech.fetch(REPO, REVISION, FILE, |_| ()).await;
            FETCHING.store(false, Ordering::Release);
        });
    }

    /// `None` on any failure, timeout or cancellation. Dropping the detection
    /// kills its process.
    async fn regions(&self, audio: &Path, mut cancel: watch::Receiver<bool>) -> Option<usize> {
        let cancelled = async {
            if cancel.wait_for(|cancelled| *cancelled).await.is_err() {
                // Nobody can cancel any more.
                std::future::pending::<()>().await;
            }
        };
        let deadline = Instant::now() + self.budget;
        tokio::select! {
            biased;
            () = cancelled => None,
            detected = tokio::time::timeout_at(deadline, self.detect(audio, deadline)) => {
                detected.ok()?.ok()
            }
        }
    }

    async fn detect(&self, audio: &Path, deadline: Instant) -> Result<usize, AsrError> {
        let unavailable = || worker_error("speech_gate_unavailable", "Speech detection failed");
        if !self
            .speech
            .verify_artifacts(deadline, Arc::from([]))
            .await?
        {
            return Err(unavailable());
        }
        let mut command = worker_process_command(&self.command, false);
        // The CLI names the recording on stderr.
        command
            .arg(audio)
            .stdin(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        let (mut child, _job) = super::spawn_owned(&mut command).await?;
        #[cfg(not(windows))]
        let mut child = command.spawn()?;
        let mut report = Vec::new();
        child
            .stdout
            .take()
            .ok_or(AsrError::Crashed)?
            .take(MAX_REPORT_BYTES)
            .read_to_end(&mut report)
            .await?;
        if !child.wait().await?.success() {
            return Err(unavailable());
        }
        serde_json::from_slice::<Report>(&report)
            .map(|report| report.regions.len())
            .map_err(|_| unavailable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHORT: Duration = Duration::from_secs(3);

    #[test]
    fn only_a_short_quiet_result_without_any_region_is_vetoed() {
        let veto = |duration, text, regions| is_vetoed(true, duration, text, regions);
        assert!(veto(SHORT, "はぁ", Some(0)));
        assert!(veto(MAX_DURATION, "。", Some(0)));
        assert!(!veto(SHORT, "はぁ", Some(1)));
        assert!(!veto(SHORT, "はぁ", None));
        assert!(!veto(SHORT, " \n", Some(0)));
        assert!(!veto(
            MAX_DURATION + Duration::from_millis(1),
            "はぁ",
            Some(0)
        ));
        // Twelve characters besides whitespace and punctuation.
        assert!(veto(SHORT, "はい、 そうですね。ありがとう！", Some(0)));
        assert!(!veto(SHORT, "はい、そうですね。ありがとうー", Some(0)));
        assert!(!is_vetoed(false, SHORT, "はぁ", Some(0)));
    }

    #[tokio::test]
    async fn normal_long_and_empty_takes_never_probe() {
        let long = "これは十二文字を超える長い認識結果です";
        for (quiet, duration, text) in [
            (false, SHORT, "はぁ"),
            (true, Duration::from_secs(9), "はぁ"),
            (true, SHORT, long),
            (true, SHORT, ""),
        ] {
            let probe = async { panic!("the detector was started") };
            assert!(!gate(quiet, duration, text, probe).await);
        }
        assert!(gate(true, SHORT, "はぁ", async { Some(0) }).await);
    }

    #[cfg(all(windows, target_arch = "x86_64"))]
    mod process {
        use super::*;
        use crate::asr::native::{command_for, tests::fixture};

        /// A probe whose runtime and model are the fixture's verified files.
        fn probe(root: &Path, script: &str) -> Probe {
            let mut command = fixture(root, "unused");
            let speech = command.native.take().unwrap();
            command.args = vec!["-c".into(), script.into()];
            Probe {
                speech,
                command,
                // Interpreter start can be slow on a loaded machine.
                budget: Duration::from_secs(20),
            }
        }

        async fn regions(probe: &Probe) -> Option<usize> {
            let (_sender, cancel) = watch::channel(false);
            probe.regions(Path::new("take.wav"), cancel).await
        }

        #[tokio::test]
        async fn detector_answers_are_counted_and_failures_give_none() {
            let root = tempfile::tempdir().unwrap();
            for (script, expected) in [
                (r#"print('{"file":"a","regions":[]}')"#, Some(0)),
                (
                    r#"print('{"file":"a","regions":[{"start":0,"end":1}]}')"#,
                    Some(1),
                ),
                (r#"print('{"regions":[]}'); raise SystemExit(1)"#, None),
                ("print('no speech')", None),
                ("print('{}')", None),
                ("", None),
            ] {
                assert_eq!(
                    regions(&probe(root.path(), script)).await,
                    expected,
                    "{script}"
                );
            }
        }

        #[tokio::test]
        async fn missing_or_corrupt_files_give_none() {
            let root = tempfile::tempdir().unwrap();
            let detector = probe(root.path(), r#"print('{"regions":[]}')"#);
            std::fs::write(detector.model(), b"fake wrong").unwrap();
            assert_eq!(regions(&detector).await, None);
            std::fs::remove_file(detector.model()).unwrap();
            assert_eq!(regions(&detector).await, None);

            let mut detector = probe(root.path(), "");
            detector.command.program = root.path().join("absent.exe");
            assert_eq!(regions(&detector).await, None);
        }

        #[tokio::test]
        async fn a_hanging_detector_ends_on_timeout_and_cancel() {
            let root = tempfile::tempdir().unwrap();
            let mut detector = probe(root.path(), "import time; time.sleep(60)");
            detector.budget = Duration::from_millis(300);
            let started = Instant::now();
            assert_eq!(regions(&detector).await, None);
            assert!(started.elapsed() < Duration::from_secs(10));
            detector.budget = Duration::from_secs(20);

            let (sender, cancel) = watch::channel(false);
            let started = Instant::now();
            let (result, ()) =
                tokio::join!(detector.regions(Path::new("take.wav"), cancel), async {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    sender.send(true).unwrap();
                });
            assert_eq!(result, None);
            assert!(started.elapsed() < Duration::from_secs(10));
        }

        #[test]
        fn the_probe_pins_the_detector_beside_the_worker_runtime() {
            let mut settings = crate::types::Settings {
                asr_backend: "speech-cpp".into(),
                ..Default::default()
            };
            let worker = command_for(None, &settings).unwrap();
            let probe = Probe::new(worker.clone()).unwrap();
            assert_eq!(probe.command.program, worker.program);
            assert!(probe.model().ends_with(Path::new(REVISION).join(FILE)));
            assert_eq!(probe.speech.artifacts.len(), 15);
            assert_eq!(probe.speech.artifacts[MODEL_ARTIFACT].1, SHA256);
            assert_eq!(probe.command.args[0], "vad");
            settings.asr_backend = "faster-whisper".into();
            assert!(command_for(None, &settings).is_none());
        }

        #[tokio::test]
        #[ignore = "requires the installed runtime, the Silero cache and a WAV in ASR_SPEECH_GATE_WAV"]
        async fn the_pinned_detector_reports_regions() {
            let settings = crate::types::Settings {
                asr_backend: "speech-cpp".into(),
                offline_only: true,
                ..Default::default()
            };
            let probe = Probe::new(command_for(None, &settings).unwrap()).unwrap();
            let wav = std::env::var_os("ASR_SPEECH_GATE_WAV").unwrap();
            let (_sender, cancel) = watch::channel(false);
            let started = Instant::now();
            let regions = probe.regions(Path::new(&wav), cancel).await;
            eprintln!(
                "regions={regions:?}, elapsed_ms={}",
                started.elapsed().as_millis()
            );
            assert!(regions.is_some());
        }
    }
}
