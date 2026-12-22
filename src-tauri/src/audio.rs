//! Microphone capture, deterministic audio preprocessing, and WAV artifact creation.
//!
//! The CPAL backend is intentionally Windows-only. This lets non-Windows CI exercise
//! the DSP and lifecycle code without requiring native ALSA development packages.

mod dsp;
#[cfg(all(test, target_os = "windows"))]
mod hotplug_test;
pub(crate) mod spool;
mod vad;
mod wav;

#[cfg(test)]
pub use dsp::enhance_audio;
pub use dsp::meter;
use dsp::resample_linear_owned;
pub(crate) use dsp::StreamingResampler;
#[cfg(test)]
pub use dsp::{interleaved_to_mono, resample_linear};
#[cfg(test)]
pub use vad::VoiceActivityDetector;
pub(crate) use vad::{DualFeatureVad, FrameActivity};
pub use vad::{EnergyVad, EnergyVadConfig, VadAnalysis};
pub(crate) use wav::{read_pcm16_wav, read_pcm16_wav_file};
use wav::{temporary_wav_path, write_pcm16_wav};

use serde::Serialize;
use std::fmt;
use std::fs;
use std::future::Future;
use std::io;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::pin::Pin;
#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(target_os = "windows")]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
#[cfg(target_os = "windows")]
use std::thread;
use std::time::Duration;

pub const TARGET_SAMPLE_RATE: u32 = 24_000;

/// Prefix used for persisted device selections. CPAL does not expose the
/// underlying WASAPI endpoint ID, so the friendly name is the most stable
/// identifier available through its public API. In particular, unlike the old
/// `<enumeration index>:<name>` format, this survives device reordering after a
/// reboot or Bluetooth reconnect.
const DEVICE_NAME_ID_PREFIX: &str = "name:";

/// Default amount of audio retained ahead of a hotkey press so the leading edge
/// of speech is never clipped by stream warm-up latency.
pub const DEFAULT_PREROLL: Duration = Duration::from_millis(300);
#[cfg(target_os = "windows")]
const REOPEN_WINDOW: Duration = Duration::from_secs(3);
#[cfg(target_os = "windows")]
const MAX_REOPEN_RATE: u32 = 384_000;

pub type AudioFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T, AudioError>> + Send + 'a>>;

/// Capture lifecycle contract used by commands and mock implementations.
pub trait AudioCapture: Send {
    fn list_devices(&self) -> AudioFuture<'_, Vec<AudioDevice>>;
    /// Pre-arm the input stream so samples flow into the preroll ring before a
    /// recording starts. Idempotent: a no-op when already armed or capturing.
    fn arm(&mut self, config: CaptureConfig) -> AudioFuture<'_, ()>;
    /// Release a previously armed stream. Idempotent and a no-op while capturing.
    fn disarm(&mut self) -> AudioFuture<'_, ()>;
    fn start(&mut self, config: CaptureConfig) -> AudioFuture<'_, ()>;
    /// Copy current audio without stopping or consuming the recording buffer.
    fn snapshot(&self, since: Duration) -> Result<AudioSnapshot, AudioError>;
    /// How much audio follows `since`, with a copy of only the raw audio
    /// after `new_from`, so a caller can decide whether a full `snapshot` is
    /// worth taking. `None` when the capture cannot tell; the caller then
    /// takes the snapshot as usual.
    fn probe(&self, since: Duration, new_from: Duration) -> Result<Option<AudioProbe>, AudioError> {
        let _ = (since, new_from);
        Ok(None)
    }
    /// Asks the recording in progress to hand the raw audio after `tail`'s
    /// mark to `tail` when it stops (see [`FinalTail`]). Returns whether the
    /// capture supports it; one that does not leaves `tail` unsealed.
    fn retain_final_tail(&mut self, tail: FinalTail) -> bool {
        let _ = tail;
        false
    }
    fn checkpoint(&self) -> Option<spool::Checkpoint> {
        None
    }
    fn stop(&mut self) -> AudioFuture<'_, AudioArtifact>;
    fn cancel(&mut self) -> AudioFuture<'_, ()>;
    #[cfg(test)]
    fn state(&self) -> CaptureState;
    fn level(&self) -> LevelMeter;
    fn stream_error(&self) -> Option<String> {
        None
    }
    /// Starts or polls a single replacement for a failed active stream.
    /// True means it is pending or has been adopted by this take.
    fn recover_stream(&mut self) -> bool {
        false
    }
    /// Whether the open stream uses the default input device because the
    /// requested one was missing (see `CaptureConfig::fallback_to_default`).
    fn uses_fallback_device(&self) -> bool {
        false
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioDevice {
    /// Stable across re-enumeration while the device's friendly name is unchanged.
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Debug)]
pub struct CaptureConfig {
    pub device_id: Option<String>,
    /// Open the default input device when `device_id` names a device that is
    /// not present (for example a disconnected Bluetooth headset). Recordings
    /// opt in; the Settings microphone test does not, because it tests the
    /// chosen device. The saved selection is never changed.
    pub fallback_to_default: bool,
    pub target_sample_rate: u32,
    pub minimum_duration: Duration,
    /// Amount of pre-press audio retained in the preroll ring. `Duration::ZERO`
    /// disables prerolling and matches the legacy "open on press" behaviour.
    pub preroll: Duration,
    pub vad: EnergyVadConfig,
    pub enhancement: AudioEnhancementConfig,
    pub artifact_directory: Option<PathBuf>,
    /// Allow an interrupted recording rejected by the normal speech gate
    /// to be handed to the caller for explicitly requested History retry.
    pub retain_interrupted_audio: bool,
    pub(crate) crash_spool: Option<spool::Policy>,
    /// Enhancement and speech-detection profile of the prepared audio.
    pub processing_profile: AudioProcessingProfile,
    /// The recognizer normalizes its input features itself, so the quiet
    /// profile's waveform noise gate would only distort them.
    pub feature_normalized_model: bool,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self {
            device_id: None,
            fallback_to_default: false,
            target_sample_rate: TARGET_SAMPLE_RATE,
            minimum_duration: Duration::from_millis(250),
            preroll: DEFAULT_PREROLL,
            vad: EnergyVadConfig::default(),
            enhancement: AudioEnhancementConfig::default(),
            artifact_directory: None,
            retain_interrupted_audio: false,
            crash_spool: None,
            processing_profile: AudioProcessingProfile::Normal,
            feature_normalized_model: false,
        }
    }
}

impl CaptureConfig {
    /// `enhancement` as the processing profile applies it.
    fn applied_enhancement(&self) -> AudioEnhancementConfig {
        let mut enhancement = self.enhancement;
        if self.feature_normalized_model
            && self.processing_profile == AudioProcessingProfile::QuietWhisper
        {
            enhancement.noise_suppression = NoiseSuppressionLevel::Off;
        }
        enhancement
    }

    /// Whether audio prepared with `other` is resampled and enhanced exactly
    /// as with this configuration (the device and file location aside).
    pub(crate) fn prepares_like(&self, other: &Self) -> bool {
        self.target_sample_rate == other.target_sample_rate
            && self.minimum_duration == other.minimum_duration
            && self.vad == other.vad
            && self.enhancement == other.enhancement
            && self.processing_profile == other.processing_profile
            && self.feature_normalized_model == other.feature_normalized_model
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoiseSuppressionLevel {
    Off,
    Low,
    Medium,
    High,
}

/// How prepared audio is enhanced and screened for speech.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AudioProcessingProfile {
    /// VAD-silent median noise floor, gain up to 4x, and the energy VAD.
    #[default]
    Normal,
    /// Opt-in quiet/whisper profile: minimum-statistics noise floor, a gentle
    /// noise gate only for models without feature normalization, gain up to
    /// 16x within peak headroom, and the noise-relative `DualFeatureVad`.
    QuietWhisper,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AudioEnhancementConfig {
    pub noise_suppression: NoiseSuppressionLevel,
    /// User-selected linear gain. 1.0 means no manual gain change.
    pub gain: f32,
    pub automatic_gain: bool,
}

impl Default for AudioEnhancementConfig {
    fn default() -> Self {
        Self {
            noise_suppression: NoiseSuppressionLevel::Medium,
            gain: 1.0,
            automatic_gain: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioArtifact {
    pub path: PathBuf,
    pub sample_rate: u32,
    pub channels: u16,
    pub sample_count: usize,
    pub duration: Duration,
    pub peak_level: f32,
    pub rms_level: f32,
    pub vad: VadAnalysis,
    /// Set when the input stream failed during the take. The artifact holds
    /// the audio captured before the failure.
    pub warning: Option<String>,
    /// This take failed the automatic speech gate and is for manual Retry.
    pub retry_only: bool,
}

#[derive(Clone)]
pub struct AudioSnapshot {
    samples: Vec<f32>,
    input_sample_rate: u32,
    config: CaptureConfig,
}

/// The `since` that makes `AudioCapture::snapshot` start exactly at raw
/// sample `index` of a recording captured at `sample_rate`.
pub(crate) fn raw_position(index: usize, sample_rate: u32) -> Duration {
    samples_to_duration(index, sample_rate)
}

impl AudioSnapshot {
    /// Raw mono samples with fixed manual gain. Streaming must not recompute
    /// whole-window gain/noise statistics for already submitted samples.
    pub(crate) fn into_stream_pcm(self) -> (Vec<f32>, u32, CaptureConfig) {
        let gain = self.config.enhancement.gain;
        let samples = self
            .samples
            .into_iter()
            .map(|v| {
                if v.is_finite() {
                    (v * gain).clamp(-1.0, 1.0)
                } else {
                    0.0
                }
            })
            .collect();
        (samples, self.input_sample_rate, self.config)
    }
    /// Length of the raw audio, before resampling and enhancement.
    pub(crate) fn duration(&self) -> Duration {
        samples_to_duration(self.samples.len(), self.input_sample_rate)
    }

    /// Number of raw (captured, mono) samples.
    pub(crate) fn raw_len(&self) -> usize {
        self.samples.len()
    }

    pub(crate) fn input_sample_rate(&self) -> u32 {
        self.input_sample_rate
    }

    pub(crate) fn config(&self) -> &CaptureConfig {
        &self.config
    }

    /// Keeps only the first `raw_len` raw samples.
    pub(crate) fn truncate(&mut self, raw_len: usize) {
        self.samples.truncate(raw_len);
    }

    /// Processing and disk I/O run outside the capture lock and callback.
    #[cfg(test)]
    pub fn into_artifact(self) -> Result<AudioArtifact, AudioError> {
        self.prepare()?.into_artifact()
    }

    pub(crate) fn prepare(self) -> Result<PreparedAudio, AudioError> {
        prepare_samples(self.samples, self.input_sample_rate, self.config, false)
    }

    #[cfg(test)]
    pub(crate) fn for_test(samples: Vec<f32>, config: CaptureConfig) -> Self {
        Self {
            samples,
            input_sample_rate: TARGET_SAMPLE_RATE,
            config,
        }
    }
}

/// How far above the quietest probed frame a raw frame must be to count as
/// certain voice in the quiet profile.
const QUIET_VOICE_OVER_TAIL_MINIMUM: f32 = 2.0;

/// The newest raw audio of a recording (see `AudioCapture::probe`).
pub struct AudioProbe {
    /// Audio captured after `since`.
    duration: Duration,
    /// Raw mono samples captured after `new_from`.
    tail: Vec<f32>,
    input_sample_rate: u32,
    enhancement: AudioEnhancementConfig,
    vad: EnergyVadConfig,
    processing_profile: AudioProcessingProfile,
}

impl AudioProbe {
    pub(crate) fn duration(&self) -> Duration {
        self.duration
    }

    /// Time after the last `frame`-long tail frame whose raw level means it
    /// will be voice after enhancement, judging voice as a processed RMS of
    /// `voice_ratio` x the profile's full-band VAD threshold. `None` when no
    /// tail frame is certainly voice; quiet raw audio may still be voice
    /// once enhanced. The quiet profile amplifies stationary noise past the
    /// absolute level, so there a frame must also stand out from the tail's
    /// quietest one.
    pub(crate) fn quiet_after_voice(&self, frame: Duration, voice_ratio: f32) -> Option<Duration> {
        let voice_rms = match self.processing_profile {
            AudioProcessingProfile::Normal => self.vad.rms_threshold,
            AudioProcessingProfile::QuietWhisper => DualFeatureVad::FULLBAND_RMS,
        };
        let mut floor = dsp::raw_voice_floor_for_profile(
            self.processing_profile,
            self.enhancement,
            voice_ratio * voice_rms,
        );
        let frame_len = duration_to_samples(frame, self.input_sample_rate).max(1);
        if self.processing_profile == AudioProcessingProfile::QuietWhisper {
            // A partial frame of a few samples has no meaningful level.
            let quietest = self
                .tail
                .chunks_exact(frame_len)
                .map(centered_rms)
                .fold(f32::INFINITY, f32::min);
            floor = floor.max(QUIET_VOICE_OVER_TAIL_MINIMUM * quietest);
        }
        let frames = self.tail.len().div_ceil(frame_len);
        (0..frames).rev().find_map(|index| {
            let start = index * frame_len;
            let end = (start + frame_len).min(self.tail.len());
            (centered_rms(&self.tail[start..end]) >= floor)
                .then(|| samples_to_duration(self.tail.len() - end, self.input_sample_rate))
        })
    }

    #[cfg(test)]
    pub(crate) fn for_test(duration: Duration, tail: Vec<f32>, config: &CaptureConfig) -> Self {
        Self {
            duration,
            tail,
            input_sample_rate: TARGET_SAMPLE_RATE,
            enhancement: config.applied_enhancement(),
            vad: config.vad,
            processing_profile: config.processing_profile,
        }
    }
}

/// Hands the raw audio after a moving mark to whoever holds a clone, at the
/// moment the recording stops. Incremental final recognition advances the
/// mark past each range it has recognized; the stop path then prepares only
/// the rest. Nothing is copied while the mark is at the start, and once the
/// recording has ended (stopped, cancelled or failed) the mark is frozen.
#[derive(Clone, Default)]
pub(crate) struct FinalTail(Arc<Mutex<FinalTailState>>);

#[derive(Default)]
struct FinalTailState {
    from: usize,
    ended: bool,
    sealed: Option<SealedTail>,
}

/// What a stopped recording handed to a [`FinalTail`].
pub(crate) struct SealedTail {
    /// The mark: raw samples before it were not copied.
    pub(crate) from: usize,
    /// Raw samples the whole recording held.
    pub(crate) total: usize,
    /// The raw samples from the mark on; `None` for a mark at the start or
    /// a recording that ended without audio.
    pub(crate) audio: Option<AudioSnapshot>,
}

impl FinalTail {
    /// Moves the mark to raw sample `to`. False once the recording ended.
    pub(crate) fn advance(&self, to: usize) -> bool {
        let Ok(mut state) = self.0.lock() else {
            return false;
        };
        if state.ended {
            return false;
        }
        state.from = to;
        true
    }

    /// Ends the recording with its complete raw `samples`.
    pub(crate) fn seal(&self, samples: &[f32], input_sample_rate: u32, config: &CaptureConfig) {
        let Ok(mut state) = self.0.lock() else {
            return;
        };
        if state.ended {
            return;
        }
        state.ended = true;
        let from = state.from;
        let audio = (from > 0 && from <= samples.len()).then(|| AudioSnapshot {
            samples: samples[from..].to_vec(),
            input_sample_rate,
            config: config.clone(),
        });
        state.sealed = Some(SealedTail {
            from,
            total: samples.len(),
            audio,
        });
    }

    /// Ends a recording that produced no usable audio (cancelled or failed).
    fn seal_without_audio(&self) {
        if let Ok(mut state) = self.0.lock() {
            if !state.ended {
                state.ended = true;
                let from = state.from;
                state.sealed = Some(SealedTail {
                    from,
                    total: 0,
                    audio: None,
                });
            }
        }
    }

    /// The sealed tail, at most once. `None` while the recording runs.
    pub(crate) fn take(&self) -> Option<SealedTail> {
        let mut state = self.0.lock().ok()?;
        state.sealed.take()
    }
}

/// RMS around the frame's mean, so a DC offset never looks like voice.
/// Non-finite input yields NaN, which compares as not voiced.
fn centered_rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let count = samples.len() as f64;
    let mean = samples.iter().map(|v| f64::from(*v)).sum::<f64>() / count;
    let energy = samples
        .iter()
        .map(|v| (f64::from(*v) - mean).powi(2))
        .sum::<f64>()
        / count;
    energy.sqrt() as f32
}

/// Enhanced audio shared by endpoint analysis and recognition. Applying gain
/// once keeps quiet-speech endpoint decisions consistent with ASR input.
pub(crate) struct PreparedAudio {
    pub(crate) samples: Vec<f32>,
    pub(crate) config: CaptureConfig,
}

impl PreparedAudio {
    pub(crate) fn duration(&self) -> Duration {
        samples_to_duration(self.samples.len(), self.config.target_sample_rate)
    }

    pub(crate) fn into_artifact(self) -> Result<AudioArtifact, AudioError> {
        write_prepared_audio(self.samples, &self.config, false)
    }
}

impl AudioArtifact {
    /// Explicit cleanup helper; artifacts are not deleted automatically on drop.
    #[cfg(test)]
    pub fn remove(self) -> Result<(), AudioError> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(AudioError::Io(error)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct LevelMeter {
    /// Root mean square amplitude in the normalized 0.0..=1.0 range.
    pub rms: f32,
    /// Peak absolute amplitude in the normalized 0.0..=1.0 range.
    pub peak: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(test)]
pub enum CaptureState {
    Idle,
    Capturing,
}

/// Fixed-capacity ring of the most recent mono samples.
///
/// The buffer retains at most `capacity` samples (derived from a preroll
/// duration and sample rate). Pushing past the capacity discards the oldest
/// samples so the buffer always reflects the latest window of audio. This lets
/// `start()` prepend the audio that arrived just before a hotkey press, so the
/// leading edge of speech is never clipped by stream warm-up latency.
///
/// The ring stores samples in arrival order and `drain()` returns them oldest
/// first, ready to be prepended to the recording buffer.
#[derive(Clone, Debug, Default)]
pub struct PrerollBuffer {
    buffer: Vec<f32>,
    capacity: usize,
    /// Index of the oldest sample; only meaningful once the ring is full.
    head: usize,
    full: bool,
}

impl PrerollBuffer {
    /// Creates a ring sized to hold `preroll` worth of audio at `sample_rate`.
    /// A zero duration or sample rate yields a zero-capacity (disabled) ring.
    pub fn new(preroll: Duration, sample_rate: u32) -> Self {
        Self::with_capacity(duration_to_samples(preroll, sample_rate))
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buffer: Vec::with_capacity(capacity),
            capacity,
            head: 0,
            full: false,
        }
    }

    #[cfg(test)]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Number of samples currently retained, never exceeding `capacity`.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        if self.full {
            self.capacity
        } else {
            self.buffer.len()
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Appends `samples`, evicting the oldest entries once capacity is reached.
    pub fn extend(&mut self, samples: &[f32]) {
        if self.capacity == 0 || samples.is_empty() {
            return;
        }

        // A callback can occasionally deliver more than the entire window.
        // Keep its tail directly instead of rotating through the ring sample by sample.
        if samples.len() >= self.capacity {
            self.buffer.clear();
            self.buffer
                .extend_from_slice(&samples[samples.len() - self.capacity..]);
            self.head = 0;
            self.full = true;
            return;
        }

        let mut remaining = samples;
        if !self.full {
            let append = remaining.len().min(self.capacity - self.buffer.len());
            self.buffer.extend_from_slice(&remaining[..append]);
            remaining = &remaining[append..];
            if self.buffer.len() == self.capacity {
                self.full = true;
                self.head = 0;
            }
            if remaining.is_empty() {
                return;
            }
        }

        let first = remaining.len().min(self.capacity - self.head);
        self.buffer[self.head..self.head + first].copy_from_slice(&remaining[..first]);
        self.head = (self.head + first) % self.capacity;
        remaining = &remaining[first..];
        if !remaining.is_empty() {
            self.buffer[self.head..self.head + remaining.len()].copy_from_slice(remaining);
            self.head += remaining.len();
        }
    }

    /// Returns the retained samples in oldest-first order without clearing them.
    #[cfg(test)]
    pub fn snapshot(&self) -> Vec<f32> {
        if !self.full {
            return self.buffer.clone();
        }
        let mut out = Vec::with_capacity(self.capacity);
        out.extend_from_slice(&self.buffer[self.head..]);
        out.extend_from_slice(&self.buffer[..self.head]);
        out
    }

    /// Returns the retained samples (oldest first) and resets the ring.
    pub fn drain(&mut self) -> Vec<f32> {
        if self.full && self.head != 0 {
            self.buffer.rotate_left(self.head);
        }
        let out = std::mem::take(&mut self.buffer);
        self.head = 0;
        self.full = false;
        out
    }
}

#[derive(Debug)]
pub enum AudioError {
    AlreadyCapturing,
    NotCapturing,
    Recovering,
    Cancelled,
    // The portable backend constructs this; WASAPI builds do not.
    #[cfg_attr(target_os = "windows", allow(dead_code))]
    UnsupportedPlatform,
    DeviceNotFound(String),
    DeviceEnumeration(String),
    DeviceConfiguration(String),
    StreamBuild(String),
    StreamPlay(String),
    StreamFailure(String),
    InvalidConfiguration(&'static str),
    TooShort {
        actual: Duration,
        minimum: Duration,
    },
    NoVoiceDetected,
    Io(io::Error),
}

impl fmt::Display for AudioError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyCapturing => write!(formatter, "audio capture is already running"),
            Self::NotCapturing => write!(formatter, "audio capture is not running"),
            Self::Recovering => write!(formatter, "audio input is recovering"),
            Self::Cancelled => write!(formatter, "audio capture was cancelled"),
            Self::UnsupportedPlatform => {
                write!(formatter, "microphone capture is supported on Windows only")
            }
            Self::DeviceNotFound(id) => write!(formatter, "audio input device not found: {id}"),
            Self::DeviceEnumeration(message) => {
                write!(formatter, "failed to enumerate audio devices: {message}")
            }
            Self::DeviceConfiguration(message) => {
                write!(formatter, "failed to configure audio device: {message}")
            }
            Self::StreamBuild(message) => {
                write!(formatter, "failed to build input stream: {message}")
            }
            Self::StreamPlay(message) => {
                write!(formatter, "failed to start input stream: {message}")
            }
            Self::StreamFailure(message) => {
                write!(formatter, "audio input stream failed: {message}")
            }
            Self::InvalidConfiguration(message) => {
                write!(formatter, "invalid audio configuration: {message}")
            }
            Self::TooShort { actual, minimum } => write!(
                formatter,
                "recording is too short ({} ms, minimum {} ms)",
                actual.as_millis(),
                minimum.as_millis()
            ),
            Self::NoVoiceDetected => write!(formatter, "recording contains no detected voice"),
            Self::Io(error) => write!(formatter, "audio artifact I/O failed: {error}"),
        }
    }
}

impl std::error::Error for AudioError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for AudioError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Default)]
struct SharedCapture {
    /// Samples accumulated while `recording` is true.
    samples: Vec<f32>,
    sample_limit: Option<usize>,
    /// Most recent pre-press audio; drained into `samples` when recording starts.
    preroll: PrerollBuffer,
    /// Whether the stream callback is currently accumulating into `samples`.
    recording: bool,
    level: LevelMeter,
    stream_error: Option<String>,
    last_armed_input: Option<Duration>,
    last_recording_input: Option<Duration>,
    replacement_rate: Option<(u32, StreamingResampler)>,
}

const INPUT_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// Recordings stop automatically at this length and are transcribed as usual.
pub(crate) const MAX_RECORDING_DURATION: Duration = Duration::from_secs(15 * 60);
const INPUT_FRAME_TIMEOUT_ERROR: &str = "microphone stopped delivering input frames";

fn recording_input_time() -> Duration {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::System::SystemInformation::GetTickCount64;
        // Windows uptime includes sleep and hibernation. A resumed callback
        // can detect the gap even if it runs before the level loop wakes.
        // SAFETY: GetTickCount64 takes no arguments and borrows no state.
        Duration::from_millis(unsafe { GetTickCount64() })
    }
    #[cfg(not(target_os = "windows"))]
    {
        use std::{sync::OnceLock, time::Instant};
        static START: OnceLock<Instant> = OnceLock::new();
        START.get_or_init(Instant::now).elapsed()
    }
}

impl SharedCapture {
    fn armed(preroll: PrerollBuffer) -> Self {
        Self {
            preroll,
            ..Self::default()
        }
    }

    /// Transitions the callback into recording mode, seeding `samples` with the
    /// retained preroll so the leading edge of speech is preserved.
    fn begin_recording(&mut self) {
        if self.recording {
            return;
        }
        self.samples = self.preroll.drain();
        if let Some(limit) = self.sample_limit {
            self.samples.truncate(limit);
        }
        self.last_armed_input = None;
        self.recording = true;
        self.last_recording_input = Some(recording_input_time());
    }

    fn check_input_timeout(&mut self, now: Duration) {
        if self.stream_error.is_none()
            && self
                .last_recording_input
                .or(self.last_armed_input)
                .is_some_and(|last| now.saturating_sub(last) >= INPUT_FRAME_TIMEOUT)
        {
            self.stream_error = Some(INPUT_FRAME_TIMEOUT_ERROR.into());
        }
    }

    #[cfg(any(target_os = "windows", test))]
    fn append_recording_frames(&mut self, frames: &mut [f32], now: Duration) {
        self.check_input_timeout(now);
        if self.last_recording_input.is_some() && self.stream_error.is_none() && !frames.is_empty()
        {
            self.last_recording_input = Some(now);
            if let Some((rate, resampler)) = &mut self.replacement_rate {
                if let Some(frames) = resampler.push_buffer(frames, *rate, false) {
                    self.append_take_samples(&frames);
                }
            } else {
                self.append_take_samples(frames);
            }
        }
    }

    fn append_take_samples(&mut self, frames: &[f32]) {
        let remaining = self.sample_limit.map_or(frames.len(), |limit| {
            limit.saturating_sub(self.samples.len())
        });
        self.samples
            .extend_from_slice(&frames[..frames.len().min(remaining)]);
    }

    fn seal_recording(&mut self) {
        self.recording = false;
        self.last_recording_input = None;
        if let Some((rate, mut resampler)) = self.replacement_rate.take() {
            if let Some(tail) = resampler.push(Vec::new(), rate, true) {
                self.append_take_samples(&tail);
            }
        }
    }

    /// Ends the take and hands over its samples. A stream failure (for example
    /// an unplugged or powered-off headset) keeps the audio captured before it
    /// and is returned alongside as a warning; the take fails only when the
    /// stream failed before any sample was captured.
    fn finish_recording(&mut self) -> Result<(Vec<f32>, Option<String>), AudioError> {
        self.seal_recording();
        let samples = std::mem::take(&mut self.samples);
        match self.stream_error.clone() {
            Some(message) if samples.is_empty() => Err(AudioError::StreamFailure(message)),
            stream_error => Ok((samples, stream_error)),
        }
    }
}

/// An open input stream that is either armed (preroll only) or recording.
struct ActiveCapture {
    config: CaptureConfig,
    input_sample_rate: u32,
    /// The stream uses the default device in place of a missing one.
    fell_back_to_default: bool,
    shared: Arc<Mutex<SharedCapture>>,
    #[cfg(target_os = "windows")]
    stream_worker: StreamWorker,
}

impl ActiveCapture {
    fn begin_recording(&self) -> Result<(), AudioError> {
        let mut shared = self
            .shared
            .lock()
            .map_err(|_| AudioError::StreamFailure("capture buffer lock poisoned".into()))?;
        shared.check_input_timeout(recording_input_time());
        if let Some(message) = &shared.stream_error {
            return Err(AudioError::StreamFailure(message.clone()));
        }
        shared.begin_recording();
        Ok(())
    }
}

/// Owns the CPAL stream thread without moving `cpal::Stream` between threads.
///
/// CPAL's platform-erased stream is deliberately `!Send`, so the stream must
/// remain on the thread where it was created. This handle itself is `Send` and
/// can safely live in Tauri's managed audio service.
#[cfg(target_os = "windows")]
struct StreamWorker {
    shutdown: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

#[cfg(target_os = "windows")]
impl StreamWorker {
    fn shutdown(&mut self) {
        let _ = self.shutdown.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for StreamWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// CPAL microphone implementation on Windows and an API-compatible stub elsewhere.
#[derive(Default)]
pub struct CpalAudioCapture {
    active: Option<ActiveCapture>,
    /// True once `start()` has promoted the active stream to recording mode.
    recording: bool,
    /// Receives the raw audio after its mark when this recording ends.
    final_tail: Option<FinalTail>,
    spool: Option<spool::CaptureSpool>,
    #[cfg(target_os = "windows")]
    reopen: Option<ReopenAttempt>,
}

#[cfg(target_os = "windows")]
struct ReopenAttempt {
    deadline: Duration,
    result: Option<mpsc::Receiver<Result<ActiveCapture, AudioError>>>,
    allowed: Arc<AtomicBool>,
}

#[cfg(target_os = "windows")]
impl Drop for ReopenAttempt {
    fn drop(&mut self) {
        self.allowed.store(false, Ordering::Release);
    }
}

/// A blocking task can outlive its awaiting future. Remove an unclaimed WAV
/// instead of leaving microphone audio behind when the caller is cancelled.
struct PendingArtifact(Option<Result<AudioArtifact, AudioError>>);

impl Drop for PendingArtifact {
    fn drop(&mut self) {
        if let Some(Ok(artifact)) = &self.0 {
            let _ = fs::remove_file(&artifact.path);
        }
    }
}

impl CpalAudioCapture {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether the active stream is recording (as opposed to merely armed).
    fn is_recording(&self) -> bool {
        self.recording && self.active.is_some()
    }

    #[cfg(target_os = "windows")]
    fn start_reopen(
        &self,
        now: Duration,
        open: impl FnOnce(
            CaptureConfig,
            Arc<AtomicBool>,
        ) -> Option<mpsc::Receiver<Result<ActiveCapture, AudioError>>>,
    ) -> ReopenAttempt {
        let active = self.active.as_ref().expect("capture is recording");
        let mut config = active.config.clone();
        // A saved microphone remains the only allowed endpoint in an
        // existing take. A system-default take may follow the new default.
        config.fallback_to_default = false;
        config.preroll = REOPEN_WINDOW;
        let _ = active.stream_worker.shutdown.send(());
        let allowed = Arc::new(AtomicBool::new(true));
        ReopenAttempt {
            deadline: now + REOPEN_WINDOW,
            result: open(config, Arc::clone(&allowed)),
            allowed,
        }
    }

    #[cfg(target_os = "windows")]
    fn adopt_reopened_stream(&mut self, mut replacement: ActiveCapture, now: Duration) -> bool {
        let Some(original) = self.active.as_ref().filter(|_| self.recording) else {
            tokio::task::spawn_blocking(move || drop(replacement));
            return false;
        };
        let stable_rate = original.input_sample_rate;
        let native_rate = replacement.input_sample_rate;
        let adopted = (|| {
            let mut old = original.shared.lock().ok()?;
            let mut new = replacement.shared.lock().ok()?;
            new.check_input_timeout(now);
            if new.stream_error.is_some()
                || old.stream_error.is_none()
                || native_rate == 0
                || stable_rate == 0
            {
                return None;
            }
            new.begin_recording();
            let mut preroll = std::mem::take(&mut new.samples);
            new.samples = std::mem::take(&mut old.samples);
            new.sample_limit = old.sample_limit;
            if native_rate == stable_rate {
                new.append_take_samples(&preroll);
            } else {
                new.replacement_rate = Some((native_rate, StreamingResampler::new(stable_rate)));
                new.append_recording_frames(&mut preroll, now);
            }
            Some(())
        })()
        .is_some();
        if !adopted {
            tokio::task::spawn_blocking(move || drop(replacement));
            return false;
        }
        replacement.config = original.config.clone();
        replacement.input_sample_rate = stable_rate;
        if let Some(spool) = &self.spool {
            spool.use_capture(&replacement.shared);
        }
        let old = self.active.replace(replacement);
        tokio::task::spawn_blocking(move || drop(old));
        true
    }

    /// Freeze callback admission and the timeout before scheduling teardown.
    fn freeze_input_deadline(&self, check_time: impl FnOnce() -> Duration) {
        if let Some(active) = self.active.as_ref() {
            let Ok(mut shared) = active.shared.lock() else {
                return;
            };
            shared.check_input_timeout(check_time());
            shared.last_recording_input = None;
        }
    }

    #[cfg(target_os = "windows")]
    fn cancel_reopen(&mut self) {
        if let Some(attempt) = self.reopen.take() {
            attempt.allowed.store(false, Ordering::Release);
            tokio::task::spawn_blocking(move || drop(attempt));
        }
    }

    fn snapshot_error(&self, message: &str) -> AudioError {
        #[cfg(target_os = "windows")]
        if self
            .reopen
            .as_ref()
            .is_none_or(|attempt| attempt.result.is_some())
        {
            return AudioError::Recovering;
        }
        AudioError::StreamFailure(message.to_owned())
    }

    #[cfg(target_os = "windows")]
    fn poll_reopen(&mut self, now: Duration) -> bool {
        let Some(attempt) = self.reopen.as_mut() else {
            return false;
        };
        let Some(receiver) = attempt.result.as_ref() else {
            return false;
        };
        if now >= attempt.deadline {
            attempt.allowed.store(false, Ordering::Release);
            let expired = attempt.result.take();
            tokio::task::spawn_blocking(move || drop(expired));
            return false;
        }
        match receiver.try_recv() {
            Ok(Ok(replacement)) => {
                attempt.result = None;
                self.adopt_reopened_stream(replacement, now)
            }
            Err(mpsc::TryRecvError::Empty) => true,
            Ok(Err(_)) | Err(mpsc::TryRecvError::Disconnected) => {
                attempt.result = None;
                false
            }
        }
    }

    fn finish(&mut self, cancelled: bool) -> Result<AudioArtifact, AudioError> {
        if !self.is_recording() {
            return Err(AudioError::NotCapturing);
        }
        let mut active = self.active.take().ok_or(AudioError::NotCapturing)?;
        let mut spool = self.spool.take();
        let discard = |spool: Option<&spool::CaptureSpool>| {
            if let Some(spool) = spool {
                spool
                    .storage
                    .discard_capture_spool(&spool.checkpoint)
                    .map_err(|error| AudioError::Io(io::Error::other(error)))?;
            }
            Ok::<(), AudioError>(())
        };
        // The cancellation tombstone must commit before the driver can block.
        let cancellation = if cancelled {
            discard(spool.as_ref())
        } else {
            Ok(())
        };
        self.recording = false;
        drop_active_stream(&mut active);
        // Whatever happens below, the mark is frozen when the take ends.
        let final_tail = self.final_tail.take();
        let unsealed = |final_tail: &Option<FinalTail>| {
            if let Some(tail) = final_tail {
                tail.seal_without_audio();
            }
        };

        if cancelled {
            unsealed(&final_tail);
            return cancellation.and(Err(AudioError::Cancelled));
        }

        if let Some(spool) = &mut spool {
            if let Ok(mut shared) = active.shared.lock() {
                shared.seal_recording();
            }
            spool.flush_and_stop();
        }

        let finished = active
            .shared
            .lock()
            .map_err(|_| AudioError::StreamFailure("capture buffer lock poisoned".into()))
            .and_then(|mut shared| shared.finish_recording());
        let (mono, stream_error) = match finished {
            Ok(finished) => finished,
            Err(error) => {
                unsealed(&final_tail);
                return Err(error);
            }
        };
        if let Some(tail) = &final_tail {
            tail.seal(&mono, active.input_sample_rate, &active.config);
        }
        let keep_rejected = stream_error.is_some() && active.config.retain_interrupted_audio;
        let mut artifact = match finalize_samples(
            mono,
            active.input_sample_rate,
            &active.config,
            keep_rejected,
        ) {
            Ok(artifact) => artifact,
            Err(error @ (AudioError::TooShort { .. } | AudioError::NoVoiceDetected)) => {
                discard(spool.as_ref())?;
                return Err(if stream_error.is_some() {
                    AudioError::StreamFailure(error.to_string())
                } else {
                    error
                });
            }
            Err(error) => return Err(error),
        };
        artifact.warning = stream_error;
        Ok(artifact)
    }
}

impl AudioCapture for CpalAudioCapture {
    fn snapshot(&self, since: Duration) -> Result<AudioSnapshot, AudioError> {
        if !self.is_recording() {
            return Err(AudioError::NotCapturing);
        }
        let active = self.active.as_ref().ok_or(AudioError::NotCapturing)?;
        let shared = active
            .shared
            .lock()
            .map_err(|_| AudioError::StreamFailure("capture buffer lock poisoned".into()))?;
        if let Some(message) = &shared.stream_error {
            return Err(self.snapshot_error(message));
        }
        Ok(AudioSnapshot {
            samples: shared.samples[((since.as_secs_f64() * f64::from(active.input_sample_rate))
                .round() as usize)
                .min(shared.samples.len())..]
                .to_vec(),
            input_sample_rate: active.input_sample_rate,
            config: active.config.clone(),
        })
    }

    fn retain_final_tail(&mut self, tail: FinalTail) -> bool {
        if !self.is_recording() {
            return false;
        }
        self.final_tail = Some(tail);
        true
    }

    fn probe(&self, since: Duration, new_from: Duration) -> Result<Option<AudioProbe>, AudioError> {
        if !self.is_recording() {
            return Err(AudioError::NotCapturing);
        }
        let active = self.active.as_ref().ok_or(AudioError::NotCapturing)?;
        let shared = active
            .shared
            .lock()
            .map_err(|_| AudioError::StreamFailure("capture buffer lock poisoned".into()))?;
        if let Some(message) = &shared.stream_error {
            return Err(self.snapshot_error(message));
        }
        let rate = active.input_sample_rate;
        // The same index rounding as `snapshot`, so durations line up.
        let index = |at: Duration| {
            ((at.as_secs_f64() * f64::from(rate)).round() as usize).min(shared.samples.len())
        };
        let start = index(since);
        let tail = index(new_from).max(start);
        Ok(Some(AudioProbe {
            duration: samples_to_duration(shared.samples.len() - start, rate),
            tail: shared.samples[tail..].to_vec(),
            input_sample_rate: rate,
            enhancement: active.config.applied_enhancement(),
            vad: active.config.vad,
            processing_profile: active.config.processing_profile,
        }))
    }

    fn list_devices(&self) -> AudioFuture<'_, Vec<AudioDevice>> {
        Box::pin(async move { list_cpal_devices() })
    }

    fn arm(&mut self, config: CaptureConfig) -> AudioFuture<'_, ()> {
        Box::pin(async move {
            // Idempotent: already armed or recording leaves the stream untouched.
            if self.active.is_some() {
                return Ok(());
            }
            validate_config(&config)?;
            self.active = Some(start_cpal_capture_off_runtime(config).await?);
            self.recording = false;
            Ok(())
        })
    }

    fn disarm(&mut self) -> AudioFuture<'_, ()> {
        Box::pin(async move {
            // Never tear down a stream that is actively recording.
            if self.is_recording() {
                return Ok(());
            }
            if let Some(mut active) = self.active.take() {
                // Shutdown joins the stream thread; keep it off the runtime.
                let _ = tokio::task::spawn_blocking(move || drop_active_stream(&mut active)).await;
            }
            Ok(())
        })
    }

    fn start(&mut self, config: CaptureConfig) -> AudioFuture<'_, ()> {
        Box::pin(async move {
            if self.is_recording() {
                return Err(AudioError::AlreadyCapturing);
            }
            validate_config(&config)?;
            // Reuse the armed stream (preserving its preroll) when present, so the
            // leading edge of speech captured during warm-up is not lost.
            let mut active = match self.active.take() {
                Some(active)
                    if active.config.device_id == config.device_id
                        && active.config.fallback_to_default == config.fallback_to_default
                        && active.config.preroll == config.preroll
                        && active.begin_recording().is_ok() =>
                {
                    active
                }
                stale => {
                    if let Some(mut active) = stale {
                        tokio::task::spawn_blocking(move || drop_active_stream(&mut active))
                            .await
                            .map_err(|_| {
                                AudioError::StreamFailure(
                                    "audio stream shutdown task failed".into(),
                                )
                            })?;
                    }
                    let fresh = start_cpal_capture_off_runtime(config.clone()).await?;
                    fresh.begin_recording()?;
                    fresh
                }
            };
            active.config = config;
            self.spool = active.config.crash_spool.as_ref().and_then(|policy| {
                spool::CaptureSpool::start(policy, active.input_sample_rate, &active.shared)
            });
            self.active = Some(active);
            self.recording = true;
            self.final_tail = None;
            Ok(())
        })
    }

    fn checkpoint(&self) -> Option<spool::Checkpoint> {
        self.spool.as_ref().map(|spool| spool.checkpoint.clone())
    }

    fn stop(&mut self) -> AudioFuture<'_, AudioArtifact> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            self.cancel_reopen();
            self.freeze_input_deadline(recording_input_time);
            let mut capture = std::mem::take(self);
            let mut pending =
                tokio::task::spawn_blocking(move || PendingArtifact(Some(capture.finish(false))))
                    .await
                    .map_err(|_| {
                        AudioError::StreamFailure("audio finalization task failed".into())
                    })?;
            pending.0.take().unwrap_or(Err(AudioError::Cancelled))
        })
    }

    fn cancel(&mut self) -> AudioFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(target_os = "windows")]
            self.cancel_reopen();
            let mut capture = std::mem::take(self);
            let result = tokio::task::spawn_blocking(move || capture.finish(true))
                .await
                .map_err(|_| AudioError::StreamFailure("audio cancellation task failed".into()))?;
            match result {
                Err(AudioError::Cancelled) => Ok(()),
                Err(error) => Err(error),
                Ok(_) => Ok(()),
            }
        })
    }

    #[cfg(test)]
    fn state(&self) -> CaptureState {
        if self.is_recording() {
            CaptureState::Capturing
        } else {
            CaptureState::Idle
        }
    }

    fn level(&self) -> LevelMeter {
        self.active
            .as_ref()
            .and_then(|active| active.shared.lock().ok().map(|shared| shared.level))
            .unwrap_or_default()
    }

    fn uses_fallback_device(&self) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.fell_back_to_default)
    }

    fn stream_error(&self) -> Option<String> {
        self.active.as_ref().and_then(|active| {
            let mut shared = active.shared.lock().ok()?;
            shared.check_input_timeout(recording_input_time());
            shared.stream_error.clone()
        })
    }

    #[cfg(target_os = "windows")]
    fn recover_stream(&mut self) -> bool {
        if !self.is_recording() {
            return false;
        }
        let now = recording_input_time();
        if self.reopen.is_none() {
            self.reopen = Some(self.start_reopen(now, |config, allowed| {
                let (sender, result) = mpsc::sync_channel(1);
                thread::Builder::new()
                    .name("cpal-input-reopen".into())
                    .spawn(move || {
                        let _ = sender.send(start_cpal_capture_with_gate(config, Some(allowed)));
                    })
                    .ok()
                    .map(|_| result)
            }));
        }
        self.poll_reopen(now)
    }
}

fn validate_config(config: &CaptureConfig) -> Result<(), AudioError> {
    if config.target_sample_rate == 0 {
        return Err(AudioError::InvalidConfiguration(
            "target sample rate must be greater than zero",
        ));
    }
    if !config.vad.rms_threshold.is_finite() || config.vad.rms_threshold < 0.0 {
        return Err(AudioError::InvalidConfiguration(
            "VAD RMS threshold must be finite and non-negative",
        ));
    }
    if !config.enhancement.gain.is_finite() || !(0.25..=4.0).contains(&config.enhancement.gain) {
        return Err(AudioError::InvalidConfiguration(
            "input gain must be finite and between 0.25 and 4.0",
        ));
    }
    Ok(())
}

fn finalize_samples(
    mono_samples: Vec<f32>,
    input_sample_rate: u32,
    config: &CaptureConfig,
    keep_rejected: bool,
) -> Result<AudioArtifact, AudioError> {
    let prepared = prepare_samples(
        mono_samples,
        input_sample_rate,
        config.clone(),
        keep_rejected,
    )?;
    write_prepared_audio(prepared.samples, &prepared.config, keep_rejected)
}

fn prepare_samples(
    mono_samples: Vec<f32>,
    input_sample_rate: u32,
    config: CaptureConfig,
    keep_rejected: bool,
) -> Result<PreparedAudio, AudioError> {
    let mut samples =
        resample_linear_owned(mono_samples, input_sample_rate, config.target_sample_rate);
    let duration = samples_to_duration(samples.len(), config.target_sample_rate);
    if duration < config.minimum_duration && !keep_rejected {
        return Err(AudioError::TooShort {
            actual: duration,
            minimum: config.minimum_duration,
        });
    }

    dsp::enhance_audio_for_profile(
        &mut samples,
        config.target_sample_rate,
        config.processing_profile,
        config.applied_enhancement(),
        config.vad,
    );
    Ok(PreparedAudio { samples, config })
}

/// Speech detection and the whole-recording meter of prepared audio, with
/// the detector of `config`'s processing profile.
fn analyze_prepared(samples: &[f32], config: &CaptureConfig) -> (VadAnalysis, LevelMeter) {
    match config.processing_profile {
        AudioProcessingProfile::Normal => {
            EnergyVad::new(config.vad).analyze_with_meter(samples, config.target_sample_rate)
        }
        AudioProcessingProfile::QuietWhisper => {
            DualFeatureVad::default().analyze_with_meter(samples, config.target_sample_rate)
        }
    }
}

fn write_prepared_audio(
    samples: Vec<f32>,
    config: &CaptureConfig,
    keep_rejected: bool,
) -> Result<AudioArtifact, AudioError> {
    let duration = samples_to_duration(samples.len(), config.target_sample_rate);
    // PCM with all samples below half a PCM16 quantization step cannot
    // contain a recoverable signal in the WAV used for Retry.
    let recoverable = keep_rejected
        && samples
            .iter()
            .any(|sample| sample.is_finite() && sample.abs() >= 0.5 / f32::from(i16::MAX));
    if duration < config.minimum_duration && !recoverable {
        return Err(AudioError::TooShort {
            actual: duration,
            minimum: config.minimum_duration,
        });
    }

    let (vad, levels) = analyze_prepared(&samples, config);
    if !vad.contains_voice && !recoverable {
        return Err(AudioError::NoVoiceDetected);
    }
    let retry_only = duration < config.minimum_duration || !vad.contains_voice;

    let path = temporary_wav_path(config.artifact_directory.as_deref());
    if let Err(error) = write_pcm16_wav(&path, &samples, config.target_sample_rate) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(AudioArtifact {
        path,
        sample_rate: config.target_sample_rate,
        channels: 1,
        sample_count: samples.len(),
        duration,
        peak_level: levels.peak,
        rms_level: levels.rms,
        vad,
        warning: None,
        retry_only,
    })
}

fn duration_to_samples(duration: Duration, sample_rate: u32) -> usize {
    ((duration.as_nanos() * u128::from(sample_rate)) / 1_000_000_000) as usize
}

fn samples_to_duration(sample_count: usize, sample_rate: u32) -> Duration {
    if sample_rate == 0 {
        Duration::ZERO
    } else {
        Duration::from_secs_f64(sample_count as f64 / sample_rate as f64)
    }
}

fn device_id_from_name(name: &str) -> String {
    format!("{DEVICE_NAME_ID_PREFIX}{name}")
}

/// Resolves both current name-based IDs and the index-based IDs written by
/// versions before the name-based format was introduced. The numeric portion
/// of a legacy ID is deliberately ignored: CPAL's enumeration order is not
/// stable across device reconnects.
fn device_name_from_id(id: &str) -> Option<&str> {
    if let Some(name) = id.strip_prefix(DEVICE_NAME_ID_PREFIX) {
        return (!name.is_empty()).then_some(name);
    }

    let (index, name) = id.split_once(':')?;
    (!index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit()) && !name.is_empty())
        .then_some(name)
}

/// The input device a capture opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
enum InputDeviceChoice<'a> {
    /// The present device with this friendly name.
    Named(&'a str),
    /// The system default input device. `fell_back` is set when it replaces
    /// a requested device that is not present.
    Default { fell_back: bool },
}

/// Chooses the input device for `requested_id` among the present devices'
/// friendly names. No request means the default device. A request that is
/// absent (or not a device id) uses the default device only when
/// `fallback_to_default` allows it; otherwise, and when there is no default
/// device, it is `DeviceNotFound`.
fn choose_input_device<'a>(
    requested_id: Option<&str>,
    available_names: &[&'a str],
    has_default: bool,
    fallback_to_default: bool,
) -> Result<InputDeviceChoice<'a>, AudioError> {
    let Some(requested_id) = requested_id else {
        return if has_default {
            Ok(InputDeviceChoice::Default { fell_back: false })
        } else {
            Err(AudioError::DeviceNotFound("default".into()))
        };
    };
    if let Some(name) = device_name_from_id(requested_id).and_then(|requested| {
        available_names
            .iter()
            .copied()
            .find(|name| *name == requested)
    }) {
        return Ok(InputDeviceChoice::Named(name));
    }
    if fallback_to_default && has_default {
        Ok(InputDeviceChoice::Default { fell_back: true })
    } else {
        Err(AudioError::DeviceNotFound(requested_id.to_owned()))
    }
}

#[cfg(target_os = "windows")]
fn list_cpal_devices() -> Result<Vec<AudioDevice>, AudioError> {
    use cpal::traits::{DeviceTrait, HostTrait};

    let host = cpal::default_host();
    let default_name = host
        .default_input_device()
        .and_then(|device| device.name().ok());
    let devices = host
        .input_devices()
        .map_err(|error| AudioError::DeviceEnumeration(error.to_string()))?;

    devices
        .map(|device| {
            let name = device
                .name()
                .map_err(|error| AudioError::DeviceEnumeration(error.to_string()))?;
            Ok(AudioDevice {
                id: device_id_from_name(&name),
                is_default: default_name.as_deref() == Some(name.as_str()),
                name,
            })
        })
        .collect()
}

#[cfg(not(target_os = "windows"))]
fn list_cpal_devices() -> Result<Vec<AudioDevice>, AudioError> {
    Err(AudioError::UnsupportedPlatform)
}

#[cfg(target_os = "windows")]
fn start_cpal_capture(config: CaptureConfig) -> Result<ActiveCapture, AudioError> {
    start_cpal_capture_with_gate(config, None)
}

#[cfg(target_os = "windows")]
fn start_cpal_capture_with_gate(
    config: CaptureConfig,
    allowed: Option<Arc<AtomicBool>>,
) -> Result<ActiveCapture, AudioError> {
    let (startup_tx, startup_rx) = mpsc::sync_channel(1);
    let (shutdown_tx, shutdown_rx) = mpsc::channel();
    let active_config = config.clone();
    let thread = thread::Builder::new()
        .name("cpal-input-stream".into())
        .spawn(move || {
            let startup = start_cpal_stream(config, allowed);
            match startup {
                Ok(CpalStartup {
                    input_sample_rate,
                    fell_back_to_default,
                    shared,
                    stream,
                }) => {
                    if startup_tx
                        .send(Ok((input_sample_rate, fell_back_to_default, shared)))
                        .is_err()
                    {
                        return;
                    }
                    let _ = shutdown_rx.recv();
                    use cpal::traits::StreamTrait;
                    let _ = stream.pause();
                }
                Err(error) => {
                    let _ = startup_tx.send(Err(error));
                }
            }
        })
        .map_err(|error| AudioError::StreamBuild(error.to_string()))?;

    let (input_sample_rate, fell_back_to_default, shared) = match startup_rx.recv() {
        Ok(Ok(startup)) => startup,
        Ok(Err(error)) => {
            let _ = thread.join();
            return Err(error);
        }
        Err(error) => {
            let _ = thread.join();
            return Err(AudioError::StreamBuild(format!(
                "audio stream thread exited during startup: {error}"
            )));
        }
    };

    Ok(ActiveCapture {
        config: active_config,
        input_sample_rate,
        fell_back_to_default,
        shared,
        stream_worker: StreamWorker {
            shutdown: shutdown_tx,
            thread: Some(thread),
        },
    })
}

/// What the stream thread reports once the input stream plays.
#[cfg(target_os = "windows")]
struct CpalStartup {
    input_sample_rate: u32,
    fell_back_to_default: bool,
    shared: Arc<Mutex<SharedCapture>>,
    stream: cpal::Stream,
}

#[cfg(target_os = "windows")]
fn start_cpal_stream(
    config: CaptureConfig,
    allowed: Option<Arc<AtomicBool>>,
) -> Result<CpalStartup, AudioError> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

    let host = cpal::default_host();
    let default_device = host.default_input_device();
    // Only a named request needs the device list.
    let mut devices: Vec<(String, cpal::Device)> = if config.device_id.is_some() {
        host.input_devices()
            .map_err(|error| AudioError::DeviceEnumeration(error.to_string()))?
            .filter_map(|device| Some((device.name().ok()?, device)))
            .collect()
    } else {
        Vec::new()
    };
    let names: Vec<&str> = devices.iter().map(|(name, _)| name.as_str()).collect();
    let choice = choose_input_device(
        config.device_id.as_deref(),
        &names,
        default_device.is_some(),
        config.fallback_to_default,
    )?;
    let (device, fell_back_to_default) = match choice {
        InputDeviceChoice::Named(name) => {
            let index = names
                .iter()
                .position(|candidate| *candidate == name)
                .expect("the chosen name is one of the listed devices");
            (devices.swap_remove(index).1, false)
        }
        InputDeviceChoice::Default { fell_back } => (
            default_device.ok_or_else(|| AudioError::DeviceNotFound("default".into()))?,
            fell_back,
        ),
    };
    let supported = device
        .default_input_config()
        .map_err(|error| AudioError::DeviceConfiguration(error.to_string()))?;
    let input_sample_rate = supported.sample_rate().0;
    let channels = supported.channels();
    let stream_config: cpal::StreamConfig = supported.clone().into();
    // Size the preroll ring against the device's native rate; resampling to the
    // target rate happens later in finalize_samples().
    let preroll_rate = if allowed.is_some() {
        input_sample_rate.min(MAX_REOPEN_RATE)
    } else {
        input_sample_rate
    };
    let preroll = PrerollBuffer::new(config.preroll, preroll_rate);
    let shared = Arc::new(Mutex::new(SharedCapture {
        sample_limit: Some(duration_to_samples(
            MAX_RECORDING_DURATION,
            input_sample_rate,
        )),
        ..SharedCapture::armed(preroll)
    }));
    let error_shared = Arc::clone(&shared);
    let error_callback = move |error: cpal::StreamError| {
        if let Ok(mut state) = error_shared.lock() {
            // An armed stream still needs to surface faults. Once stop has
            // frozen a recording, teardown errors belong to the closing device.
            if !state.recording || state.last_recording_input.is_some() {
                state.stream_error.get_or_insert_with(|| error.to_string());
            }
        }
    };

    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_input_stream::<f32>(
            &device,
            &stream_config,
            channels,
            Arc::clone(&shared),
            allowed.clone(),
            error_callback,
        ),
        cpal::SampleFormat::I16 => build_input_stream::<i16>(
            &device,
            &stream_config,
            channels,
            Arc::clone(&shared),
            allowed.clone(),
            error_callback,
        ),
        cpal::SampleFormat::U16 => build_input_stream::<u16>(
            &device,
            &stream_config,
            channels,
            Arc::clone(&shared),
            allowed.clone(),
            error_callback,
        ),
        format => Err(AudioError::DeviceConfiguration(format!(
            "unsupported sample format: {format:?}"
        ))),
    }?;
    if allowed
        .as_ref()
        .is_some_and(|gate| !gate.load(Ordering::Acquire))
    {
        return Err(AudioError::Cancelled);
    }
    stream
        .play()
        .map_err(|error| AudioError::StreamPlay(error.to_string()))?;
    // Opening a device can block before play succeeds. Budget the first
    // frame from a live stream, preserving any callback that already ran.
    shared
        .lock()
        .map_err(|_| AudioError::StreamFailure("capture buffer lock poisoned".into()))?
        .last_armed_input
        .get_or_insert_with(recording_input_time);

    Ok(CpalStartup {
        input_sample_rate,
        fell_back_to_default,
        shared,
        stream,
    })
}

#[cfg(not(target_os = "windows"))]
fn start_cpal_capture(_config: CaptureConfig) -> Result<ActiveCapture, AudioError> {
    Err(AudioError::UnsupportedPlatform)
}

#[cfg(target_os = "windows")]
fn build_input_stream<T>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    channels: u16,
    shared: Arc<Mutex<SharedCapture>>,
    allowed: Option<Arc<AtomicBool>>,
    error_callback: impl FnMut(cpal::StreamError) + Send + 'static,
) -> Result<cpal::Stream, AudioError>
where
    T: cpal::SizedSample + cpal::Sample,
    f32: cpal::FromSample<T>,
{
    use cpal::traits::DeviceTrait;
    let mut mono = Vec::with_capacity(1024);

    device
        .build_input_stream(
            config,
            move |data: &[T], _| {
                if allowed
                    .as_ref()
                    .is_some_and(|gate| !gate.load(Ordering::Acquire))
                {
                    return;
                }
                // Convert and downmix directly into the mono buffer. The old
                // path first allocated a full interleaved f32 copy on every
                // callback, briefly doubling callback memory and copy work.
                let channel_count = channels as usize;
                mono.clear();
                if channel_count != 0 {
                    mono.extend(data.chunks_exact(channel_count).map(|frame| {
                        frame
                            .iter()
                            .copied()
                            .map(|sample| cpal::Sample::to_sample::<f32>(sample))
                            .sum::<f32>()
                            / channel_count as f32
                    }));
                }
                let current_level = meter(&mono);
                if let Ok(mut state) = shared.lock() {
                    if allowed
                        .as_ref()
                        .is_some_and(|gate| !gate.load(Ordering::Acquire))
                    {
                        return;
                    }
                    state.level = current_level;
                    if state.recording {
                        // Already recording: append directly to the take. The
                        // ring stays empty so a later start cannot double-count.
                        state.append_recording_frames(&mut mono, recording_input_time());
                    } else if !mono.is_empty() && state.stream_error.is_none() {
                        // Armed: retain only the latest preroll window.
                        let now = recording_input_time();
                        state.check_input_timeout(now);
                        if state.stream_error.is_some() {
                            return;
                        }
                        state.last_armed_input = Some(now);
                        state.preroll.extend(&mono);
                    }
                }
            },
            error_callback,
            None,
        )
        .map_err(|error| AudioError::StreamBuild(error.to_string()))
}

/// Opening the device blocks until WASAPI reports the stream started, so the
/// wait runs on the blocking pool rather than a tokio worker.
async fn start_cpal_capture_off_runtime(
    config: CaptureConfig,
) -> Result<ActiveCapture, AudioError> {
    tokio::task::spawn_blocking(move || start_cpal_capture(config))
        .await
        .map_err(|_| AudioError::StreamFailure("audio stream start task failed".into()))?
}

fn drop_active_stream(active: &mut ActiveCapture) {
    #[cfg(target_os = "windows")]
    {
        active.stream_worker.shutdown();
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = active;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn abandoned_finalization_removes_only_its_unclaimed_wav() {
        let directory = tempfile::tempdir().unwrap();
        let config = CaptureConfig {
            artifact_directory: Some(directory.path().to_owned()),
            ..CaptureConfig::default()
        };
        let samples: Vec<f32> = (0..24_000).map(|i| (i as f32 * 0.1).sin() * 0.2).collect();
        let artifact = finalize_samples(samples, TARGET_SAMPLE_RATE, &config, false).unwrap();
        let path = artifact.path.clone();
        let retained = directory.path().join("unrelated.wav");
        fs::write(&retained, b"retained").unwrap();
        drop(PendingArtifact(Some(Ok(artifact))));
        assert!(!path.exists());
        assert!(retained.exists());
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires explicitly selected virtual input and native audio permission"]
    fn native_virtual_input_reopens_after_enumeration_thread_exits() {
        let id = std::env::var("LVI_NATIVE_TEST_INPUT")
            .expect("set LVI_NATIVE_TEST_INPUT to the virtual cable's name-based ID");
        assert_eq!(id, "name:CABLE Output (VB-Audio Virtual Cable)");
        eprintln!("native audio probe: enumerate on a short-lived thread");
        let devices = thread::spawn(list_cpal_devices).join().unwrap().unwrap();
        assert!(devices.iter().any(|device| device.id == id));
        for attempt in 1..=2 {
            eprintln!("native audio probe: open {attempt}");
            let config = CaptureConfig {
                device_id: Some(id.clone()),
                fallback_to_default: false,
                ..CaptureConfig::default()
            };
            let mut active = start_cpal_capture(config).unwrap();
            drop_active_stream(&mut active);
            eprintln!("native audio probe: closed {attempt}");
        }
        // No recording is promoted and no WAV is written by this probe.
    }

    #[cfg(target_os = "windows")]
    #[tokio::test(flavor = "current_thread")]
    async fn stopping_a_stream_does_not_block_the_async_runtime() {
        let directory = tempfile::tempdir().unwrap();
        let shared = Arc::new(Mutex::new(SharedCapture {
            samples: (0..24_000).map(|i| (i as f32 * 0.1).sin() * 0.2).collect(),
            recording: true,
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&shared, directory.path());
        let (shutdown, shutdown_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        capture.active.as_mut().unwrap().stream_worker = StreamWorker {
            shutdown,
            thread: Some(thread::spawn(move || {
                shutdown_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(2));
            })),
        };
        let started = std::time::Instant::now();
        let release_stream = async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let elapsed = started.elapsed();
            let _ = release.send(());
            elapsed
        };
        let (result, timer_elapsed) = tokio::join!(capture.stop(), release_stream);
        result.unwrap().remove().unwrap();
        assert!(
            timer_elapsed < Duration::from_secs(1),
            "runtime blocked for {timer_elapsed:?}"
        );
    }

    #[tokio::test]
    async fn snapshot_keeps_capture_active_and_final_audio_complete() {
        let directory = tempfile::tempdir().unwrap();
        let config = CaptureConfig {
            artifact_directory: Some(directory.path().to_owned()),
            ..CaptureConfig::default()
        };
        let samples: Vec<f32> = (0..24_000).map(|i| (i as f32 * 0.1).sin() * 0.2).collect();
        let shared = Arc::new(Mutex::new(SharedCapture {
            samples: samples.clone(),
            recording: true,
            ..SharedCapture::default()
        }));
        let mut capture = CpalAudioCapture {
            recording: true,
            final_tail: None,
            spool: None,
            #[cfg(target_os = "windows")]
            reopen: None,
            active: Some(ActiveCapture {
                config,
                input_sample_rate: TARGET_SAMPLE_RATE,
                fell_back_to_default: false,
                shared: Arc::clone(&shared),
                #[cfg(target_os = "windows")]
                stream_worker: StreamWorker {
                    shutdown: mpsc::channel().0,
                    thread: None,
                },
            }),
        };
        let snapshot = capture.snapshot(Duration::ZERO).unwrap();
        shared.lock().unwrap().samples.extend_from_slice(&samples);
        assert_eq!(
            capture
                .snapshot(Duration::from_secs(1))
                .unwrap()
                .samples
                .len(),
            24_000
        );
        let partial = snapshot.into_artifact().unwrap();
        assert_eq!(partial.sample_count, 24_000);
        assert_eq!(capture.state(), CaptureState::Capturing);
        assert!(shared.lock().unwrap().recording);
        let complete = capture.stop().await.unwrap();
        assert_eq!(complete.sample_count, 48_000);
        assert_eq!(capture.state(), CaptureState::Idle);
        assert_ne!(partial.path, complete.path);
        partial.remove().unwrap();
        complete.remove().unwrap();
    }

    fn recording_capture(shared: &Arc<Mutex<SharedCapture>>, directory: &Path) -> CpalAudioCapture {
        CpalAudioCapture {
            recording: true,
            final_tail: None,
            spool: None,
            #[cfg(target_os = "windows")]
            reopen: None,
            active: Some(ActiveCapture {
                config: CaptureConfig {
                    artifact_directory: Some(directory.to_owned()),
                    ..CaptureConfig::default()
                },
                input_sample_rate: TARGET_SAMPLE_RATE,
                fell_back_to_default: false,
                shared: Arc::clone(shared),
                #[cfg(target_os = "windows")]
                stream_worker: StreamWorker {
                    shutdown: mpsc::channel().0,
                    thread: None,
                },
            }),
        }
    }

    #[test]
    fn probe_copies_only_the_unseen_tail_and_finds_certain_voice() {
        let directory = tempfile::tempdir().unwrap();
        // 1 s of speech, then 0.5 s of a pure DC offset (not voice).
        let mut samples: Vec<f32> = (0..24_000).map(|i| (i as f32 * 0.1).sin() * 0.2).collect();
        samples.extend(std::iter::repeat_n(0.3, 12_000));
        let shared = Arc::new(Mutex::new(SharedCapture {
            samples,
            recording: true,
            ..SharedCapture::default()
        }));
        let capture = recording_capture(&shared, directory.path());
        let frame = Duration::from_millis(20);
        let probe = capture
            .probe(Duration::from_millis(250), Duration::from_millis(760))
            .unwrap()
            .unwrap();
        assert_eq!(probe.duration(), Duration::from_millis(1_250));
        // Frames start at the tail; speech ends on a frame boundary here.
        assert_eq!(probe.tail.len(), 17_760);
        assert_eq!(
            probe.quiet_after_voice(frame, 0.2),
            Some(Duration::from_millis(500))
        );
        // Only the offset is unseen: nothing in it is certainly voice.
        let quiet = capture
            .probe(Duration::ZERO, Duration::from_millis(1_000))
            .unwrap()
            .unwrap();
        assert_eq!(quiet.tail.len(), 12_000);
        assert_eq!(quiet.quiet_after_voice(frame, 0.2), None);
        // A boundary before `since` never copies audio before it.
        let clamped = capture
            .probe(Duration::from_millis(1_400), Duration::ZERO)
            .unwrap()
            .unwrap();
        assert_eq!(clamped.tail.len(), 2_400);
        // The stream error that fails a snapshot fails a probe too.
        shared.lock().unwrap().stream_error = Some("device disconnected".into());
        let error = capture.probe(Duration::ZERO, Duration::ZERO);
        #[cfg(target_os = "windows")]
        assert!(matches!(error, Err(AudioError::Recovering)));
        #[cfg(not(target_os = "windows"))]
        assert!(matches!(error, Err(AudioError::StreamFailure(_))));
    }

    #[tokio::test]
    async fn a_stopped_recording_hands_only_the_audio_after_the_mark_to_its_tail() {
        let directory = tempfile::tempdir().unwrap();
        let samples: Vec<f32> = (0..24_000).map(|i| (i as f32 * 0.1).sin() * 0.2).collect();
        let shared = Arc::new(Mutex::new(SharedCapture {
            samples: samples.clone(),
            recording: true,
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&shared, directory.path());
        let tail = FinalTail::default();
        assert!(capture.retain_final_tail(tail.clone()));
        // The snapshot that starts at a mark starts at exactly that sample.
        let mark = 9_001;
        let from_mark = capture
            .snapshot(raw_position(mark, TARGET_SAMPLE_RATE))
            .unwrap();
        assert_eq!(from_mark.samples, samples[mark..]);
        assert!(tail.advance(mark));
        assert!(
            tail.take().is_none(),
            "nothing is handed over while recording"
        );
        let artifact = capture.stop().await.unwrap();
        assert_eq!(artifact.sample_count, samples.len());
        assert!(!tail.advance(mark + 1), "the mark is frozen once stopped");
        let sealed = tail.take().unwrap();
        assert_eq!((sealed.from, sealed.total), (mark, samples.len()));
        let audio = sealed.audio.unwrap();
        assert_eq!(audio.samples, samples[mark..]);
        assert_eq!(audio.input_sample_rate(), TARGET_SAMPLE_RATE);
        assert!(audio.config().prepares_like(&CaptureConfig::default()));
        let _ = fs::remove_file(artifact.path);

        // A cancelled take, and a mark at the start, copy nothing.
        let shared = Arc::new(Mutex::new(SharedCapture {
            samples: samples.clone(),
            recording: true,
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&shared, directory.path());
        let cancelled = FinalTail::default();
        assert!(capture.retain_final_tail(cancelled.clone()));
        assert!(cancelled.advance(mark));
        capture.cancel().await.unwrap();
        let sealed = cancelled.take().unwrap();
        assert!(sealed.audio.is_none());
        assert!(!cancelled.advance(1));
        let start = FinalTail::default();
        start.seal(&samples, TARGET_SAMPLE_RATE, &CaptureConfig::default());
        assert!(start.take().unwrap().audio.is_none());
        // An idle capture cannot hand anything over.
        assert!(!CpalAudioCapture::new().retain_final_tail(FinalTail::default()));
    }

    #[tokio::test]
    async fn stream_failure_keeps_the_audio_captured_before_it() {
        let directory = tempfile::tempdir().unwrap();
        let samples: Vec<f32> = (0..24_000).map(|i| (i as f32 * 0.1).sin() * 0.2).collect();
        let shared = Arc::new(Mutex::new(SharedCapture {
            samples,
            recording: true,
            stream_error: Some("device disconnected".into()),
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&shared, directory.path());
        let artifact = capture.stop().await.unwrap();
        assert_eq!(artifact.sample_count, 24_000);
        assert_eq!(artifact.warning.as_deref(), Some("device disconnected"));
        assert!(artifact.path.is_file());
        assert_eq!(capture.state(), CaptureState::Idle);
        artifact.remove().unwrap();
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn reopened_device_preserves_the_prefix_and_original_sample_rate() {
        let directory = tempfile::tempdir().unwrap();
        let prefix = vec![0.7; 12];
        let original = Arc::new(Mutex::new(SharedCapture {
            samples: prefix.clone(),
            recording: true,
            stream_error: Some("device disconnected".into()),
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&original, directory.path());
        let mut next = SharedCapture::armed(PrerollBuffer::with_capacity(2));
        next.preroll.extend(&[0.2, 0.2]);
        let next = Arc::new(Mutex::new(next));
        let mut replacement = recording_capture(&next, directory.path())
            .active
            .take()
            .unwrap();
        replacement.input_sample_rate = TARGET_SAMPLE_RATE / 2;

        assert!(capture.adopt_reopened_stream(replacement, recording_input_time()));
        assert_eq!(
            capture.active.as_ref().unwrap().input_sample_rate,
            TARGET_SAMPLE_RATE
        );
        let mut shared = next.lock().unwrap();
        shared.append_recording_frames(&mut [0.2, 0.2], recording_input_time());
        let (samples, warning) = shared.finish_recording().unwrap();
        assert_eq!(&samples[..prefix.len()], prefix.as_slice());
        assert_eq!(samples.len(), prefix.len() + 8);
        assert_eq!(warning, None);
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn delayed_reopen_keeps_the_whole_candidate_and_stop_revokes_admission() {
        let directory = tempfile::tempdir().unwrap();
        let original = Arc::new(Mutex::new(SharedCapture {
            samples: vec![0.1; TARGET_SAMPLE_RATE as usize],
            recording: true,
            stream_error: Some("device disconnected".into()),
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&original, directory.path());
        let now = Duration::from_secs(10);
        assert!(matches!(
            capture.snapshot(Duration::ZERO),
            Err(AudioError::Recovering)
        ));
        let (sender, receiver) = mpsc::sync_channel(1);
        let mut candidate = None;
        let mut gate = None;
        capture.reopen = Some(capture.start_reopen(now, |config, allowed| {
            let mut shared =
                SharedCapture::armed(PrerollBuffer::new(config.preroll, TARGET_SAMPLE_RATE));
            shared
                .preroll
                .extend(&vec![0.2; TARGET_SAMPLE_RATE as usize]);
            shared
                .preroll
                .extend(&vec![0.3; TARGET_SAMPLE_RATE as usize]);
            candidate = Some(
                recording_capture(&Arc::new(Mutex::new(shared)), directory.path())
                    .active
                    .take()
                    .unwrap(),
            );
            gate = Some(allowed);
            Some(receiver)
        }));
        assert!(capture.poll_reopen(now + Duration::from_secs(1)));
        assert!(matches!(
            capture.snapshot(Duration::ZERO),
            Err(AudioError::Recovering)
        ));
        sender.send(Ok(candidate.take().unwrap())).unwrap();
        assert!(capture.poll_reopen(now + Duration::from_millis(2900)));
        let samples = capture.snapshot(Duration::ZERO).unwrap().samples;
        let rate = TARGET_SAMPLE_RATE as usize;
        assert_eq!(samples.len(), 3 * rate);
        assert!(samples[rate..2 * rate].iter().all(|&sample| sample == 0.2));
        assert!(samples[2 * rate..].iter().all(|&sample| sample == 0.3));

        // An outstanding reopen is revoked on stop. Even an already-built
        // candidate cannot be adopted once the take has ended.
        capture.reopen = Some(capture.start_reopen(now, |_, allowed| {
            gate = Some(allowed);
            Some(mpsc::channel().1)
        }));
        let late = recording_capture(&original, directory.path())
            .active
            .take()
            .unwrap();
        let stop = capture.stop().await;
        if let Ok(artifact) = stop {
            artifact.remove().unwrap();
        }
        assert!(!gate.unwrap().load(Ordering::Acquire));
        assert!(!capture.poll_reopen(now + Duration::from_secs(1)));
        assert!(!capture.adopt_reopened_stream(late, now + Duration::from_secs(1)));
    }

    #[cfg(target_os = "windows")]
    #[tokio::test]
    async fn cancel_consumes_checkpoint_before_stalled_driver_returns() {
        let directory = tempfile::tempdir().unwrap();
        let storage =
            crate::storage::Storage::open(&directory.path().join("history.sqlite")).unwrap();
        let shared = Arc::new(Mutex::new(SharedCapture {
            recording: true,
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&shared, directory.path());
        capture.spool = Some(spool::CaptureSpool::fixture(&storage, &shared));
        let checkpoint = capture.checkpoint().unwrap();
        let (shutdown, shutdown_rx) = mpsc::channel();
        let (stalled, stalled_rx) = tokio::sync::oneshot::channel();
        let (release, release_rx) = mpsc::channel();
        capture.active.as_mut().unwrap().stream_worker = StreamWorker {
            shutdown,
            thread: Some(thread::spawn(move || {
                shutdown_rx.recv().unwrap();
                stalled.send(()).unwrap();
                let _ = release_rx.recv();
            })),
        };
        let cancel = capture.cancel();
        let verify = async {
            stalled_rx.await.unwrap();
            assert!(!storage
                .capture_spool_pending(&checkpoint.token, checkpoint.epoch)
                .unwrap());
            assert!(!checkpoint.path.exists());
            release.send(()).unwrap();
        };
        let (cancelled, ()) = tokio::join!(cancel, verify);
        cancelled.unwrap();
    }

    #[tokio::test]
    async fn stream_failure_before_any_audio_still_fails_the_take() {
        let directory = tempfile::tempdir().unwrap();
        let shared = Arc::new(Mutex::new(SharedCapture {
            recording: true,
            stream_error: Some("device disconnected".into()),
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&shared, directory.path());
        assert!(matches!(
            capture.stop().await,
            Err(AudioError::StreamFailure(message)) if message == "device disconnected"
        ));
        assert_eq!(capture.state(), CaptureState::Idle);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn missing_input_frames_latch_a_failure_even_if_input_resumes_before_polling() {
        let mut shared = SharedCapture::default();
        shared.begin_recording();
        let started = shared.last_recording_input.unwrap();
        let first = started + INPUT_FRAME_TIMEOUT - Duration::from_millis(1);
        shared.append_recording_frames(&mut [0.0; 4], first);
        // Digital silence delivered complete frames. Empty buffers do not.
        let next = first + INPUT_FRAME_TIMEOUT;
        shared.append_recording_frames(&mut [], next - Duration::from_millis(1));
        assert_eq!(shared.last_recording_input, Some(first));
        shared.append_recording_frames(&mut [1.0; 4], next);
        let (frames, warning) = shared.finish_recording().unwrap();
        assert_eq!(frames, vec![0.0; 4]);
        assert_eq!(warning.as_deref(), Some(INPUT_FRAME_TIMEOUT_ERROR));
    }

    #[test]
    fn stopping_before_the_first_watchdog_poll_detects_an_expired_input_deadline() {
        let directory = tempfile::tempdir().unwrap();
        let shared = Arc::new(Mutex::new(SharedCapture {
            recording: true,
            last_recording_input: Some(Duration::ZERO),
            ..SharedCapture::default()
        }));
        let mut capture = recording_capture(&shared, directory.path());
        capture.freeze_input_deadline(|| INPUT_FRAME_TIMEOUT);
        assert!(matches!(
            capture.finish(false),
            Err(AudioError::StreamFailure(message)) if message == INPUT_FRAME_TIMEOUT_ERROR
        ));
    }

    #[test]
    fn a_healthy_take_finishes_without_a_warning() {
        let mut shared = SharedCapture {
            samples: vec![0.1; 8],
            recording: true,
            ..SharedCapture::default()
        };
        let (samples, warning) = shared.finish_recording().unwrap();
        assert_eq!(samples.len(), 8);
        assert_eq!(warning, None);
        assert!(!shared.recording);
        assert!(shared.samples.is_empty());
    }

    #[test]
    fn device_ids_do_not_depend_on_enumeration_order() {
        assert_eq!(
            device_id_from_name("ヘッドセット (SOUNDPEATS Air5 Pro)"),
            "name:ヘッドセット (SOUNDPEATS Air5 Pro)"
        );
    }

    #[test]
    fn legacy_device_ids_resolve_by_name_after_reordering() {
        assert_eq!(
            device_name_from_id("2:ヘッドセット (SOUNDPEATS Air5 Pro)"),
            Some("ヘッドセット (SOUNDPEATS Air5 Pro)")
        );
        assert_eq!(
            device_name_from_id("name:Microphone: USB"),
            Some("Microphone: USB")
        );
        assert_eq!(device_name_from_id("not-an-id"), None);
    }

    #[test]
    fn no_saved_microphone_opens_the_default_device() {
        let present = ["USB Microphone"];
        for fallback in [false, true] {
            assert_eq!(
                choose_input_device(None, &present, true, fallback).unwrap(),
                InputDeviceChoice::Default { fell_back: false }
            );
        }
    }

    #[test]
    fn a_present_saved_microphone_is_used() {
        let present = ["USB Microphone", "ヘッドセット (SOUNDPEATS Air5 Pro)"];
        for fallback in [false, true] {
            assert_eq!(
                choose_input_device(
                    Some("name:ヘッドセット (SOUNDPEATS Air5 Pro)"),
                    &present,
                    true,
                    fallback,
                )
                .unwrap(),
                InputDeviceChoice::Named("ヘッドセット (SOUNDPEATS Air5 Pro)")
            );
            // A legacy index-based id resolves by name too.
            assert_eq!(
                choose_input_device(Some("7:USB Microphone"), &present, false, fallback).unwrap(),
                InputDeviceChoice::Named("USB Microphone")
            );
        }
    }

    #[test]
    fn a_missing_saved_microphone_falls_back_to_the_default_when_allowed() {
        let present = ["USB Microphone"];
        for missing in [
            "name:ヘッドセット (SOUNDPEATS Air5 Pro)",
            "not-an-id",
            "name:",
        ] {
            assert_eq!(
                choose_input_device(Some(missing), &present, true, true).unwrap(),
                InputDeviceChoice::Default { fell_back: true },
                "{missing}"
            );
        }
        assert_eq!(
            choose_input_device(Some("name:Headset"), &[], true, true).unwrap(),
            InputDeviceChoice::Default { fell_back: true }
        );
    }

    #[test]
    fn without_fallback_a_missing_saved_microphone_is_not_found() {
        // The Settings microphone test tests the chosen device; it must not
        // silently measure another one.
        let present = ["USB Microphone"];
        for missing in ["name:Headset", "not-an-id"] {
            let error = choose_input_device(Some(missing), &present, true, false).unwrap_err();
            assert!(matches!(&error, AudioError::DeviceNotFound(id) if id == missing));
            assert!(error
                .to_string()
                .starts_with("audio input device not found"));
        }
    }

    #[test]
    fn no_default_device_is_not_found_even_with_fallback() {
        let present = ["USB Microphone"];
        assert!(matches!(
            choose_input_device(None, &present, false, true),
            Err(AudioError::DeviceNotFound(id)) if id == "default"
        ));
        assert!(matches!(
            choose_input_device(Some("name:Headset"), &present, false, true),
            Err(AudioError::DeviceNotFound(id)) if id == "name:Headset"
        ));
    }

    #[test]
    fn captures_do_not_fall_back_unless_they_opt_in() {
        assert!(!CaptureConfig::default().fallback_to_default);
        let capture = CpalAudioCapture::new();
        assert!(!capture.uses_fallback_device());
    }

    #[test]
    fn converts_interleaved_stereo_to_mono() {
        let mono = interleaved_to_mono(&[1.0, -1.0, 0.5, 0.25], 2);
        assert_eq!(mono, vec![0.0, 0.375]);
    }

    #[test]
    fn resampling_preserves_duration_and_interpolates() {
        let source = vec![0.0, 1.0, 0.0, -1.0];
        let upsampled = resample_linear(&source, 4, 8);
        assert_eq!(upsampled.len(), 8);
        assert!((upsampled[1] - 0.5).abs() < 1e-6);
        assert_eq!(resample_linear(&source, 4, 2).len(), 2);
    }

    #[test]
    fn owned_resampling_matches_borrowed_resampling() {
        let source: Vec<f32> = (0..997).map(|index| (index as f32 * 0.17).sin()).collect();
        for target_rate in [16_000, 24_000, 48_000] {
            let expected = resample_linear(&source, 48_000, target_rate);
            let actual = resample_linear_owned(source.clone(), 48_000, target_rate);
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn combined_vad_meter_matches_standalone_meter() {
        let samples = [0.0, 0.25, -0.5, f32::NAN, 2.0, 0.0];
        let (_, combined) = EnergyVad::new(EnergyVadConfig::default())
            .analyze_with_meter(&samples, TARGET_SAMPLE_RATE);
        assert_eq!(combined, meter(&samples));
    }

    #[test]
    fn manual_gain_increases_quiet_audio_without_clipping() {
        let mut samples: Vec<f32> = (0..2_400)
            .map(|index| (index as f32 * 0.07).sin() * 0.05)
            .collect();
        let before = meter(&samples).rms;
        enhance_audio(
            &mut samples,
            TARGET_SAMPLE_RATE,
            AudioEnhancementConfig {
                noise_suppression: NoiseSuppressionLevel::Off,
                gain: 2.0,
                automatic_gain: false,
            },
        );
        let after = meter(&samples);
        assert!(after.rms > before * 1.7);
        assert!(after.peak <= 1.0);
        assert!(samples.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn high_noise_suppression_attenuates_quiet_frames() {
        let noise: Vec<f32> = (0..2_400)
            .map(|index| if index % 2 == 0 { 0.006 } else { -0.006 })
            .collect();
        let speech: Vec<f32> = (0..2_400)
            .map(|index| (index as f32 * 0.11).sin() * 0.12)
            .collect();
        let mut off = [noise.clone(), speech.clone()].concat();
        let mut high = off.clone();
        enhance_audio(
            &mut off,
            TARGET_SAMPLE_RATE,
            AudioEnhancementConfig {
                noise_suppression: NoiseSuppressionLevel::Off,
                gain: 1.0,
                automatic_gain: false,
            },
        );
        enhance_audio(
            &mut high,
            TARGET_SAMPLE_RATE,
            AudioEnhancementConfig {
                noise_suppression: NoiseSuppressionLevel::High,
                gain: 1.0,
                automatic_gain: false,
            },
        );
        let quiet_tail = 1_200..2_400;
        assert!(meter(&high[quiet_tail.clone()]).rms < meter(&off[quiet_tail]).rms * 0.5);
        assert!(meter(&high[2_640..]).rms > meter(&off[2_640..]).rms * 0.8);
    }

    #[test]
    fn enhancement_sanitizes_non_finite_samples() {
        let mut samples = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25];
        enhance_audio(
            &mut samples,
            TARGET_SAMPLE_RATE,
            AudioEnhancementConfig::default(),
        );
        assert!(samples.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn rejects_short_audio_before_writing_artifact() {
        let config = CaptureConfig {
            minimum_duration: Duration::from_millis(100),
            ..CaptureConfig::default()
        };
        let error = finalize_samples(vec![0.5; 2_399], TARGET_SAMPLE_RATE, &config, false)
            .expect_err("short input must be rejected");
        assert!(matches!(error, AudioError::TooShort { .. }));
    }

    #[test]
    fn rejects_silent_audio() {
        let config = CaptureConfig {
            minimum_duration: Duration::from_millis(10),
            ..CaptureConfig::default()
        };
        let error = finalize_samples(vec![0.0; 4_800], TARGET_SAMPLE_RATE, &config, false)
            .expect_err("silence must be rejected");
        assert!(matches!(error, AudioError::NoVoiceDetected));
    }

    /// Two seconds each of stationary noise, quiet speech and mains hum, all
    /// far below the energy gate.
    fn quiet_test_signals(rate: u32) -> [(&'static str, Vec<f32>); 3] {
        let mut seed = 94u32;
        let noise: Vec<f32> = (0..rate * 2)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32 * 0.001
            })
            .collect();
        let quiet_speech: Vec<f32> = (0..rate * 2)
            .map(|i| {
                let t = i as f32 / rate as f32;
                let envelope = (t * std::f32::consts::TAU * 3.0).sin().max(0.0);
                (t * std::f32::consts::TAU * 300.0).sin() * envelope * 0.001
            })
            .collect();
        let hum: Vec<f32> = (0..rate * 2)
            .map(|i| (i as f32 / rate as f32 * std::f32::consts::TAU * 60.0).sin() * 0.001)
            .collect();
        [
            ("noise", noise),
            ("quiet speech", quiet_speech),
            ("hum", hum),
        ]
    }

    fn quiet_whisper_config() -> CaptureConfig {
        CaptureConfig {
            processing_profile: AudioProcessingProfile::QuietWhisper,
            ..CaptureConfig::default()
        }
    }

    #[test]
    fn energy_gate_rejects_quiet_speech_and_stationary_noise() {
        let rate = TARGET_SAMPLE_RATE;
        let config = CaptureConfig::default();
        for (name, samples) in quiet_test_signals(rate) {
            assert!(
                matches!(
                    finalize_samples(samples, rate, &config, false),
                    Err(AudioError::NoVoiceDetected)
                ),
                "{name} is rejected by the energy gate",
            );
        }
    }

    #[test]
    fn quiet_whisper_profile_rescues_quiet_speech_but_not_stationary_noise() {
        let rate = TARGET_SAMPLE_RATE;
        let directory = tempfile::tempdir().unwrap();
        let config = CaptureConfig {
            artifact_directory: Some(directory.path().to_owned()),
            ..quiet_whisper_config()
        };
        for (name, samples) in quiet_test_signals(rate) {
            let result = finalize_samples(samples, rate, &config, false);
            if name == "quiet speech" {
                let artifact = result.expect("quiet speech passes the whisper-aware gate");
                assert!(artifact.vad.contains_voice);
                assert!(!artifact.retry_only);
                assert_eq!(artifact.sample_count, rate as usize * 2);
                artifact.remove().unwrap();
            } else {
                assert!(
                    matches!(result, Err(AudioError::NoVoiceDetected)),
                    "{name} is rejected by the whisper-aware gate",
                );
            }
        }
        let silent = CaptureConfig {
            minimum_duration: Duration::from_millis(10),
            ..config.clone()
        };
        assert!(matches!(
            finalize_samples(vec![0.0; 4_800], rate, &silent, false),
            Err(AudioError::NoVoiceDetected)
        ));
        assert!(matches!(
            finalize_samples(vec![0.5; 2_399], rate, &config, false),
            Err(AudioError::TooShort { .. })
        ));
    }

    #[test]
    fn processing_profile_is_part_of_how_audio_is_prepared() {
        let normal = CaptureConfig::default();
        assert_eq!(normal.processing_profile, AudioProcessingProfile::Normal);
        assert_eq!(
            AudioProcessingProfile::default(),
            AudioProcessingProfile::Normal
        );
        let quiet = quiet_whisper_config();
        assert!(normal.prepares_like(&normal.clone()));
        assert!(quiet.prepares_like(&quiet.clone()));
        assert!(!normal.prepares_like(&quiet));
        assert!(!quiet.prepares_like(&normal));
    }

    #[test]
    fn quiet_whisper_probe_finds_voice_the_normal_floor_misses() {
        let rate = TARGET_SAMPLE_RATE as f32;
        // 0.5 s of a 0.01 RMS tone, then 0.3 s of silence.
        let mut tail: Vec<f32> = (0..12_000)
            .map(|i| (i as f32 * std::f32::consts::TAU * 300.0 / rate).sin() * 0.01 * 2f32.sqrt())
            .collect();
        tail.extend(vec![0.0; 7_200]);
        let frame = Duration::from_millis(20);
        let window = Duration::from_millis(800);
        let normal = AudioProbe::for_test(window, tail.clone(), &CaptureConfig::default());
        assert_eq!(normal.quiet_after_voice(frame, 0.2), None);
        let quiet = AudioProbe::for_test(window, tail, &quiet_whisper_config());
        assert_eq!(
            quiet.quiet_after_voice(frame, 0.2),
            Some(Duration::from_millis(300))
        );
    }

    #[test]
    fn quiet_whisper_probe_does_not_take_stationary_noise_for_voice() {
        let frame = Duration::from_millis(20);
        let window = Duration::from_millis(1_100);
        let mut seed = 131u32;
        // 1 s and a partial frame of white noise above the raw voice floor.
        let noise: Vec<f32> = (0..24_007)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f64 / u32::MAX as f64 * 2.0 - 1.0) as f32 * 0.02
            })
            .collect();
        let config = quiet_whisper_config();
        let probe = AudioProbe::for_test(window, noise.clone(), &config);
        assert_eq!(probe.quiet_after_voice(frame, 0.2), None);
        let mut spoken: Vec<f32> = (0..2_400).map(|i| (i as f32 * 0.1).sin() * 0.1).collect();
        spoken.extend(&noise);
        let probe = AudioProbe::for_test(window, spoken, &config);
        assert_eq!(
            probe.quiet_after_voice(frame, 0.2),
            Some(samples_to_duration(noise.len(), TARGET_SAMPLE_RATE))
        );
    }

    #[test]
    fn feature_normalized_models_skip_only_the_quiet_noise_gate() {
        let quiet = quiet_whisper_config();
        let normalized = CaptureConfig {
            feature_normalized_model: true,
            ..quiet.clone()
        };
        assert!(!normalized.prepares_like(&quiet));
        assert!(!quiet.prepares_like(&normalized));
        assert_eq!(quiet.applied_enhancement(), quiet.enhancement);
        assert_eq!(
            normalized.applied_enhancement(),
            AudioEnhancementConfig {
                noise_suppression: NoiseSuppressionLevel::Off,
                ..quiet.enhancement
            }
        );
        let normal = CaptureConfig {
            feature_normalized_model: true,
            ..CaptureConfig::default()
        };
        assert_eq!(normal.applied_enhancement(), normal.enhancement);
    }

    #[test]
    fn quiet_whisper_keeps_disconnect_precedence_and_interrupted_retry_audio() {
        let directory = tempfile::tempdir().unwrap();
        let hum = quiet_test_signals(TARGET_SAMPLE_RATE)[2].1.clone();
        let failing = |samples: Vec<f32>, stream_error: Option<&str>, retain: bool| {
            let shared = Arc::new(Mutex::new(SharedCapture {
                samples,
                recording: true,
                stream_error: stream_error.map(str::to_owned),
                ..SharedCapture::default()
            }));
            let mut capture = recording_capture(&shared, directory.path());
            let config = &mut capture.active.as_mut().unwrap().config;
            config.processing_profile = AudioProcessingProfile::QuietWhisper;
            config.retain_interrupted_audio = retain;
            capture.finish(false)
        };
        // Without a stream failure, audio without voice is simply rejected.
        assert!(matches!(
            failing(vec![0.0; 24_000], None, true),
            Err(AudioError::NoVoiceDetected)
        ));
        // A disconnect turns the rejection into the stream failure.
        assert!(matches!(
            failing(hum.clone(), Some("device disconnected"), false),
            Err(AudioError::StreamFailure(message))
                if message == AudioError::NoVoiceDetected.to_string()
        ));
        assert!(matches!(
            failing(Vec::new(), Some("device disconnected"), true),
            Err(AudioError::StreamFailure(message)) if message == "device disconnected"
        ));
        // Interrupted audio kept for History retry stays retry-only.
        let artifact = failing(hum, Some("device disconnected"), true).unwrap();
        assert!(artifact.retry_only);
        assert!(!artifact.vad.contains_voice);
        assert_eq!(artifact.warning.as_deref(), Some("device disconnected"));
        artifact.remove().unwrap();
    }

    #[test]
    fn energy_vad_reports_voice_and_trailing_silence() {
        let mut samples = vec![0.1; 2_400];
        samples.extend(vec![0.0; 1_200]);
        let vad = EnergyVad::new(EnergyVadConfig {
            minimum_voice_duration: Duration::from_millis(50),
            ..EnergyVadConfig::default()
        })
        .analyze(&samples, TARGET_SAMPLE_RATE);
        assert!(vad.contains_voice);
        assert!(vad.trailing_silence >= Duration::from_millis(40));
    }

    #[test]
    fn state_transitions_reject_invalid_stop_and_cancel() {
        let mut capture = CpalAudioCapture::new();
        assert_eq!(capture.state(), CaptureState::Idle);
        assert!(matches!(
            capture.finish(false),
            Err(AudioError::NotCapturing)
        ));
        assert!(matches!(
            capture.finish(true),
            Err(AudioError::NotCapturing)
        ));
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn duplicate_start_state_is_represented_without_hardware() {
        let shared = Arc::new(Mutex::new(SharedCapture::default()));
        let mut capture = CpalAudioCapture {
            final_tail: None,
            spool: None,
            active: Some(ActiveCapture {
                config: CaptureConfig::default(),
                input_sample_rate: TARGET_SAMPLE_RATE,
                fell_back_to_default: false,
                shared,
            }),
            recording: true,
        };
        assert_eq!(capture.state(), CaptureState::Capturing);
        assert!(capture.active.is_some());
        capture.active = None;
        capture.recording = false;
        assert_eq!(capture.state(), CaptureState::Idle);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn armed_stream_is_idle_until_recording_starts() {
        let shared = Arc::new(Mutex::new(SharedCapture::default()));
        let capture = CpalAudioCapture {
            final_tail: None,
            spool: None,
            active: Some(ActiveCapture {
                config: CaptureConfig::default(),
                input_sample_rate: TARGET_SAMPLE_RATE,
                fell_back_to_default: false,
                shared,
            }),
            recording: false,
        };
        // Armed but not recording: lifecycle still observes Idle and stop fails.
        assert_eq!(capture.state(), CaptureState::Idle);
        assert!(!capture.is_recording());
    }

    #[test]
    fn preroll_buffer_disabled_when_capacity_zero() {
        let mut ring = PrerollBuffer::with_capacity(0);
        ring.extend(&[1.0, 2.0, 3.0]);
        assert_eq!(ring.capacity(), 0);
        assert_eq!(ring.len(), 0);
        assert!(ring.is_empty());
        assert!(ring.drain().is_empty());
    }

    #[test]
    fn preroll_buffer_retains_partial_window_in_order() {
        let mut ring = PrerollBuffer::with_capacity(4);
        ring.extend(&[1.0, 2.0]);
        assert_eq!(ring.len(), 2);
        assert_eq!(ring.snapshot(), vec![1.0, 2.0]);
        assert_eq!(ring.drain(), vec![1.0, 2.0]);
        assert!(ring.is_empty());
    }

    #[test]
    fn preroll_buffer_evicts_oldest_when_full() {
        let mut ring = PrerollBuffer::with_capacity(3);
        ring.extend(&[1.0, 2.0, 3.0, 4.0, 5.0]);
        // Only the latest three samples survive, oldest first.
        assert_eq!(ring.len(), 3);
        assert_eq!(ring.capacity(), 3);
        assert_eq!(ring.snapshot(), vec![3.0, 4.0, 5.0]);
        assert_eq!(ring.drain(), vec![3.0, 4.0, 5.0]);
    }

    #[test]
    fn preroll_buffer_never_exceeds_capacity_across_pushes() {
        let mut ring = PrerollBuffer::with_capacity(2);
        for value in 0..1_000 {
            ring.extend(&[value as f32]);
            assert!(ring.len() <= ring.capacity());
        }
        assert_eq!(ring.snapshot(), vec![998.0, 999.0]);
    }

    #[test]
    fn preroll_buffer_wraps_when_extended_in_chunks() {
        let mut ring = PrerollBuffer::with_capacity(3);
        ring.extend(&[1.0, 2.0, 3.0]);
        ring.extend(&[4.0]);
        ring.extend(&[5.0, 6.0]);
        assert_eq!(ring.snapshot(), vec![4.0, 5.0, 6.0]);
    }

    #[test]
    fn preroll_buffer_sizes_from_duration_and_rate() {
        let ring = PrerollBuffer::new(Duration::from_millis(300), 48_000);
        assert_eq!(ring.capacity(), 14_400);
        let disabled = PrerollBuffer::new(Duration::ZERO, 48_000);
        assert_eq!(disabled.capacity(), 0);
    }

    #[test]
    fn recording_budget_counts_preroll_and_keeps_the_earliest_samples() {
        let mut shared = SharedCapture {
            sample_limit: Some(4),
            ..SharedCapture::armed(PrerollBuffer::with_capacity(2))
        };
        shared.preroll.extend(&[0.1, 0.2]);
        shared.begin_recording();
        let now = shared.last_recording_input.unwrap();
        shared.append_recording_frames(&mut [0.3, 0.4, 0.5], now);
        shared.append_recording_frames(&mut [0.6], now);
        assert_eq!(shared.finish_recording().unwrap().0, [0.1, 0.2, 0.3, 0.4]);
    }

    #[test]
    fn begin_recording_prepends_preroll_and_is_idempotent() {
        let mut shared = SharedCapture::armed(PrerollBuffer::with_capacity(3));
        shared.preroll.extend(&[0.1, 0.2, 0.3]);
        shared.begin_recording();
        // Preroll becomes the head of the recording, ring is drained.
        assert_eq!(shared.samples, vec![0.1, 0.2, 0.3]);
        assert!(shared.recording);
        assert!(shared.preroll.is_empty());
        // Subsequent in-stream samples append after the preroll.
        shared.samples.extend([0.4, 0.5]);
        // A second begin_recording must not wipe accumulated samples.
        shared.begin_recording();
        assert_eq!(shared.samples, vec![0.1, 0.2, 0.3, 0.4, 0.5]);
    }

    #[test]
    fn begin_recording_without_preroll_starts_empty() {
        let mut shared = SharedCapture::armed(PrerollBuffer::with_capacity(0));
        shared.preroll.extend(&[0.9; 10]);
        shared.begin_recording();
        assert!(shared.samples.is_empty());
        assert!(shared.recording);
    }
}
