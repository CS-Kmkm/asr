//! Deterministic energy-based and whisper-aware speech detection.
use super::{duration_to_samples, samples_to_duration, LevelMeter};
use std::time::Duration;

/// Boundary for replacing the deterministic fallback with WebRTC VAD later.
#[cfg(test)]
pub trait VoiceActivityDetector: Send + Sync {
    fn analyze(&self, samples: &[f32], sample_rate: u32) -> VadAnalysis;
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EnergyVadConfig {
    pub frame_duration: Duration,
    pub rms_threshold: f32,
    pub minimum_voice_duration: Duration,
}

impl Default for EnergyVadConfig {
    fn default() -> Self {
        Self {
            frame_duration: Duration::from_millis(20),
            rms_threshold: 0.01,
            minimum_voice_duration: Duration::from_millis(100),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct VadAnalysis {
    pub contains_voice: bool,
    pub voiced_duration: Duration,
    pub trailing_silence: Duration,
}

#[derive(Clone, Copy, Debug)]
pub struct EnergyVad {
    config: EnergyVadConfig,
}

impl EnergyVad {
    pub fn new(config: EnergyVadConfig) -> Self {
        Self { config }
    }
}

#[cfg(test)]
impl VoiceActivityDetector for EnergyVad {
    fn analyze(&self, samples: &[f32], sample_rate: u32) -> VadAnalysis {
        self.analyze_with_meter(samples, sample_rate).0
    }
}

impl EnergyVad {
    /// Computes VAD and the whole-recording meter in one pass over the audio.
    pub(super) fn analyze_with_meter(
        &self,
        samples: &[f32],
        sample_rate: u32,
    ) -> (VadAnalysis, LevelMeter) {
        if samples.is_empty() || sample_rate == 0 {
            return (VadAnalysis::default(), LevelMeter::default());
        }

        let frame_len = duration_to_samples(self.config.frame_duration, sample_rate).max(1);
        let mut voiced_samples = 0usize;
        let mut trailing_silent_samples = 0usize;
        let mut seen_voice = false;
        let mut peak = 0.0f32;
        let mut total_sum_squares = 0.0f64;

        for frame in samples.chunks(frame_len) {
            let mut frame_sum_squares = 0.0f64;
            for &sample in frame {
                let value = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                peak = peak.max(value.abs());
                let square = f64::from(value) * f64::from(value);
                frame_sum_squares += square;
                total_sum_squares += square;
            }
            let frame_rms = (frame_sum_squares / frame.len() as f64).sqrt() as f32;
            if frame_rms >= self.config.rms_threshold {
                voiced_samples += frame.len();
                trailing_silent_samples = 0;
                seen_voice = true;
            } else if seen_voice {
                trailing_silent_samples += frame.len();
            }
        }

        let voiced_duration = samples_to_duration(voiced_samples, sample_rate);
        (
            VadAnalysis {
                contains_voice: voiced_duration >= self.config.minimum_voice_duration,
                voiced_duration,
                trailing_silence: samples_to_duration(trailing_silent_samples, sample_rate),
            },
            LevelMeter {
                rms: (total_sum_squares / samples.len() as f64).sqrt() as f32,
                peak,
            },
        )
    }
}

/// Whisper-aware speech detection of the quiet/whisper processing profile.
/// A frame is voice when its full-band RMS is speech-like and stands above
/// the recording's noise floor, or when its pre-emphasized (high-frequency)
/// energy dominates and stands above its own floor, as in unvoiced
/// whispering. Two consecutive voice frames arm a hangover that keeps soft
/// word endings inside the utterance.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct DualFeatureVad {
    pub(crate) frame_duration: Duration,
    pub(crate) minimum_voice_duration: Duration,
}

impl Default for DualFeatureVad {
    fn default() -> Self {
        Self {
            frame_duration: Duration::from_millis(20),
            minimum_voice_duration: Duration::from_millis(80),
        }
    }
}

/// `DualFeatureVad`'s decisions on one frame.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameActivity {
    /// Voice, onset and hangover included.
    pub(crate) voice: bool,
    /// Voice, or loud enough above the noise floor to continue an utterance.
    pub(crate) continues: bool,
}

/// Levels of every frame and of the whole recording.
struct FrameLevels {
    rms: Vec<f32>,
    /// RMS of the pre-emphasized signal.
    hf_rms: Vec<f32>,
    total_sum_squares: f64,
    peak: f32,
}

#[cfg(test)]
impl VoiceActivityDetector for DualFeatureVad {
    fn analyze(&self, samples: &[f32], sample_rate: u32) -> VadAnalysis {
        self.analyze_with_meter(samples, sample_rate).0
    }
}

impl DualFeatureVad {
    /// Lowest full-band frame RMS that is voice on its own.
    pub(crate) const FULLBAND_RMS: f32 = 0.004_5;
    const HF_RMS: f32 = 0.003_2;
    const HF_RATIO: f32 = 0.55;
    /// Lowest frame RMS that continues an utterance.
    const CONTINUATION_RMS: f32 = 0.000_9;
    /// Multiples of the noise floor (of the same band) a frame must reach.
    const VOICE_OVER_FLOOR: f32 = 1.5;
    const CONTINUATION_OVER_FLOOR: f32 = 1.5;
    const HF_FULLBAND_OVER_FLOOR: f32 = 1.2;
    const PREEMPHASIS: f32 = 0.97;
    const HANGOVER_FRAMES: usize = 6;
    const MIN_CONSECUTIVE: usize = 2;

    /// Computes VAD and the whole-recording meter.
    pub(super) fn analyze_with_meter(
        &self,
        samples: &[f32],
        sample_rate: u32,
    ) -> (VadAnalysis, LevelMeter) {
        if samples.is_empty() || sample_rate == 0 {
            return (VadAnalysis::default(), LevelMeter::default());
        }

        let frame_len = self.frame_len(sample_rate);
        let levels = self.measure(samples, frame_len);
        let mut voiced_samples = 0usize;
        let mut trailing_silent_samples = 0usize;
        let mut seen_voice = false;
        let activity = Self::classify(&levels, samples.len() / frame_len);
        for (frame, activity) in samples.chunks(frame_len).zip(activity) {
            if activity.voice {
                voiced_samples += frame.len();
                trailing_silent_samples = 0;
                seen_voice = true;
            } else if seen_voice {
                trailing_silent_samples += frame.len();
            }
        }

        let voiced_duration = samples_to_duration(voiced_samples, sample_rate);
        (
            VadAnalysis {
                contains_voice: voiced_duration >= self.minimum_voice_duration,
                voiced_duration,
                trailing_silence: samples_to_duration(trailing_silent_samples, sample_rate),
            },
            LevelMeter {
                rms: (levels.total_sum_squares / samples.len() as f64).sqrt() as f32,
                peak: levels.peak,
            },
        )
    }

    /// The decisions on each `frame_duration` chunk of `samples`, in order.
    /// `samples` must be the whole window: its noise floor is relative to it.
    pub(crate) fn frame_activity(&self, samples: &[f32], sample_rate: u32) -> Vec<FrameActivity> {
        if samples.is_empty() || sample_rate == 0 {
            return Vec::new();
        }
        let frame_len = self.frame_len(sample_rate);
        Self::classify(&self.measure(samples, frame_len), samples.len() / frame_len)
    }

    fn frame_len(&self, sample_rate: u32) -> usize {
        duration_to_samples(self.frame_duration, sample_rate).max(1)
    }

    fn measure(&self, samples: &[f32], frame_len: usize) -> FrameLevels {
        let frames = samples.len().div_ceil(frame_len);
        let mut levels = FrameLevels {
            rms: Vec::with_capacity(frames),
            hf_rms: Vec::with_capacity(frames),
            total_sum_squares: 0.0,
            peak: 0.0,
        };
        let mut previous = 0.0f32;
        for frame in samples.chunks(frame_len) {
            let mut frame_sum_squares = 0.0f64;
            let mut hf_sum_squares = 0.0f64;
            for &sample in frame {
                let value = if sample.is_finite() {
                    sample.clamp(-1.0, 1.0)
                } else {
                    0.0
                };
                levels.peak = levels.peak.max(value.abs());
                let square = f64::from(value) * f64::from(value);
                frame_sum_squares += square;
                levels.total_sum_squares += square;
                // First-order pre-emphasis, continuous across frames.
                let emphasized = value - Self::PREEMPHASIS * previous;
                previous = value;
                hf_sum_squares += f64::from(emphasized) * f64::from(emphasized);
            }
            let rms = |sum_squares: f64| (sum_squares / frame.len() as f64).sqrt() as f32;
            levels.rms.push(rms(frame_sum_squares));
            levels.hf_rms.push(rms(hf_sum_squares));
        }
        levels
    }

    /// Classifies every frame. Only the `complete` full-length frames define
    /// the noise floors, or the single partial one when there is none.
    fn classify(levels: &FrameLevels, complete: usize) -> Vec<FrameActivity> {
        let complete = complete.max(1);
        let floor = super::dsp::floor_of_levels(&levels.rms[..complete]);
        let hf_floor = super::dsp::floor_of_levels(&levels.hf_rms[..complete]);
        let fullband_gate = Self::FULLBAND_RMS.max(Self::VOICE_OVER_FLOOR * floor);
        let hf_gate = Self::HF_RMS.max(Self::VOICE_OVER_FLOOR * hf_floor);
        let hf_fullband_gate = Self::HF_FULLBAND_OVER_FLOOR * floor;
        let continuation_gate = Self::CONTINUATION_RMS.max(Self::CONTINUATION_OVER_FLOOR * floor);
        let mut consecutive_active = 0usize;
        let mut hangover_remaining = 0usize;
        levels
            .rms
            .iter()
            .zip(&levels.hf_rms)
            .map(|(&rms, &hf_rms)| {
                let mut voice = rms >= fullband_gate
                    || (hf_rms >= hf_gate
                        && hf_rms / rms.max(1e-6) >= Self::HF_RATIO
                        && rms >= hf_fullband_gate);
                if voice {
                    consecutive_active += 1;
                    if consecutive_active >= Self::MIN_CONSECUTIVE {
                        hangover_remaining = Self::HANGOVER_FRAMES;
                    }
                } else {
                    consecutive_active = 0;
                    if hangover_remaining > 0 {
                        hangover_remaining -= 1;
                        voice = true;
                    }
                }
                FrameActivity {
                    voice,
                    continues: voice || rms >= continuation_gate,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 16_000;
    const FRAME: usize = 320;

    fn lcg_noise(count: usize, rms: f32, mut seed: u32) -> Vec<f32> {
        let amplitude = rms * 3f32.sqrt();
        (0..count)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f64 / 4_294_967_296.0 * 2.0 - 1.0) as f32 * amplitude
            })
            .collect()
    }

    fn tone(count: usize, frequency: f32, rms: f32) -> Vec<f32> {
        (0..count)
            .map(|i| {
                (i as f32 * std::f32::consts::TAU * frequency / RATE as f32).sin()
                    * rms
                    * 2f32.sqrt()
            })
            .collect()
    }

    #[test]
    fn high_frequency_whisper_passes_where_the_energy_gate_and_a_low_tone_fail() {
        let silence = vec![0.0; 1_600];
        let whisper = [
            silence.clone(),
            lcg_noise(3_200, 0.003, 113),
            silence.clone(),
        ]
        .concat();
        let low = [silence.clone(), tone(3_200, 300.0, 0.003), silence].concat();
        let dual = DualFeatureVad::default();
        let energy = EnergyVad::new(EnergyVadConfig::default());
        let detected = dual.analyze(&whisper, RATE);
        assert!(detected.contains_voice);
        assert!(detected.voiced_duration >= Duration::from_millis(200));
        assert!(!energy.analyze(&whisper, RATE).contains_voice);
        // The same level without high-frequency energy is not whispering.
        assert!(!dual.analyze(&low, RATE).contains_voice);
    }

    #[test]
    fn digital_silence_and_low_hum_are_not_voice() {
        let dual = DualFeatureVad::default();
        assert!(!dual.analyze(&vec![0.0; RATE as usize], RATE).contains_voice);
        assert!(
            !dual
                .analyze(&tone(RATE as usize, 60.0, 0.003), RATE)
                .contains_voice
        );
        assert_eq!(
            dual.analyze_with_meter(&[], RATE),
            (VadAnalysis::default(), LevelMeter::default())
        );
        assert_eq!(
            dual.analyze_with_meter(&[0.5; 10], 0),
            (VadAnalysis::default(), LevelMeter::default())
        );
    }

    #[test]
    fn two_voice_frames_arm_the_hangover_and_one_does_not() {
        let dual = DualFeatureVad::default();
        let ms = Duration::from_millis;
        let mut onset = vec![0.1; 2 * FRAME];
        onset.extend(vec![0.0; 20 * FRAME]);
        let analysis = dual.analyze(&onset, RATE);
        // Two voice frames and six hangover frames.
        assert_eq!(analysis.voiced_duration, ms(160));
        assert_eq!(analysis.trailing_silence, ms(280));
        assert!(analysis.contains_voice);
        let mut activity = vec![true; 8];
        activity.extend(vec![false; 14]);
        let voice: Vec<bool> = dual
            .frame_activity(&onset, RATE)
            .iter()
            .map(|frame| frame.voice)
            .collect();
        assert_eq!(voice, activity);

        let mut blip = vec![0.1; FRAME];
        blip.extend(vec![0.0; 21 * FRAME]);
        let analysis = dual.analyze(&blip, RATE);
        assert_eq!(analysis.voiced_duration, ms(20));
        assert_eq!(analysis.trailing_silence, ms(420));
        assert!(!analysis.contains_voice);
    }

    #[test]
    fn combined_meter_matches_standalone_meter() {
        let samples = [0.0, 0.25, -0.5, f32::NAN, 2.0, 0.0];
        let (_, combined) = DualFeatureVad::default().analyze_with_meter(&samples, RATE);
        assert_eq!(combined, super::super::meter(&samples));
    }
}
