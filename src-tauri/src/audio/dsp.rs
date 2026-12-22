//! Deterministic post-capture signal processing.
use super::{
    AudioEnhancementConfig, AudioProcessingProfile, EnergyVadConfig, LevelMeter,
    NoiseSuppressionLevel,
};
use std::time::Duration;

/// Frame length of the quiet profile's noise-floor estimate.
const QUIET_NOISE_FRAME: Duration = Duration::from_millis(20);
/// Consecutive frames averaged into one candidate of the noise floor: long
/// enough that a single weak frame does not define it.
const FLOOR_WINDOW_FRAMES: usize = 5;
/// Lowest noise floor; leading frames below it are digital silence that a
/// starting device delivered, not room noise.
const MINIMUM_NOISE_FLOOR: f32 = 1e-5;
/// The quiet profile's noise gate opens at this multiple of the noise floor
/// and never attenuates below `QUIET_NS_MINIMUM_GAIN`, so soft consonants
/// near the floor survive.
const QUIET_NS_STRENGTH: f32 = 1.6;
const QUIET_NS_MINIMUM_GAIN: f32 = 0.70;
/// Speech target and gain range of the quiet profile's automatic gain.
const QUIET_TARGET_RMS: f32 = 0.08;
const QUIET_MIN_GAIN: f32 = 0.5;
const QUIET_MAX_GAIN: f32 = 16.0;
/// Highest output peak automatic gain may produce, below `soft_limit`'s knee.
const QUIET_PEAK_CEILING: f32 = 0.9;
/// Upper bound of the high-passed peak of full-scale input: the filter's
/// absolute impulse response sums to less than 2.
const HIGH_PASSED_FULL_SCALE: f32 = 2.0;

/// Continuous linear resampling uses absolute rational positions, so neither
/// chunk boundaries nor different microphone rates duplicate/drop samples.
/// Downsampling first runs the batch path's anti-alias filter, whose state
/// carries across chunks.
pub(crate) struct StreamingResampler {
    target_rate: u32,
    pending: Vec<f32>,
    base: usize,
    total: usize,
    next: usize,
    rate: u32,
    filter: Option<AntiAlias>,
}

impl StreamingResampler {
    pub(crate) fn new(target_rate: u32) -> Self {
        Self {
            target_rate,
            pending: Vec::new(),
            base: 0,
            total: 0,
            next: 0,
            rate: 0,
            filter: None,
        }
    }

    pub(crate) fn source_rate(&self) -> u32 {
        self.rate
    }

    #[cfg(test)]
    pub(crate) fn output_samples(&self) -> usize {
        self.next
    }

    #[cfg(test)]
    pub(crate) fn pending_samples(&self) -> usize {
        self.pending.len()
    }

    pub(crate) fn push(
        &mut self,
        mut samples: Vec<f32>,
        rate: u32,
        final_chunk: bool,
    ) -> Option<Vec<f32>> {
        self.push_buffer(&mut samples, rate, final_chunk)
    }

    pub(super) fn push_buffer(
        &mut self,
        samples: &mut [f32],
        rate: u32,
        final_chunk: bool,
    ) -> Option<Vec<f32>> {
        if rate == 0 || self.target_rate == 0 || (self.rate != 0 && self.rate != rate) {
            return None;
        }
        self.rate = rate;
        let target_rate = u64::from(self.target_rate);
        if rate > self.target_rate {
            self.filter
                .get_or_insert_with(|| AntiAlias::new(rate, self.target_rate))
                .process(samples);
        }
        self.total += samples.len();
        self.pending.extend_from_slice(samples);
        let mut output = Vec::new();
        loop {
            let position = self.next as u64 * u64::from(rate);
            let left = (position / target_rate) as usize;
            if left >= self.total || (!final_chunk && left + 1 >= self.total) {
                break;
            }
            let right = (left + 1).min(self.total - 1);
            let fraction = (position % target_rate) as f32 / self.target_rate as f32;
            let a = self.pending[left - self.base];
            let b = self.pending[right - self.base];
            output.push(a + (b - a) * fraction);
            self.next += 1;
        }
        let keep = ((self.next as u64 * u64::from(rate) / target_rate) as usize).min(self.total);
        self.pending.drain(..keep - self.base);
        self.base = keep;
        Some(output)
    }
}

/// Applies inexpensive, deterministic post-capture processing. Keeping this out
/// of the CPAL callback prevents audio cleanup from competing with foreground
/// typing while the microphone is active.
#[cfg(test)]
pub fn enhance_audio(samples: &mut [f32], sample_rate: u32, config: AudioEnhancementConfig) {
    enhance_audio_with_vad(samples, sample_rate, config, EnergyVadConfig::default());
}

#[cfg(test)]
pub(super) fn enhance_audio_with_vad(
    samples: &mut [f32],
    sample_rate: u32,
    config: AudioEnhancementConfig,
    vad: EnergyVadConfig,
) {
    enhance_audio_for_profile(
        samples,
        sample_rate,
        AudioProcessingProfile::Normal,
        config,
        vad,
    );
}

/// Enhances `samples` in place with `profile`'s processing. Returns the
/// estimated noise floor (`None` when the profile found none) and the
/// automatic gain applied on top of the manual gain (1.0 when off).
pub(super) fn enhance_audio_for_profile(
    samples: &mut [f32],
    sample_rate: u32,
    profile: AudioProcessingProfile,
    config: AudioEnhancementConfig,
    vad: EnergyVadConfig,
) -> (Option<f32>, f32) {
    if samples.is_empty() || sample_rate == 0 {
        return (None, 1.0);
    }
    match profile {
        AudioProcessingProfile::Normal => enhance_normal(samples, sample_rate, config, vad),
        AudioProcessingProfile::QuietWhisper => enhance_quiet_whisper(samples, sample_rate, config),
    }
}

fn enhance_normal(
    samples: &mut [f32],
    sample_rate: u32,
    config: AudioEnhancementConfig,
    vad: EnergyVadConfig,
) -> (Option<f32>, f32) {
    let mut sum_sq = sanitize_and_high_pass(samples, sample_rate);
    let mut noise_floor = None;
    if let Some((floor, suppressed_sum_sq)) =
        suppress_stationary_noise(samples, sample_rate, config.noise_suppression, vad)
    {
        noise_floor = Some(floor);
        sum_sq = suppressed_sum_sq;
    }

    let measured_rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    let automatic_gain = if config.automatic_gain && measured_rms > 0.000_1 {
        // -20 dBFS is a conservative speech target. The cap prevents quiet
        // recordings from turning residual background noise into loud audio.
        (0.1 / measured_rms).clamp(0.5, 4.0)
    } else {
        1.0
    };
    apply_gain(samples, config.gain * automatic_gain);
    (noise_floor, automatic_gain)
}

/// The quiet/whisper profile: a minimum-statistics noise floor, an optional
/// gentle noise gate, and automatic gain up to 16x limited only by peak
/// headroom. Amplified room noise is left to the noise-relative VAD.
fn enhance_quiet_whisper(
    samples: &mut [f32],
    sample_rate: u32,
    config: AudioEnhancementConfig,
) -> (Option<f32>, f32) {
    let mut sum_sq = sanitize_and_high_pass(samples, sample_rate);
    let noise_floor = minimum_statistics_floor(samples, sample_rate);
    if config.noise_suppression != NoiseSuppressionLevel::Off {
        sum_sq = apply_noise_gate(
            samples,
            sample_rate,
            noise_floor * QUIET_NS_STRENGTH,
            QUIET_NS_MINIMUM_GAIN,
        );
    }

    let measured_rms = (sum_sq / samples.len() as f64).sqrt() as f32;
    let automatic_gain = if config.automatic_gain && measured_rms > 0.000_1 {
        let gain = (QUIET_TARGET_RMS / measured_rms).clamp(QUIET_MIN_GAIN, QUIET_MAX_GAIN);
        let peak = samples
            .iter()
            .filter(|sample| sample.is_finite())
            .fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        let manual_peak = config.gain * peak;
        if manual_peak * gain > QUIET_PEAK_CEILING {
            QUIET_PEAK_CEILING / manual_peak
        } else {
            gain
        }
    } else {
        1.0
    };
    apply_gain(samples, config.gain * automatic_gain);
    (Some(noise_floor), automatic_gain)
}

fn apply_gain(samples: &mut [f32], gain: f32) {
    for sample in samples {
        // A smooth limiter avoids hard clipping while preserving small signals.
        *sample = soft_limit(*sample * gain);
    }
}

/// Lowest gain `enhance_audio_for_profile` can apply to any frame: automatic
/// gain is clamped to at least 0.5 (the quiet profile's peak headroom can
/// push the combined gain further down) and noise suppression never
/// attenuates a frame below its level's minimum gain.
fn minimum_enhancement_gain(
    profile: AudioProcessingProfile,
    config: AudioEnhancementConfig,
) -> f32 {
    let amplification = match (config.automatic_gain, profile) {
        (false, _) => config.gain,
        (true, AudioProcessingProfile::Normal) => config.gain * 0.5,
        (true, AudioProcessingProfile::QuietWhisper) => {
            (config.gain * QUIET_MIN_GAIN).min(QUIET_PEAK_CEILING / HIGH_PASSED_FULL_SCALE)
        }
    };
    let suppression = match (profile, config.noise_suppression) {
        (_, NoiseSuppressionLevel::Off) => 1.0,
        (AudioProcessingProfile::QuietWhisper, _) => QUIET_NS_MINIMUM_GAIN,
        (AudioProcessingProfile::Normal, NoiseSuppressionLevel::Low) => 0.45,
        (AudioProcessingProfile::Normal, NoiseSuppressionLevel::Medium) => 0.2,
        (AudioProcessingProfile::Normal, NoiseSuppressionLevel::High) => 0.08,
    };
    amplification * suppression
}

/// Raw (pre-enhancement) frame RMS, after removing the frame's DC offset, at
/// or above which the frame enhanced with `profile` is expected to reach
/// `processed_rms` whatever the rest of the recording does to the
/// whole-window gain and noise floor. The factor of two leaves room for the
/// high-pass and anti-alias filters and for frame alignment. It is a cheap
/// estimate for skipping work, never a substitute for analysing the
/// enhanced audio. The quiet profile's VAD also compares frames with the noise
/// floor, so there the caller must additionally rule out stationary noise.
pub(super) fn raw_voice_floor_for_profile(
    profile: AudioProcessingProfile,
    config: AudioEnhancementConfig,
    processed_rms: f32,
) -> f32 {
    let gain = minimum_enhancement_gain(profile, config);
    if gain.is_finite() && gain > 0.0 {
        2.0 * processed_rms / gain
    } else {
        f32::INFINITY
    }
}

fn sanitize_and_high_pass(samples: &mut [f32], sample_rate: u32) -> f64 {
    let cutoff_hz = 70.0f32;
    let dt = 1.0 / sample_rate as f32;
    let rc = 1.0 / (2.0 * std::f32::consts::PI * cutoff_hz);
    let alpha = rc / (rc + dt);
    let mut previous_input = 0.0f32;
    let mut previous_output = 0.0f32;
    let mut sum_sq = 0.0f64;
    for sample in samples {
        let input = if sample.is_finite() { *sample } else { 0.0 };
        let output = alpha * (previous_output + input - previous_input);
        previous_input = input;
        previous_output = output;
        *sample = output;
        let clamped = if output.is_finite() {
            output.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        let value = f64::from(clamped);
        sum_sq += value * value;
    }
    sum_sq
}

fn silent_noise_floor(samples: &[f32], sample_rate: u32, vad: EnergyVadConfig) -> Option<f32> {
    let frame_len = super::duration_to_samples(vad.frame_duration, sample_rate).max(1);
    let mut silent_levels: Vec<f32> = samples
        .chunks(frame_len)
        .map(|frame| meter(frame).rms)
        .filter(|rms| *rms < vad.rms_threshold)
        .collect();
    if silent_levels.is_empty() {
        return None;
    }
    let mid = silent_levels.len() / 2;
    let (_, median, _) = silent_levels.select_nth_unstable_by(mid, f32::total_cmp);
    Some((*median).max(0.000_5))
}

/// Noise floor of the complete `QUIET_NOISE_FRAME` frames of `samples`, or of
/// all of them as one frame when they are shorter.
fn minimum_statistics_floor(samples: &[f32], sample_rate: u32) -> f32 {
    let frame_len = super::duration_to_samples(QUIET_NOISE_FRAME, sample_rate).max(1);
    let mut levels: Vec<f32> = samples
        .chunks_exact(frame_len)
        .map(|frame| meter(frame).rms)
        .collect();
    if levels.is_empty() {
        levels.push(meter(samples).rms);
    }
    floor_of_levels(&levels)
}

/// The quietest mean power of `FLOOR_WINDOW_FRAMES` consecutive frame RMS
/// `levels`, as RMS. Unlike a percentile it does not rise when pauses are only
/// a small part of the recording. Leading digital silence is ignored, and so
/// are later dropouts with the partly silent frames beside them: a few zeros
/// must not pass room noise off as speech. Digital silence that makes up a
/// fifth of the rest is the real background, as with a gated microphone.
pub(super) fn floor_of_levels(levels: &[f32]) -> f32 {
    let silent = |rms: &f32| *rms < MINIMUM_NOISE_FLOOR;
    let Some(first) = levels.iter().position(|rms| !silent(rms)) else {
        return MINIMUM_NOISE_FLOOR;
    };
    let levels = &levels[first..];
    let dropouts = levels.iter().filter(|rms| silent(rms)).count();
    if dropouts * 5 >= levels.len() {
        return MINIMUM_NOISE_FLOOR;
    }
    let mut kept = Vec::new();
    if dropouts > 0 {
        kept.extend(
            (0..levels.len())
                .filter(|&at| {
                    let beside = at.saturating_sub(1)..(at + 2).min(levels.len());
                    !levels[beside].iter().any(silent)
                })
                .map(|at| levels[at]),
        );
        if kept.is_empty() {
            return MINIMUM_NOISE_FLOOR;
        }
    }
    let levels = if dropouts > 0 { &kept[..] } else { levels };
    let quietest = levels
        .windows(FLOOR_WINDOW_FRAMES.min(levels.len()))
        .map(|window| {
            let power: f64 = window.iter().map(|rms| f64::from(*rms).powi(2)).sum();
            power / window.len() as f64
        })
        .fold(f64::INFINITY, f64::min);
    (quietest.sqrt() as f32).max(MINIMUM_NOISE_FLOOR)
}

/// Gates stationary noise around the VAD-silent noise floor. Returns the
/// floor and the clamped sum of squares of the result, or `None` (samples
/// untouched) when suppression is off or no frame is VAD-silent.
fn suppress_stationary_noise(
    samples: &mut [f32],
    sample_rate: u32,
    level: NoiseSuppressionLevel,
    vad: EnergyVadConfig,
) -> Option<(f32, f64)> {
    let (strength, minimum_gain) = match level {
        NoiseSuppressionLevel::Off => return None,
        NoiseSuppressionLevel::Low => (1.5, 0.45),
        NoiseSuppressionLevel::Medium => (2.0, 0.2),
        NoiseSuppressionLevel::High => (2.8, 0.08),
    };
    // Dense speech is not a noise sample. Without a VAD-silent frame, leave
    // the signal alone rather than estimating the floor from quiet phonemes.
    let noise_floor = silent_noise_floor(samples, sample_rate, vad)?;
    let sum_sq = apply_noise_gate(samples, sample_rate, noise_floor * strength, minimum_gain);
    Some((noise_floor, sum_sq))
}

/// Attenuates 10 ms frames below `threshold` toward their level relative to
/// it, never below `minimum_gain`. Returns the clamped sum of squares.
fn apply_noise_gate(
    samples: &mut [f32],
    sample_rate: u32,
    threshold: f32,
    minimum_gain: f32,
) -> f64 {
    let frame_len = (sample_rate as usize / 100).max(1); // 10 ms
    let mut smoothed_gain = 1.0f32;
    let mut sum_sq = 0.0f64;
    for frame in samples.chunks_mut(frame_len) {
        let rms = meter(frame).rms;
        let target_gain = if rms >= threshold {
            1.0
        } else {
            (rms / threshold).clamp(minimum_gain, 1.0)
        };
        // Open quickly for speech, close gradually to avoid audible pumping.
        let smoothing = if target_gain > smoothed_gain {
            0.65
        } else {
            0.18
        };
        smoothed_gain += (target_gain - smoothed_gain) * smoothing;
        for sample in frame {
            let scaled = *sample * smoothed_gain;
            *sample = scaled;
            let clamped = if scaled.is_finite() {
                scaled.clamp(-1.0, 1.0)
            } else {
                0.0
            };
            let value = f64::from(clamped);
            sum_sq += value * value;
        }
    }
    sum_sq
}

fn soft_limit(value: f32) -> f32 {
    if value.abs() <= 0.95 {
        value
    } else {
        value.signum() * (0.95 + 0.05 * ((value.abs() - 0.95) / 0.05).tanh())
    }
}

/// Averages complete interleaved frames into normalized mono samples.
#[cfg(test)]
pub fn interleaved_to_mono(samples: &[f32], channels: u16) -> Vec<f32> {
    let channels = channels as usize;
    if channels == 0 {
        return Vec::new();
    }
    samples
        .chunks_exact(channels)
        .map(|frame| frame.iter().copied().sum::<f32>() / channels as f32)
        .collect()
}

/// Linear interpolation preceded by an anti-alias filter when downsampling.
pub fn resample_linear(samples: &[f32], source_rate: u32, target_rate: u32) -> Vec<f32> {
    if samples.is_empty() || source_rate == 0 || target_rate == 0 {
        return Vec::new();
    }
    if source_rate == target_rate {
        return samples.to_vec();
    }
    if target_rate < source_rate {
        return resample_linear_owned(samples.to_vec(), source_rate, target_rate);
    }

    let output_len = ((samples.len() as u64 * target_rate as u64) / source_rate as u64) as usize;
    if output_len == 0 {
        return Vec::new();
    }

    let scale = source_rate as f64 / target_rate as f64;
    (0..output_len)
        .map(|index| {
            let position = index as f64 * scale;
            let left = position.floor() as usize;
            let right = (left + 1).min(samples.len() - 1);
            let fraction = (position - left as f64) as f32;
            samples[left] + (samples[right] - samples[left]) * fraction
        })
        .collect()
}

/// Owned variant used by the recording pipeline. Downsampling is performed in
/// place, which avoids holding both the full input and output recordings at once.
pub(super) fn resample_linear_owned(
    mut samples: Vec<f32>,
    source_rate: u32,
    target_rate: u32,
) -> Vec<f32> {
    if samples.is_empty() || source_rate == 0 || target_rate == 0 {
        samples.clear();
        return samples;
    }
    if source_rate == target_rate {
        return samples;
    }
    if target_rate > source_rate {
        return resample_linear(&samples, source_rate, target_rate);
    }

    anti_alias(&mut samples, source_rate, target_rate);

    let output_len = ((samples.len() as u64 * target_rate as u64) / source_rate as u64) as usize;
    let scale = source_rate as f64 / target_rate as f64;
    for index in 0..output_len {
        let position = index as f64 * scale;
        let left = position.floor() as usize;
        let right = (left + 1).min(samples.len() - 1);
        let fraction = (position - left as f64) as f32;
        samples[index] = samples[left] + (samples[right] - samples[left]) * fraction;
    }
    samples.truncate(output_len);
    samples
}

/// Eighth-order Butterworth low-pass, four biquads in f64. The cutoff leaves
/// a transition band before the output Nyquist frequency. Processing in place
/// keeps memory bounded for long recordings; state is reset for each take.
fn anti_alias(samples: &mut [f32], source_rate: u32, target_rate: u32) {
    AntiAlias::new(source_rate, target_rate).process(samples);
}

/// The anti-alias cascade with persistent state, so a stream filtered chunk
/// by chunk matches filtering the concatenated samples at once.
#[derive(Clone, Debug)]
pub(crate) struct AntiAlias {
    stages: [Biquad; 4],
}

#[derive(Clone, Copy, Debug)]
struct Biquad {
    b0: f64,
    b1: f64,
    a1: f64,
    a2: f64,
    z1: f64,
    z2: f64,
}

impl AntiAlias {
    pub(crate) fn new(source_rate: u32, target_rate: u32) -> Self {
        let omega = std::f64::consts::PI * 0.8 * target_rate as f64 / source_rate as f64;
        let cosine = omega.cos();
        let stages = std::array::from_fn(|stage| {
            let q = 1.0 / (2.0 * (((2 * stage + 1) as f64 * std::f64::consts::PI) / 16.0).cos());
            let alpha = omega.sin() / (2.0 * q);
            let a0 = 1.0 + alpha;
            let b0 = (1.0 - cosine) / (2.0 * a0);
            Biquad {
                b0,
                b1: 2.0 * b0,
                a1: -2.0 * cosine / a0,
                a2: (1.0 - alpha) / a0,
                z1: 0.0,
                z2: 0.0,
            }
        });
        Self { stages }
    }

    pub(crate) fn process(&mut self, samples: &mut [f32]) {
        for stage in &mut self.stages {
            let Biquad { b0, b1, a1, a2, .. } = *stage;
            let (mut z1, mut z2) = (stage.z1, stage.z2);
            for sample in samples.iter_mut() {
                let input = if sample.is_finite() {
                    f64::from(*sample)
                } else {
                    0.0
                };
                let output = b0 * input + z1;
                z1 = b1 * input - a1 * output + z2;
                z2 = b0 * input - a2 * output;
                *sample = output as f32;
            }
            stage.z1 = z1;
            stage.z2 = z2;
        }
    }
}

pub fn meter(samples: &[f32]) -> LevelMeter {
    if samples.is_empty() {
        return LevelMeter::default();
    }
    let mut peak = 0.0f32;
    let mut sum_squares = 0.0f64;
    for sample in samples {
        let value = if sample.is_finite() {
            sample.clamp(-1.0, 1.0)
        } else {
            0.0
        };
        peak = peak.max(value.abs());
        sum_squares += f64::from(value) * f64::from(value);
    }
    LevelMeter {
        rms: (sum_squares / samples.len() as f64).sqrt() as f32,
        peak,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunked_anti_alias_matches_one_pass() {
        let signal: Vec<f32> = (0..4_800)
            .map(|i| ((i as f32) * 0.37).sin() * 0.5 + ((i as f32) * 2.1).cos() * 0.25)
            .collect();
        let mut whole = signal.clone();
        anti_alias(&mut whole, 48_000, 16_000);
        let mut filter = AntiAlias::new(48_000, 16_000);
        let mut chunked = Vec::new();
        for chunk in signal.chunks(333) {
            let mut chunk = chunk.to_vec();
            filter.process(&mut chunk);
            chunked.extend(chunk);
        }
        assert_eq!(whole, chunked);
    }

    #[test]
    fn resampler_preserves_speech_band_and_rejects_aliases() {
        for (source, target, rejected) in [
            (48_000, 24_000, 18_000.0),
            (48_000, 16_000, 14_000.0),
            (44_100, 16_000, 14_000.0),
        ] {
            let amplitude = |frequency: f64| {
                let signal: Vec<f32> = (0..source)
                    .map(|i| {
                        (2.0 * std::f64::consts::PI * frequency * i as f64 / source as f64).sin()
                            as f32
                            * 0.5
                    })
                    .collect();
                let output = resample_linear_owned(signal, source, target);
                assert_eq!(output.len(), target as usize);
                meter(&output[1_000..]).rms
            };
            let speech = amplitude(1_000.0);
            assert!(speech > 0.34 && speech < 0.36, "speech RMS {speech}");
            let alias = amplitude(rejected);
            assert!(
                alias < speech * 0.01,
                "alias RMS {alias} at {source}->{target}"
            );
        }
    }

    #[test]
    fn noise_floor_uses_only_vad_silent_frames() {
        let vad = EnergyVadConfig::default();
        let mut samples = vec![0.002; 480];
        samples.extend(vec![0.008; 480]);
        samples.extend(vec![0.2; 24_000]);
        assert!((silent_noise_floor(&samples, 24_000, vad).unwrap() - 0.008).abs() < 1e-6);
        assert_eq!(silent_noise_floor(&vec![0.2; 24_000], 24_000, vad), None);
        let mut dense = vec![0.02; 2_400];
        let before = dense.clone();
        suppress_stationary_noise(&mut dense, 24_000, NoiseSuppressionLevel::High, vad);
        assert_eq!(dense, before);
    }

    fn tone(rate: u32, seconds: f32, frequency: f32, rms: f32) -> Vec<f32> {
        (0..(seconds * rate as f32) as usize)
            .map(|i| {
                (i as f32 * 2.0 * std::f32::consts::PI * frequency / rate as f32).sin()
                    * rms
                    * 2f32.sqrt()
            })
            .collect()
    }

    fn lcg_noise(count: usize, rms: f32, mut seed: u32) -> Vec<f32> {
        let amplitude = rms * 3f32.sqrt();
        (0..count)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (seed as f64 / 4_294_967_296.0 * 2.0 - 1.0) as f32 * amplitude
            })
            .collect()
    }

    /// 100 ms syllables of a 200 Hz voice with harmonics, 50 ms apart.
    fn syllables(rate: u32, seconds: f32, rms: f32) -> Vec<f32> {
        let mut samples = tone(rate, seconds, 200.0, rms);
        for (i, sample) in samples.iter_mut().enumerate() {
            let t = i as f32 / rate as f32;
            *sample += 0.5 * rms * (t * std::f32::consts::TAU * 400.0).sin();
            if t % 0.15 >= 0.1 {
                *sample = 0.0;
            }
        }
        samples
    }

    fn mix(mut samples: Vec<f32>, noise: &[f32]) -> Vec<f32> {
        for (sample, noise) in samples.iter_mut().zip(noise) {
            *sample += noise;
        }
        samples
    }

    fn quiet_config(enhancement: AudioEnhancementConfig) -> super::super::CaptureConfig {
        super::super::CaptureConfig {
            target_sample_rate: 16_000,
            enhancement,
            processing_profile: AudioProcessingProfile::QuietWhisper,
            feature_normalized_model: true,
            ..super::super::CaptureConfig::default()
        }
    }

    fn process(
        samples: &mut [f32],
        rate: u32,
        profile: AudioProcessingProfile,
        enhancement: AudioEnhancementConfig,
    ) -> (super::super::VadAnalysis, LevelMeter, (Option<f32>, f32)) {
        process_config(
            samples,
            &super::super::CaptureConfig {
                target_sample_rate: rate,
                enhancement,
                processing_profile: profile,
                ..super::super::CaptureConfig::default()
            },
        )
    }

    /// Enhancement and VAD exactly as `prepare_samples` and
    /// `write_prepared_audio` run them, plus the enhancement telemetry.
    fn process_config(
        samples: &mut [f32],
        config: &super::super::CaptureConfig,
    ) -> (super::super::VadAnalysis, LevelMeter, (Option<f32>, f32)) {
        let telemetry = enhance_audio_for_profile(
            samples,
            config.target_sample_rate,
            config.processing_profile,
            config.applied_enhancement(),
            config.vad,
        );
        let (vad, levels) = super::super::analyze_prepared(samples, config);
        (vad, levels, telemetry)
    }

    #[test]
    fn a_frame_at_the_raw_voice_floor_stays_voiced_after_enhancement() {
        let rate = 16_000;
        let tone = |seconds: f32, rms: f32| tone(rate, seconds, 300.0, rms);
        for (profile, voice_rms) in [
            (AudioProcessingProfile::Normal, 0.01),
            (
                AudioProcessingProfile::QuietWhisper,
                super::super::vad::DualFeatureVad::FULLBAND_RMS,
            ),
        ] {
            let processed = 0.2 * voice_rms;
            for level in [
                NoiseSuppressionLevel::Off,
                NoiseSuppressionLevel::Low,
                NoiseSuppressionLevel::Medium,
                NoiseSuppressionLevel::High,
            ] {
                for gain in [0.5, 1.0, 2.0, 4.0] {
                    for automatic_gain in [false, true] {
                        let config = AudioEnhancementConfig {
                            noise_suppression: level,
                            gain,
                            automatic_gain,
                        };
                        let floor = raw_voice_floor_for_profile(profile, config, processed);
                        // Loud speech pushes automatic gain to its minimum and
                        // near-threshold room noise raises the suppression floor.
                        // The full-scale square wave's high-passed steps nearly
                        // double its peak, which costs the quiet profile most
                        // headroom.
                        let room = 0.009;
                        let square: Vec<f32> = (0..rate as usize)
                            .map(|i| if i / 160 % 2 == 0 { 1.0 } else { -1.0 })
                            .collect();
                        // The quiet probe also asks for twice the room noise.
                        let distinct = floor.max(2.0 * room);
                        for (loud, raw) in [
                            (tone(1.0, 0.6), floor),
                            (square.clone(), floor),
                            (tone(1.0, 0.6), distinct),
                            (square, distinct),
                        ] {
                            let mut samples = loud;
                            samples.extend(tone(0.5, room));
                            let start = samples.len();
                            samples.extend(tone(0.2, raw.min(0.6)));
                            let end = samples.len();
                            samples.extend(tone(0.5, room));
                            enhance_audio_for_profile(
                                &mut samples,
                                rate,
                                profile,
                                config,
                                EnergyVadConfig::default(),
                            );
                            let case = format!(
                                "{profile:?} {level:?} gain {gain} automatic {automatic_gain}"
                            );
                            for frame in samples[start..end].chunks(320) {
                                let rms = meter(frame).rms;
                                assert!(rms >= processed, "{case}: {rms}");
                            }
                            if profile == AudioProcessingProfile::QuietWhisper && raw == distinct {
                                let frames = super::super::vad::DualFeatureVad::default()
                                    .frame_activity(&samples, rate);
                                assert!(
                                    frames[start / 320..end / 320]
                                        .iter()
                                        .all(|frame| frame.continues),
                                    "{case}: a distinct frame must continue speech"
                                );
                            }
                        }
                    }
                }
            }
        }
        let silent = AudioEnhancementConfig {
            gain: 0.0,
            ..AudioEnhancementConfig::default()
        };
        for profile in [
            AudioProcessingProfile::Normal,
            AudioProcessingProfile::QuietWhisper,
        ] {
            assert_eq!(
                raw_voice_floor_for_profile(profile, silent, 0.002),
                f32::INFINITY
            );
        }
    }

    #[test]
    fn quiet_profile_floor_is_lower_than_the_normal_floor() {
        let config = AudioEnhancementConfig::default();
        // Medium suppression: 0.5 x 0.2 for Normal; for QuietWhisper 0.70 x the
        // 0.9 / 2 that peak headroom can leave of the 0.5.
        let normal = raw_voice_floor_for_profile(AudioProcessingProfile::Normal, config, 0.002);
        assert!((normal - 0.04).abs() < 1e-6);
        let quiet =
            raw_voice_floor_for_profile(AudioProcessingProfile::QuietWhisper, config, 0.002);
        assert!((quiet - 2.0 * 0.002 / (0.45 * 0.70)).abs() < 1e-6);
        // Without the gate only the gain bound remains, manual gain included.
        for (gain, bound) in [(0.5, 0.25), (1.0, 0.45), (2.0, 0.45)] {
            let ungated = AudioEnhancementConfig {
                noise_suppression: NoiseSuppressionLevel::Off,
                gain,
                ..config
            };
            let floor =
                raw_voice_floor_for_profile(AudioProcessingProfile::QuietWhisper, ungated, 0.002);
            assert!((floor - 2.0 * 0.002 / bound).abs() < 1e-6);
        }
        let off = AudioEnhancementConfig {
            noise_suppression: NoiseSuppressionLevel::Off,
            automatic_gain: false,
            ..config
        };
        for profile in [
            AudioProcessingProfile::Normal,
            AudioProcessingProfile::QuietWhisper,
        ] {
            assert!((raw_voice_floor_for_profile(profile, off, 0.002) - 0.004).abs() < 1e-9);
        }
    }

    #[test]
    fn minimum_statistics_floor_is_the_quietest_hundred_milliseconds() {
        let floor = |levels: &[f32]| {
            let samples: Vec<f32> = levels.iter().flat_map(|rms| vec![*rms; 320]).collect();
            minimum_statistics_floor(&samples, 16_000)
        };
        let mean = |levels: &[f32]| {
            (levels.iter().map(|v| v * v).sum::<f32>() / levels.len() as f32).sqrt()
        };
        // One weak frame does not define the floor; five consecutive ones do.
        let levels = [0.1, 0.1, 0.001, 0.1, 0.1, 0.1, 0.02, 0.01, 0.02, 0.01, 0.02];
        assert!((floor(&levels) - mean(&levels[6..])).abs() < 1e-7);
        // Leading digital silence is a starting device.
        let mut started = vec![0.0; 12];
        started.extend([0.01; 8]);
        assert!((floor(&started) - 0.01).abs() < 1e-7);
        // A later dropout is ignored with the frames it cuts into, until
        // digital silence is a fifth of the recording.
        started.extend([0.004, 0.0, 0.0, 0.0, 0.003]);
        started.extend([0.01; 8]);
        assert!((floor(&started) - 0.01).abs() < 1e-7);
        started.extend([0.0; 5]);
        assert_eq!(floor(&started), 1e-5);
        // Fewer than five frames are averaged together, a partial frame is
        // ignored unless it is all there is.
        assert!((floor(&[0.01, 0.02]) - mean(&[0.01, 0.02])).abs() < 1e-7);
        let mut partial = vec![0.01; 320];
        partial.extend([0.0; 100]);
        assert!((minimum_statistics_floor(&partial, 16_000) - 0.01).abs() < 1e-7);
        assert!((minimum_statistics_floor(&[0.01; 100], 16_000) - 0.01).abs() < 1e-7);
        assert_eq!(floor(&[0.0; 3]), 1e-5);
        assert_eq!(minimum_statistics_floor(&[], 16_000), 1e-5);
    }

    #[test]
    fn empty_or_rateless_audio_reports_neutral_telemetry() {
        for profile in [
            AudioProcessingProfile::Normal,
            AudioProcessingProfile::QuietWhisper,
        ] {
            let mut empty: [f32; 0] = [];
            assert_eq!(
                enhance_audio_for_profile(
                    &mut empty,
                    16_000,
                    profile,
                    AudioEnhancementConfig::default(),
                    EnergyVadConfig::default(),
                ),
                (None, 1.0)
            );
            let mut samples = [0.25; 4];
            assert_eq!(
                enhance_audio_for_profile(
                    &mut samples,
                    0,
                    profile,
                    AudioEnhancementConfig::default(),
                    EnergyVadConfig::default(),
                ),
                (None, 1.0)
            );
            assert_eq!(samples, [0.25; 4]);
        }
    }

    #[test]
    fn quiet_profile_honors_disabled_noise_suppression_and_automatic_gain() {
        let rate = 16_000;
        let mut input = tone(rate, 0.5, 300.0, 0.002);
        input.extend(lcg_noise(8_000, 0.000_5, 7));
        let manual = AudioEnhancementConfig {
            noise_suppression: NoiseSuppressionLevel::Off,
            gain: 1.0,
            automatic_gain: false,
        };
        // Neither suppression nor automatic gain: only the high-pass remains.
        let mut off = input.clone();
        let telemetry = enhance_audio_for_profile(
            &mut off,
            rate,
            AudioProcessingProfile::QuietWhisper,
            manual,
            EnergyVadConfig::default(),
        );
        let mut high_passed = input.clone();
        sanitize_and_high_pass(&mut high_passed, rate);
        assert_eq!(off, high_passed);
        assert_eq!(telemetry.1, 1.0);
        assert!(telemetry.0.is_some());

        // Suppression attenuates the noise but never below 0.70x.
        let mut suppressed = input.clone();
        enhance_audio_for_profile(
            &mut suppressed,
            rate,
            AudioProcessingProfile::QuietWhisper,
            AudioEnhancementConfig {
                noise_suppression: NoiseSuppressionLevel::High,
                ..manual
            },
            EnergyVadConfig::default(),
        );
        let noise = 9_600..;
        let ratio = meter(&suppressed[noise.clone()]).rms / meter(&off[noise]).rms;
        assert!((0.69..0.9).contains(&ratio), "suppression ratio {ratio}");
        let speech = 1_600..7_000;
        assert!((meter(&suppressed[speech.clone()]).rms - meter(&off[speech]).rms).abs() < 1e-6);

        // Automatic gain lifts the quiet tone up to its ceiling.
        let mut boosted = input.clone();
        let (_, gain) = enhance_audio_for_profile(
            &mut boosted,
            rate,
            AudioProcessingProfile::QuietWhisper,
            AudioEnhancementConfig {
                automatic_gain: true,
                ..manual
            },
            EnergyVadConfig::default(),
        );
        assert_eq!(gain, QUIET_MAX_GAIN);
        let lift = meter(&boosted[1_600..7_000]).rms / meter(&off[1_600..7_000]).rms;
        assert!((lift - gain).abs() < 1e-3, "lift {lift} gain {gain}");
    }

    #[test]
    fn normal_profile_is_unchanged_by_the_profile_dispatch() {
        // Normal keeps the energy-VAD median floor and its 4x gain ceiling.
        let rate = 16_000;
        let mut samples = tone(rate, 0.5, 300.0, 0.002);
        samples.extend(vec![0.0; 24_000]);
        let (floor, gain) = enhance_audio_for_profile(
            &mut samples,
            rate,
            AudioProcessingProfile::Normal,
            AudioEnhancementConfig::default(),
            EnergyVadConfig::default(),
        );
        assert_eq!(floor, Some(0.000_5));
        assert_eq!(gain, 4.0);
        // Without a VAD-silent frame there is no floor and no suppression.
        let mut dense = tone(24_000, 0.1, 300.0, 0.2);
        let (floor, _) = enhance_audio_for_profile(
            &mut dense,
            24_000,
            AudioProcessingProfile::Normal,
            AudioEnhancementConfig::default(),
            EnergyVadConfig::default(),
        );
        assert_eq!(floor, None);
    }

    #[test]
    fn quiet_profile_rescues_quiet_speech_and_whispers_but_not_silence_or_hum() {
        let rate = 16_000;
        // About -57 dBFS RMS: Normal's 4x gain ceiling cannot lift it to the
        // 0.01 RMS energy gate.
        let mut quiet_speech = vec![0.0; 3_200];
        quiet_speech.extend(tone(rate, 0.6, 300.0, 0.001_4));
        quiet_speech.extend(vec![0.0; 3_200]);
        let mut whisper = vec![0.0; 1_600];
        whisper.extend(lcg_noise(3_200, 0.003, 113));
        whisper.extend(vec![0.0; 1_600]);
        let config = AudioEnhancementConfig::default();
        for (name, samples, rescued) in [
            ("quiet speech", quiet_speech, true),
            ("whisper", whisper, true),
            ("digital silence", vec![0.0; 8_000], false),
            ("60 Hz hum", tone(rate, 1.0, 60.0, 0.003), false),
        ] {
            let mut normal = samples.clone();
            let (normal_vad, ..) =
                process(&mut normal, rate, AudioProcessingProfile::Normal, config);
            assert!(!normal_vad.contains_voice, "Normal rejects {name}");
            let mut quiet = samples;
            let (quiet_vad, ..) = process(
                &mut quiet,
                rate,
                AudioProcessingProfile::QuietWhisper,
                config,
            );
            assert_eq!(quiet_vad.contains_voice, rescued, "QuietWhisper on {name}");
            assert!(quiet.iter().all(|sample| sample.is_finite()));
        }
    }

    #[test]
    fn matches_python_whisper_dsp_golden_vectors() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../docs/eval_set/whisper_dsp_golden_v2.json");
        let golden: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(golden["schema"], "whisper-dsp-golden/2");
        let f32s = |values: &serde_json::Value| -> Vec<f32> {
            values
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_f64().unwrap() as f32)
                .collect()
        };
        let close = |actual: f64, expected: &serde_json::Value, tolerance: f64| {
            (actual - expected.as_f64().unwrap()).abs() <= tolerance
        };
        let vectors = golden["vectors"].as_array().unwrap();
        assert!(!vectors.is_empty());
        let mut compared = 0;
        let mut worst_error = 0.0f32;
        for vector in vectors {
            let name = vector["name"].as_str().unwrap();
            let rate = u32::try_from(vector["sample_rate"].as_u64().unwrap()).unwrap();
            let input = f32s(&vector["input"]);
            assert_eq!(input.len() as u64, vector["sample_count"].as_u64().unwrap());
            for (key, processing_profile, feature_normalized_model) in [
                ("normal", AudioProcessingProfile::Normal, false),
                (
                    "quiet_whisper_v2",
                    AudioProcessingProfile::QuietWhisper,
                    true,
                ),
                (
                    "quiet_whisper_v2_gated",
                    AudioProcessingProfile::QuietWhisper,
                    false,
                ),
            ] {
                let expected = &vector["outputs"][key];
                let metrics = &expected["metrics"];
                let expected_samples = f32s(&expected["samples"]);
                let mut samples = input.clone();
                let (vad, levels, (noise_floor, agc_gain)) = process_config(
                    &mut samples,
                    &super::super::CaptureConfig {
                        target_sample_rate: rate,
                        processing_profile,
                        feature_normalized_model,
                        ..super::super::CaptureConfig::default()
                    },
                );
                let case = format!("{name}/{key}");
                assert_eq!(samples.len(), expected_samples.len(), "{case}: length");
                let max_error = samples
                    .iter()
                    .zip(&expected_samples)
                    .map(|(actual, expected)| (actual - expected).abs())
                    .fold(0.0f32, f32::max);
                assert!(max_error <= 1e-5, "{case}: max sample error {max_error}");
                worst_error = worst_error.max(max_error);
                assert_eq!(
                    vad.contains_voice,
                    metrics["vad_passed"].as_bool().unwrap(),
                    "{case}: VAD decision"
                );
                assert!(
                    close(
                        vad.voiced_duration.as_secs_f64() * 1000.0,
                        &metrics["voiced_ms"],
                        1e-3
                    ),
                    "{case}: voiced {:?} vs {}",
                    vad.voiced_duration,
                    metrics["voiced_ms"]
                );
                assert!(
                    close(
                        vad.trailing_silence.as_secs_f64() * 1000.0,
                        &metrics["trailing_silence_ms"],
                        1e-3
                    ),
                    "{case}: trailing silence {:?} vs {}",
                    vad.trailing_silence,
                    metrics["trailing_silence_ms"]
                );
                assert!(
                    close(f64::from(levels.rms), &metrics["output_rms"], 1e-5),
                    "{case}: RMS {} vs {}",
                    levels.rms,
                    metrics["output_rms"]
                );
                assert!(
                    close(f64::from(levels.peak), &metrics["output_peak"], 1e-5),
                    "{case}: peak {} vs {}",
                    levels.peak,
                    metrics["output_peak"]
                );
                assert!(
                    close(f64::from(agc_gain), &metrics["applied_agc_gain"], 1e-5),
                    "{case}: AGC gain {agc_gain} vs {}",
                    metrics["applied_agc_gain"]
                );
                match (noise_floor, metrics["estimated_noise_floor"].as_f64()) {
                    (None, None) => {}
                    (Some(actual), Some(expected)) => assert!(
                        (f64::from(actual) - expected).abs() <= 1e-6,
                        "{case}: noise floor {actual} vs {expected}"
                    ),
                    (actual, expected) => {
                        panic!("{case}: noise floor {actual:?} vs {expected:?}")
                    }
                }
                compared += 1;
            }
        }
        assert_eq!(compared, vectors.len() * 3);
        eprintln!("whisper_dsp_golden_v2 max_abs_sample_error_f32 across {compared} runs: {worst_error:.3e}");
    }

    #[test]
    fn quiet_profile_processes_ten_seconds_of_16_khz_audio() {
        let rate = 16_000;
        let count = 10 * rate as usize;
        // Syllable-like 300 Hz voiced bursts with harmonics, 2 per second,
        // peaking near -54 dBFS over a faint noise bed; Normal cannot reach
        // its 0.01 RMS gate even at its 4x gain ceiling.
        let bed = lcg_noise(count, 0.000_05, 2026);
        let quiet_speech: Vec<f32> = (0..count)
            .map(|i| {
                let t = i as f32 / rate as f32;
                let envelope = (t * std::f32::consts::TAU * 2.0).sin().max(0.0);
                let voiced = (t * std::f32::consts::TAU * 300.0).sin()
                    + 0.5 * (t * std::f32::consts::TAU * 600.0).sin()
                    + 0.25 * (t * std::f32::consts::TAU * 900.0).sin();
                voiced * envelope * 0.001_2 + bed[i]
            })
            .collect();
        let hum = tone(rate, 10.0, 60.0, 0.003);
        let silence = vec![0.0; count];
        let config = AudioEnhancementConfig::default();
        for (name, input, voice) in [
            ("quiet speech", quiet_speech, true),
            ("60 Hz hum", hum, false),
            ("digital silence", silence, false),
        ] {
            assert_eq!(input.len(), count);
            let mut normal = input.clone();
            let (normal_vad, ..) =
                process(&mut normal, rate, AudioProcessingProfile::Normal, config);
            assert!(!normal_vad.contains_voice, "Normal rejects {name}");
            let mut samples = input;
            let started = std::time::Instant::now();
            let (vad, ..) = process(
                &mut samples,
                rate,
                AudioProcessingProfile::QuietWhisper,
                config,
            );
            let elapsed = started.elapsed();
            eprintln!(
                "QuietWhisper DSP + VAD on 10 s of 16 kHz {name}: {:.3} ms",
                elapsed.as_secs_f64() * 1000.0
            );
            assert_eq!(samples.len(), count);
            assert!(samples.iter().all(|sample| sample.is_finite()));
            assert_eq!(vad.contains_voice, voice, "QuietWhisper on {name}");
        }
    }

    #[test]
    fn quiet_profile_does_not_take_amplified_stationary_noise_for_voice() {
        for noise_rms in [0.000_5, 0.001_26, 0.002_82] {
            let mut samples = lcg_noise(16_000, noise_rms, 4242);
            let config = quiet_config(AudioEnhancementConfig {
                gain: 2.0,
                ..AudioEnhancementConfig::default()
            });
            let (vad, levels, _) = process_config(&mut samples, &config);
            assert!(!vad.contains_voice, "noise at {noise_rms}");
            // The noise is amplified past the absolute threshold: only the
            // comparison with the noise floor rejects it.
            assert!(levels.rms > super::super::vad::DualFeatureVad::FULLBAND_RMS);
        }
    }

    #[test]
    fn a_tight_recording_keeps_high_linear_gain_and_relative_levels() {
        let rate = 16_000;
        // 7% room silence, then vowels alternating with weak consonants that
        // are more than 15% of all frames: a percentile floor lands on them.
        let mut input = lcg_noise(2_240, 0.000_3, 5);
        for index in 0..10 {
            input.extend(tone(rate, 0.14, 300.0, 0.008));
            input.extend(lcg_noise(960, 0.003, 100 + index));
        }
        let mut high_passed = input.clone();
        sanitize_and_high_pass(&mut high_passed, rate);
        for feature_normalized_model in [true, false] {
            let mut samples = input.clone();
            let config = super::super::CaptureConfig {
                feature_normalized_model,
                ..quiet_config(AudioEnhancementConfig::default())
            };
            let (vad, _, (floor, gain)) = process_config(&mut samples, &config);
            assert!(floor.unwrap() < 0.000_4, "floor {floor:?}");
            assert!(gain > 8.0, "gain {gain}");
            assert!(vad.contains_voice);
            let speech = 4_800..;
            for (output, input) in samples[speech.clone()].iter().zip(&high_passed[speech]) {
                assert!((output - input * gain).abs() < 1e-6);
            }
        }
    }

    #[test]
    fn a_digital_dropout_does_not_turn_room_noise_into_speech() {
        let config = super::super::CaptureConfig {
            processing_profile: AudioProcessingProfile::QuietWhisper,
            feature_normalized_model: true,
            ..super::super::CaptureConfig::default()
        };
        for rms in [0.001_26, 0.002_8] {
            for zeros in [320, 960, 1_280, 1_920] {
                // Unaligned with the frames, in the middle and at the end.
                for start in [16_100, 48_000 - zeros] {
                    let mut samples = lcg_noise(48_000, rms, 7);
                    samples[start..start + zeros].fill(0.0);
                    let (vad, ..) = process_config(&mut samples, &config);
                    assert!(!vad.contains_voice, "{rms} {zeros} {start}: {vad:?}");
                }
            }
        }
    }

    #[test]
    fn room_noise_neither_collapses_the_gain_nor_hides_quiet_speech() {
        let rate = 16_000;
        // -58 and -51 dBFS white noise.
        for noise_rms in [0.001_26, 0.002_82] {
            let noise = lcg_noise(3 * rate as usize, noise_rms, 58);
            let mut speech = vec![0.0; rate as usize / 2];
            speech.extend(syllables(rate, 1.5, 0.008));
            speech.resize(noise.len(), 0.0);
            let mut samples = mix(speech, &noise);
            let config = quiet_config(AudioEnhancementConfig::default());
            let (vad, _, (_, gain)) = process_config(&mut samples, &config);
            assert!(gain > 8.0, "noise {noise_rms}: gain {gain}");
            assert!(vad.contains_voice, "noise {noise_rms}");
            assert!(vad.voiced_duration >= Duration::from_millis(1_200));
            // The second of noise after the speech is silence again.
            assert!(
                vad.trailing_silence >= Duration::from_millis(800),
                "noise {noise_rms}: trailing {:?}",
                vad.trailing_silence
            );
        }
    }

    #[test]
    fn automatic_gain_keeps_peak_headroom_and_the_manual_gain() {
        let rate = 16_000;
        let mut clicks = tone(rate, 1.0, 300.0, 0.004);
        for index in (800..clicks.len()).step_by(1_600) {
            clicks[index] = 0.9;
        }
        let run = |input: &[f32], gain: f32| {
            let mut samples = input.to_vec();
            let config = quiet_config(AudioEnhancementConfig {
                gain,
                ..AudioEnhancementConfig::default()
            });
            let (_, levels, (_, automatic)) = process_config(&mut samples, &config);
            (samples, levels.peak, automatic)
        };
        for (name, input) in [
            ("loud tone", tone(rate, 1.0, 300.0, 0.6)),
            ("clicks", clicks),
            ("quiet tone", tone(rate, 1.0, 300.0, 0.02)),
        ] {
            let mut high_passed = input.clone();
            sanitize_and_high_pass(&mut high_passed, rate);
            for gain in [0.5, 1.0, 2.0, 4.0] {
                let (samples, peak, automatic) = run(&input, gain);
                assert!(peak <= 0.9 + 1e-6, "{name} at gain {gain}: peak {peak}");
                // Linear throughout, so the limiter never engages.
                for (output, input) in samples.iter().zip(&high_passed) {
                    assert!((output - input * gain * automatic).abs() < 1e-5);
                }
            }
        }
        // With headroom the automatic gain ignores the manual gain, which
        // therefore changes the output level in full.
        let quiet = tone(rate, 1.0, 300.0, 0.02);
        let (unity, _, automatic) = run(&quiet, 1.0);
        assert!((4.0..4.3).contains(&automatic), "gain {automatic}");
        let (doubled, _, with_manual) = run(&quiet, 2.0);
        assert_eq!(with_manual, automatic);
        for (doubled, unity) in doubled.iter().zip(&unity) {
            assert!((doubled - 2.0 * unity).abs() < 1e-6);
        }
    }
}
