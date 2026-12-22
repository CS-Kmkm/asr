#!/usr/bin/env python3
"""Research front ends for whispered and quiet speech (Issue #113, Phase 4).

This module has two parts, sharing one parameterized pipeline:

* ``profile="normal"`` is an exact Python twin of the app's post-capture
  processing: ``enhance_audio_with_vad`` (``src-tauri/src/audio/dsp.rs``) with
  the default ``AudioEnhancementConfig`` (Medium noise suppression, gain 1.0,
  automatic gain on), followed by ``EnergyVad::analyze_with_meter``
  (``src-tauri/src/audio/vad.rs``). Every operation Rust performs in ``f32`` is
  rounded to ``f32`` here (``f32()``), and every ``f64`` accumulator stays a
  Python float. Basic operations (+, -, *, /, sqrt) computed in ``f64`` and
  rounded once are bit-exact ``f32`` results; ``tanh`` and ``exp`` go through
  the platform ``f64`` libm and may differ from Rust ``f32`` libm by one ulp.
* The candidate training-free profiles of the pre-registered contract
  (``docs/tasks/issue-113-phase4-whisper-asr.md`` section 3.1):

  - Module A: 15th-percentile noise floor, gentle noise suppression and an
    SNR-capped extended AGC (``ablation_a_agc``);
  - Module B: a whisper-aware dual-feature VAD with hangover
    (``ablation_b_vad``);
  - A + B (``quiet_whisper``) and two Module C spectral-tilt hypotheses
    (``quiet_whisper_tilt_lowboost``, ``quiet_whisper_preemph``).
* ``quiet_whisper_v2`` and ``quiet_whisper_v2_gated`` are the reference of the
  frozen contract ``docs/tasks/issue-131-quiet-whisper-v2.md`` (A1-A3):
  minimum-statistics noise floor, peak-limited gain and noise-relative VAD
  thresholds. The first skips the waveform noise gate (for models that
  normalize their features), the second keeps it at the Medium setting.
  ``quiet_whisper`` stays unchanged as their comparison baseline.

  The candidates are written with the same ``f32``/``f64`` discipline so a
  Rust port can match them within the golden-vector tolerance.

Only the Python standard library is used.

Examples
--------
Process one WAV and print the metrics::

    python scripts/whisper_dsp_research.py --input in.wav --output out.wav \\
        --profile quiet_whisper --target-sample-rate 16000 --json

Write the deterministic synthetic golden vectors::

    python scripts/whisper_dsp_research.py --export-golden-vectors golden.json --golden-version 2
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import struct
import sys
import time
import wave
from array import array
from dataclasses import dataclass
from fractions import Fraction
from pathlib import Path
from typing import Any, Callable, Iterable, Sequence

# --------------------------------------------------------------------------- #
# IEEE-754 single precision
# --------------------------------------------------------------------------- #
_F32 = struct.Struct("<f")
_PACK = _F32.pack
_UNPACK = _F32.unpack


def f32(x: float) -> float:
    """Round ``x`` to the nearest ``f32`` (Rust ``as f32``; overflow -> inf)."""
    try:
        return _UNPACK(_PACK(x))[0]
    except OverflowError:
        return math.copysign(math.inf, x)


def _identity(x: float) -> float:
    return x


def _round_all(values: Iterable[float], exact: bool = True) -> list[float]:
    """Round many independent values to ``f32`` at once (C float casts)."""
    if not exact:
        return list(values)
    return array("f", values).tolist()


def _finite_clamped(value: float) -> float:
    """``if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 }``."""
    if value != value or value in (math.inf, -math.inf):
        return 0.0
    return -1.0 if value < -1.0 else 1.0 if value > 1.0 else value


# f32 constants exactly as the Rust literals round them.
_C = {name: f32(value) for name, value in {
    "0.000_1": 0.0001, "0.000_2": 0.0002, "0.000_5": 0.0005, "0.01": 0.01, "0.05": 0.05, "0.08": 0.08,
    "0.1": 0.1, "0.18": 0.18, "0.2": 0.2, "0.35": 0.35, "0.45": 0.45, "0.55": 0.55, "0.65": 0.65,
    "0.7": 0.7, "0.95": 0.95, "0.97": 0.97, "1.6": 1.6, "2.2": 2.2, "2.8": 2.8, "0.0018": 0.0018,
    "0.0028": 0.0028, "0.0032": 0.0032, "0.0045": 0.0045, "1e-6": 1e-6, "1e-9": 1e-9,
    "0.000_9": 0.0009, "0.9": 0.9, "1e-5": 1e-5, "1.2": 1.2, "1.5": 1.5, "pi": math.pi,
}.items()}

TARGET_SAMPLE_RATE = 24_000  # src-tauri/src/audio.rs TARGET_SAMPLE_RATE
WHISPER_SAMPLE_RATE = 16_000  # commands.rs: faster-whisper/speech-cpp/sherpa-onnx/transformers-asr

# --------------------------------------------------------------------------- #
# Duration helpers (src-tauri/src/audio.rs)
# --------------------------------------------------------------------------- #


def duration_to_samples(duration_ms: int, sample_rate: int) -> int:
    """``duration_to_samples(Duration::from_millis(ms), rate)``."""
    return (duration_ms * 1_000_000 * sample_rate) // 1_000_000_000


def samples_to_duration_ns(sample_count: int, sample_rate: int) -> int:
    """``Duration::from_secs_f64(count as f64 / rate as f64)`` in nanoseconds.

    The conversion rounds the exact binary value of the ``f64`` quotient to
    the nearest nanosecond (ties to even), as Rust's ``from_secs_f64`` does.
    """
    if sample_rate == 0:
        return 0
    seconds = sample_count / sample_rate
    return round(Fraction(seconds) * 1_000_000_000)


def samples_to_duration_ms(sample_count: int, sample_rate: int) -> float:
    return samples_to_duration_ns(sample_count, sample_rate) / 1_000_000


# --------------------------------------------------------------------------- #
# Level meter and VAD
# --------------------------------------------------------------------------- #


def _sum_squares(samples: Sequence[float]) -> tuple[float, float]:
    """(f64 sum of squared clamped samples, f32 peak) as ``meter`` computes them."""
    peak = 0.0
    total = 0.0
    for sample in samples:
        value = _finite_clamped(sample)
        magnitude = -value if value < 0 else value
        if magnitude > peak:
            peak = magnitude
        total += value * value
    return total, peak


def meter(samples: Sequence[float]) -> tuple[float, float]:
    """``dsp::meter``: ``(rms, peak)`` of clamped finite samples."""
    if not samples:
        return 0.0, 0.0
    total, peak = _sum_squares(samples)
    return f32(math.sqrt(total / len(samples))), f32(peak)


def _chunks(samples: Sequence[float], size: int) -> Iterable[Sequence[float]]:
    for start in range(0, len(samples), size):
        yield samples[start:start + size]


@dataclass(frozen=True)
class VadResult:
    contains_voice: bool
    voiced_ms: float
    trailing_silence_ms: float
    rms: float
    peak: float
    voiced_ns: int = 0

    def as_tuple(self) -> tuple[bool, float, float, float, float]:
        return self.contains_voice, self.voiced_ms, self.trailing_silence_ms, self.rms, self.peak


class EnergyVad:
    """``vad::EnergyVad`` with ``EnergyVadConfig`` fields in milliseconds."""

    def __init__(self, frame_duration_ms: int = 20, rms_threshold: float = 0.01,
                 minimum_voice_duration_ms: int = 100) -> None:
        self.frame_duration_ms = frame_duration_ms
        self.rms_threshold = f32(rms_threshold)
        self.minimum_voice_duration_ms = minimum_voice_duration_ms

    def analyze_with_meter(self, samples: Sequence[float], sample_rate: int) -> VadResult:
        if not samples or sample_rate == 0:
            return VadResult(False, 0.0, 0.0, 0.0, 0.0)
        frame_len = max(duration_to_samples(self.frame_duration_ms, sample_rate), 1)
        voiced_samples = trailing_silent_samples = 0
        seen_voice = False
        peak = 0.0
        total = 0.0
        for frame in _chunks(samples, frame_len):
            frame_total, frame_peak = _sum_squares(frame)
            peak = max(peak, frame_peak)
            total += frame_total
            frame_rms = f32(math.sqrt(frame_total / len(frame)))
            if frame_rms >= self.rms_threshold:
                voiced_samples += len(frame)
                trailing_silent_samples = 0
                seen_voice = True
            elif seen_voice:
                trailing_silent_samples += len(frame)
        voiced_ns = samples_to_duration_ns(voiced_samples, sample_rate)
        return VadResult(
            contains_voice=voiced_ns >= self.minimum_voice_duration_ms * 1_000_000,
            voiced_ms=voiced_ns / 1_000_000,
            trailing_silence_ms=samples_to_duration_ms(trailing_silent_samples, sample_rate),
            rms=f32(math.sqrt(total / len(samples))),
            peak=f32(peak),
            voiced_ns=voiced_ns,
        )


# --------------------------------------------------------------------------- #
# Channel mixing and resampling (dsp.rs)
# --------------------------------------------------------------------------- #


def interleaved_to_mono(samples: Sequence[float], channels: int) -> list[float]:
    """Average complete interleaved frames in ``f32`` (incomplete tail dropped)."""
    if channels <= 0:
        return []
    if channels == 1:
        return list(samples)
    divisor = f32(float(channels))
    out = []
    for start in range(0, len(samples) - channels + 1, channels):
        total = -0.0
        for value in samples[start:start + channels]:
            total = f32(total + value)
        out.append(f32(total / divisor))
    return out


class Biquad:
    __slots__ = ("b0", "b1", "a1", "a2", "z1", "z2")

    def __init__(self, b0: float, b1: float, a1: float, a2: float) -> None:
        self.b0, self.b1, self.a1, self.a2 = b0, b1, a1, a2
        self.z1 = self.z2 = 0.0


class AntiAlias:
    """Eighth-order Butterworth low-pass: four ``f64`` biquads with state."""

    def __init__(self, source_rate: int, target_rate: int) -> None:
        omega = math.pi * 0.8 * target_rate / source_rate
        cosine = math.cos(omega)
        self.stages = []
        for stage in range(4):
            q = 1.0 / (2.0 * math.cos(((2 * stage + 1) * math.pi) / 16.0))
            alpha = math.sin(omega) / (2.0 * q)
            a0 = 1.0 + alpha
            b0 = (1.0 - cosine) / (2.0 * a0)
            self.stages.append(Biquad(b0, 2.0 * b0, -2.0 * cosine / a0, (1.0 - alpha) / a0))

    def process(self, samples: list[float]) -> list[float]:
        """Filter in place; each stage stores ``output as f32``."""
        for stage in self.stages:
            b0, b1, a1, a2 = stage.b0, stage.b1, stage.a1, stage.a2
            z1, z2 = stage.z1, stage.z2
            outputs = []
            append = outputs.append
            for sample in samples:
                value = sample if math.isfinite(sample) else 0.0
                output = b0 * value + z1
                z1 = b1 * value - a1 * output + z2
                z2 = b0 * value - a2 * output
                append(output)
            stage.z1, stage.z2 = z1, z2
            samples[:] = _round_all(outputs)
        return samples


def _interpolate(samples: Sequence[float], output_len: int, scale: float) -> list[float]:
    last = len(samples) - 1
    lefts, rights, fractions = [], [], []
    for index in range(output_len):
        position = index * scale
        left = math.floor(position)
        lefts.append(samples[left])
        rights.append(samples[min(left + 1, last)])
        fractions.append(position - left)
    fractions = _round_all(fractions)
    deltas = _round_all(r - l for l, r in zip(lefts, rights))
    steps = _round_all(d * f for d, f in zip(deltas, fractions))
    return _round_all(l + s for l, s in zip(lefts, steps))


def resample_linear(samples: Sequence[float], source_rate: int, target_rate: int) -> list[float]:
    """``resample_linear`` / ``resample_linear_owned`` (identical results)."""
    if not samples or source_rate == 0 or target_rate == 0:
        return []
    if source_rate == target_rate:
        return list(samples)
    work = list(samples)
    if target_rate < source_rate:
        AntiAlias(source_rate, target_rate).process(work)
    output_len = (len(work) * target_rate) // source_rate
    if output_len == 0:
        return []
    return _interpolate(work, output_len, source_rate / target_rate)


# --------------------------------------------------------------------------- #
# Enhancement building blocks (dsp.rs)
# --------------------------------------------------------------------------- #


def _sum_sq_of(samples: Sequence[float]) -> float:
    total = 0.0
    for sample in samples:
        value = _finite_clamped(sample)
        total += value * value
    return total


def sanitize_and_high_pass(samples: list[float], sample_rate: int, *, exact_f32: bool = True) -> float:
    """70 Hz first-order RC high-pass in place; returns the clamped ``f64`` sum of squares."""
    r = f32 if exact_f32 else _identity
    cutoff_hz = r(70.0)
    dt = r(1.0 / r(float(sample_rate)))
    rc = r(1.0 / r(r(2.0 * (_C["pi"] if exact_f32 else math.pi)) * cutoff_hz))
    alpha = r(rc / r(rc + dt))
    previous_input = previous_output = 0.0
    total = 0.0
    for index, sample in enumerate(samples):
        value = sample if math.isfinite(sample) else 0.0
        output = r(alpha * r(r(previous_output + value) - previous_input))
        previous_input = value
        previous_output = output
        samples[index] = output
        clamped = _finite_clamped(output)
        total += clamped * clamped
    return total


def silent_noise_floor(samples: Sequence[float], sample_rate: int, frame_duration_ms: int = 20,
                       rms_threshold: float = 0.01) -> float | None:
    """Median RMS of VAD-silent frames, floored at 0.0005; None without one."""
    frame_len = max(duration_to_samples(frame_duration_ms, sample_rate), 1)
    threshold = f32(rms_threshold)
    silent_levels = [rms for rms in (meter(frame)[0] for frame in _chunks(samples, frame_len)) if rms < threshold]
    if not silent_levels:
        return None
    silent_levels.sort()
    return max(silent_levels[len(silent_levels) // 2], _C["0.000_5"])


NOISE_SUPPRESSION = {
    # level: (strength, minimum_gain)
    "low": (1.5, 0.45),
    "medium": (2.0, 0.2),
    "high": (2.8, 0.08),
}


def _suppress(samples: list[float], sample_rate: int, noise_floor: float, strength: float,
              minimum_gain: float, r: Callable[[float], float]) -> float:
    """The 10 ms stationary-noise gate shared by Rust and Module A."""
    frame_len = max(sample_rate // 100, 1)
    threshold = r(noise_floor * strength)
    attack, release = (_C["0.65"], _C["0.18"]) if r is f32 else (0.65, 0.18)
    smoothed_gain = 1.0
    total = 0.0
    exact = r is f32
    for start in range(0, len(samples), frame_len):
        frame = samples[start:start + frame_len]
        rms = meter(frame)[0]
        if rms >= threshold:
            target_gain = 1.0
        else:
            target_gain = min(max(r(rms / threshold), minimum_gain), 1.0)
        smoothing = attack if target_gain > smoothed_gain else release
        smoothed_gain = r(smoothed_gain + r(r(target_gain - smoothed_gain) * smoothing))
        scaled = _round_all((sample * smoothed_gain for sample in frame), exact)
        samples[start:start + frame_len] = scaled
        total += _sum_sq_of(scaled)
    return total


def suppress_stationary_noise(samples: list[float], sample_rate: int, level: str = "medium",
                              frame_duration_ms: int = 20, rms_threshold: float = 0.01,
                              *, exact_f32: bool = True) -> float | None:
    """``suppress_stationary_noise``; None (samples untouched) when Off or no silent frame."""
    level = level.lower()
    if level == "off":
        return None
    if level not in NOISE_SUPPRESSION:
        raise ValueError(f"unknown noise suppression level {level!r}")
    noise_floor = silent_noise_floor(samples, sample_rate, frame_duration_ms, rms_threshold)
    if noise_floor is None:
        return None
    strength, minimum_gain = NOISE_SUPPRESSION[level]
    r = f32 if exact_f32 else _identity
    return _suppress(samples, sample_rate, noise_floor, r(strength), r(minimum_gain), r)


def automatic_gain(measured_rms: float) -> float:
    """``(0.1 / measured_rms).clamp(0.5, 4.0)`` above 0.0001 RMS, else 1.0."""
    if measured_rms > _C["0.000_1"]:
        return min(max(f32(_C["0.1"] / measured_rms), 0.5), 4.0)
    return 1.0


def soft_limit(value: float, *, exact_f32: bool = True) -> float:
    r = f32 if exact_f32 else _identity
    knee = _C["0.95"] if exact_f32 else 0.95
    width = _C["0.05"] if exact_f32 else 0.05
    magnitude = abs(value)
    if magnitude <= knee:
        return value
    if value != value:
        return value
    shaped = r(knee + r(width * r(math.tanh(r(r(magnitude - knee) / width)))))
    return math.copysign(shaped, value)


def _apply_gain(samples: list[float], gain: float, exact: bool) -> None:
    scaled = _round_all((sample * gain for sample in samples), exact)
    for index, value in enumerate(scaled):
        if not (-0.95 < value < 0.95):
            scaled[index] = soft_limit(value, exact_f32=exact)
    samples[:] = scaled


def _measured_rms(sum_sq: float, length: int, r: Callable[[float], float]) -> float:
    return r(math.sqrt(sum_sq / length))


# --------------------------------------------------------------------------- #
# Module A: percentile floor, gentle suppression, SNR-capped AGC
# --------------------------------------------------------------------------- #
MODULE_A_PERCENTILE = 15
MODULE_A_FLOOR_MINIMUM = 0.0002
MODULE_A_NS_STRENGTH = 1.6
MODULE_A_NS_MINIMUM_GAIN = 0.70
MODULE_A_TARGET_RMS = 0.08
MODULE_A_MAX_GAIN = 16.0
MODULE_A_MAX_BOOSTED_NOISE_RMS = 0.0028


def percentile_noise_floor(samples: Sequence[float], sample_rate: int, frame_duration_ms: int = 20,
                           percentile: int = MODULE_A_PERCENTILE) -> float:
    """``levels[((len - 1) * p) // 100]`` of all frame RMS values, floored at 0.0002."""
    frame_len = max(duration_to_samples(frame_duration_ms, sample_rate), 1)
    levels = sorted(meter(frame)[0] for frame in _chunks(samples, frame_len))
    if not levels:
        return _C["0.000_2"]
    return max(levels[((len(levels) - 1) * percentile) // 100], _C["0.000_2"])


def snr_capped_gain(measured_rms: float, noise_floor: float, *, manual_gain: float = 1.0,
                    exact_f32: bool = True) -> float:
    """Extended AGC (target 0.08, gain range [0.5, 16x]).

    The ``noise_floor * (manual_gain * auto_gain) <= 0.0028`` cap (strictly below
    Module B's 0.0045 full-band VAD threshold) only restricts amplification so
    continuous loud speech without silence is never attenuated below [0.5, 1.0].
    """
    r = f32 if exact_f32 else _identity
    c = _C if exact_f32 else {"0.0028": 0.0028, "1e-9": 1e-9, "0.08": 0.08, "0.000_1": 0.0001}
    manual_boost = max(r(manual_gain), 1.0)
    combined_cap = min(MODULE_A_MAX_GAIN, max(1.0, r(c["0.0028"] / max(noise_floor, c["1e-9"]))))
    effective_max_gain = max(r(combined_cap / manual_boost), 0.5)
    if measured_rms > c["0.000_1"]:
        return min(max(r(c["0.08"] / measured_rms), 0.5), effective_max_gain)
    return 1.0


# --------------------------------------------------------------------------- #
# Module B: whisper-aware dual-feature VAD with hangover
# --------------------------------------------------------------------------- #
MODULE_B_FULLBAND_RMS = 0.0045
MODULE_B_HF_RMS = 0.0032
MODULE_B_HF_RATIO = 0.55
MODULE_B_MIN_RMS = 0.0018
MODULE_B_NOISE_MULTIPLIER = 2.2
MODULE_B_PREEMPHASIS = 0.97
MODULE_B_HANGOVER_FRAMES = 6
MODULE_B_MIN_CONSECUTIVE = 2
MODULE_B_MINIMUM_VOICE_MS = 80


class DualFeatureVad:
    """Full-band RMS OR (pre-emphasized RMS + HF ratio + noise-relative RMS), with hangover."""

    def __init__(self, frame_duration_ms: int = 20, minimum_voice_duration_ms: int = MODULE_B_MINIMUM_VOICE_MS,
                 *, exact_f32: bool = True) -> None:
        self.frame_duration_ms = frame_duration_ms
        self.minimum_voice_duration_ms = minimum_voice_duration_ms
        self.exact = exact_f32

    def analyze_with_meter(self, samples: Sequence[float], sample_rate: int) -> tuple[VadResult, float]:
        """``(analysis, est_noise_floor)`` of the enhanced samples."""
        if not samples or sample_rate == 0:
            return VadResult(False, 0.0, 0.0, 0.0, 0.0), _C["0.000_2"]
        exact = self.exact
        r = f32 if exact else _identity
        if exact:
            fullband, hf_min, ratio_min, rms_min = _C["0.0045"], _C["0.0032"], _C["0.55"], _C["0.0018"]
            multiplier, coefficient, epsilon = _C["2.2"], _C["0.97"], _C["1e-6"]
        else:
            fullband, hf_min, ratio_min, rms_min = (MODULE_B_FULLBAND_RMS, MODULE_B_HF_RMS, MODULE_B_HF_RATIO,
                                                    MODULE_B_MIN_RMS)
            multiplier, coefficient, epsilon = MODULE_B_NOISE_MULTIPLIER, MODULE_B_PREEMPHASIS, 1e-6
        est_noise_floor = percentile_noise_floor(samples, sample_rate, self.frame_duration_ms)
        noise_gate = max(rms_min, r(multiplier * est_noise_floor))
        clamped = [_finite_clamped(sample) for sample in samples]
        products = _round_all((coefficient * value for value in [0.0, *clamped[:-1]]), exact)
        emphasized = _round_all((value - product for value, product in zip(clamped, products)), exact)
        frame_len = max(duration_to_samples(self.frame_duration_ms, sample_rate), 1)
        voiced_samples = trailing_silent_samples = 0
        consecutive_active = hangover_remaining = 0
        seen_voice = False
        for start in range(0, len(samples), frame_len):
            frame = samples[start:start + frame_len]
            frame_rms = meter(frame)[0]
            hf_total = 0.0
            for value in emphasized[start:start + frame_len]:
                hf_total += value * value
            hf_rms = r(math.sqrt(hf_total / len(frame)))
            hf_ratio = r(hf_rms / max(frame_rms, epsilon))
            active = frame_rms >= fullband or (hf_rms >= hf_min and hf_ratio >= ratio_min and frame_rms >= noise_gate)
            if active:
                consecutive_active += 1
                if consecutive_active >= MODULE_B_MIN_CONSECUTIVE:
                    hangover_remaining = MODULE_B_HANGOVER_FRAMES
            else:
                consecutive_active = 0
                if hangover_remaining > 0:
                    hangover_remaining -= 1
                    active = True
            if active:
                voiced_samples += len(frame)
                trailing_silent_samples = 0
                seen_voice = True
            elif seen_voice:
                trailing_silent_samples += len(frame)
        voiced_ns = samples_to_duration_ns(voiced_samples, sample_rate)
        rms, peak = meter(samples)
        return VadResult(
            contains_voice=voiced_ns >= self.minimum_voice_duration_ms * 1_000_000,
            voiced_ms=voiced_ns / 1_000_000,
            trailing_silence_ms=samples_to_duration_ms(trailing_silent_samples, sample_rate),
            rms=rms,
            peak=peak,
            voiced_ns=voiced_ns,
        ), est_noise_floor


# --------------------------------------------------------------------------- #
# Module C: spectral-tilt hypotheses
# --------------------------------------------------------------------------- #
MODULE_C_SHELF_HZ = 500.0
MODULE_C_SHELF_MIX = 0.5
MODULE_C_PREEMPHASIS = 0.35


def low_shelf_warmth(samples: list[float], sample_rate: int, *, exact_f32: bool = True) -> None:
    """``y = x + 0.5 * lp`` with a 500 Hz leaky integrator ``lp``; in place."""
    r = f32 if exact_f32 else _identity
    alpha = r(math.exp(-2.0 * math.pi * MODULE_C_SHELF_HZ / sample_rate))
    one_minus = r(1.0 - alpha)
    mix = MODULE_C_SHELF_MIX
    lowpass = 0.0
    for index, value in enumerate(samples):
        lowpass = r(r(one_minus * value) + r(alpha * lowpass))
        samples[index] = r(value + r(mix * lowpass))


def high_frequency_emphasis(samples: list[float], *, exact_f32: bool = True) -> None:
    """``y[n] = x[n] - 0.35 * x[n - 1]`` with ``x[-1] = 0``; in place."""
    coefficient = _C["0.35"] if exact_f32 else MODULE_C_PREEMPHASIS
    products = _round_all((coefficient * value for value in [0.0, *samples[:-1]]), exact_f32)
    samples[:] = _round_all((value - product for value, product in zip(samples, products)), exact_f32)


# --------------------------------------------------------------------------- #
# QuietWhisper v2 (docs/tasks/issue-131-quiet-whisper-v2.md, A1-A3)
# --------------------------------------------------------------------------- #
V2_FLOOR_WINDOW_FRAMES = 5
V2_FLOOR_MINIMUM = 1e-5
V2_PEAK_LIMIT = 0.9


def _minimum_statistics(levels: Sequence[float], *, exact_f32: bool = True) -> float:
    """A1 steps 2-3 on frame RMS values: the quietest five-frame mean power, as RMS."""
    minimum = _C["1e-5"] if exact_f32 else V2_FLOOR_MINIMUM
    start = 0
    while start < len(levels) and levels[start] < minimum:
        start += 1  # digital silence before the device delivers audio
    levels = levels[start:]
    silent = [level < minimum for level in levels]
    if sum(silent) * 5 >= len(levels):
        return minimum  # nothing left, or digital silence is the real background
    if any(silent):  # dropouts, with the partly silent frames beside them
        levels = [level for at, level in enumerate(levels) if not any(silent[max(at - 1, 0):at + 2])]
        if not levels:
            return minimum
    window = min(V2_FLOOR_WINDOW_FRAMES, len(levels))
    powers = []
    for first in range(len(levels) - window + 1):
        total = 0.0
        for level in levels[first:first + window]:
            total += level * level
        powers.append(total / window)
    r = f32 if exact_f32 else _identity
    return max(r(math.sqrt(min(powers))), minimum)


def _floor_levels(levels: list[float], sample_count: int, frame_len: int) -> list[float]:
    """Drop the incomplete last frame's level, unless it is the only frame."""
    return levels[:sample_count // frame_len] or levels


def minimum_statistics_floor(samples: Sequence[float], sample_rate: int, frame_duration_ms: int = 20,
                             *, exact_f32: bool = True) -> float:
    """Noise floor (A1) of the complete frames of ``samples``."""
    frame_len = max(duration_to_samples(frame_duration_ms, sample_rate), 1)
    levels = [meter(frame)[0] for frame in _chunks(samples, frame_len)]
    return _minimum_statistics(_floor_levels(levels, len(samples), frame_len), exact_f32=exact_f32)


def peak_limited_gain(measured_rms: float, peak: float, *, manual_gain: float = 1.0,
                      exact_f32: bool = True) -> float:
    """Automatic gain (A2): target 0.08 RMS within [0.5, 16], output peak at most 0.9."""
    r = f32 if exact_f32 else _identity
    if not measured_rms > (_C["0.000_1"] if exact_f32 else 0.0001):
        return 1.0
    limit = r(V2_PEAK_LIMIT)
    gain = min(max(r(r(MODULE_A_TARGET_RMS) / measured_rms), 0.5), MODULE_A_MAX_GAIN)
    boosted_peak = r(manual_gain * peak)
    if r(boosted_peak * gain) > limit:
        gain = r(limit / boosted_peak)
    return gain


class DualFeatureVadV2(DualFeatureVad):
    """``DualFeatureVad`` with minimum-statistics floors and noise-relative thresholds (A3)."""

    def _classify(self, samples: Sequence[float], sample_rate: int) -> tuple[list[tuple[bool, bool]], float]:
        exact = self.exact
        r = f32 if exact else _identity
        coefficient, epsilon = r(MODULE_B_PREEMPHASIS), r(1e-6)
        clamped = [_finite_clamped(sample) for sample in samples]
        products = _round_all((coefficient * value for value in [0.0, *clamped[:-1]]), exact)
        emphasized = _round_all((value - product for value, product in zip(clamped, products)), exact)
        frame_len = max(duration_to_samples(self.frame_duration_ms, sample_rate), 1)
        levels = [meter(frame)[0] for frame in _chunks(clamped, frame_len)]
        hf_levels = []
        for frame in _chunks(emphasized, frame_len):
            # Not clamped: pre-emphasis of a clamped signal can exceed 1.0.
            hf_total = 0.0
            for value in frame:
                hf_total += value * value
            hf_levels.append(r(math.sqrt(hf_total / len(frame))))
        floor = _minimum_statistics(_floor_levels(levels, len(samples), frame_len), exact_f32=exact)
        hf_floor = _minimum_statistics(_floor_levels(hf_levels, len(samples), frame_len), exact_f32=exact)
        relative = r(r(1.5) * floor)
        fullband = max(r(MODULE_B_FULLBAND_RMS), relative)
        hf_min = max(r(MODULE_B_HF_RMS), r(r(1.5) * hf_floor))
        hf_fullband = r(r(1.2) * floor)
        continuation = max(r(0.0009), relative)
        ratio_min = r(MODULE_B_HF_RATIO)

        decisions = []
        consecutive_active = hangover_remaining = 0
        for rms, hf_rms in zip(levels, hf_levels):
            active = rms >= fullband or (
                hf_rms >= hf_min and r(hf_rms / max(rms, epsilon)) >= ratio_min and rms >= hf_fullband)
            if active:
                consecutive_active += 1
                if consecutive_active >= MODULE_B_MIN_CONSECUTIVE:
                    hangover_remaining = MODULE_B_HANGOVER_FRAMES
            else:
                consecutive_active = 0
                if hangover_remaining > 0:
                    hangover_remaining -= 1
                    active = True
            decisions.append((active, active or rms >= continuation))
        return decisions, floor

    def frame_decisions(self, samples: Sequence[float], sample_rate: int) -> list[tuple[bool, bool]]:
        """``(voice, continuation)`` per frame; continuation is what keeps an endpoint open."""
        if not samples or sample_rate == 0:
            return []
        return self._classify(samples, sample_rate)[0]

    def analyze_with_meter(self, samples: Sequence[float], sample_rate: int) -> tuple[VadResult, float]:
        """``(analysis, floor)``; durations count voice frames, not continuation."""
        if not samples or sample_rate == 0:
            return VadResult(False, 0.0, 0.0, 0.0, 0.0), _C["1e-5"]
        decisions, floor = self._classify(samples, sample_rate)
        frame_len = max(duration_to_samples(self.frame_duration_ms, sample_rate), 1)
        voiced_samples = trailing_silent_samples = 0
        seen_voice = False
        for index, (active, _) in enumerate(decisions):
            length = min(frame_len, len(samples) - index * frame_len)
            if active:
                voiced_samples += length
                trailing_silent_samples = 0
                seen_voice = True
            elif seen_voice:
                trailing_silent_samples += length
        voiced_ns = samples_to_duration_ns(voiced_samples, sample_rate)
        rms, peak = meter(samples)
        return VadResult(
            contains_voice=voiced_ns >= self.minimum_voice_duration_ms * 1_000_000,
            voiced_ms=voiced_ns / 1_000_000,
            trailing_silence_ms=samples_to_duration_ms(trailing_silent_samples, sample_rate),
            rms=rms,
            peak=peak,
            voiced_ns=voiced_ns,
        ), floor


# --------------------------------------------------------------------------- #
# Profiles
# --------------------------------------------------------------------------- #


@dataclass(frozen=True)
class Profile:
    name: str
    dsp: str  # "rust", "module_a", "v2" or "v2_gated"
    vad: str  # "energy", "dual" or "dual_v2"
    tilt: str | None = None  # None, "lowboost" or "preemph"
    description: str = ""


PROFILES: dict[str, Profile] = {
    profile.name: profile
    for profile in (
        Profile("normal", "rust", "energy", None, "exact Rust enhance_audio_with_vad + EnergyVad (0.01 RMS, 100 ms)"),
        Profile("ablation_a_agc", "module_a", "energy", None, "Module A only: percentile floor, gentle NS, SNR-capped AGC"),
        Profile("ablation_b_vad", "rust", "dual", None, "Module B only: Rust DSP + dual-feature VAD with hangover"),
        Profile("quiet_whisper", "module_a", "dual", None, "Module A + Module B"),
        Profile("quiet_whisper_tilt_lowboost", "module_a", "dual", "lowboost", "Module A + B + C low-shelf warmth"),
        Profile("quiet_whisper_preemph", "module_a", "dual", "preemph", "Module A + B + C high-frequency emphasis"),
        Profile("quiet_whisper_v2", "v2", "dual_v2", None, "Issue #131 v2 without the waveform noise gate"),
        Profile("quiet_whisper_v2_gated", "v2_gated", "dual_v2", None, "Issue #131 v2 with the noise gate (Medium)"),
    )
}


def _module_a_dsp(samples: list[float], sample_rate: int, tilt: str | None, exact: bool) -> tuple[float, float]:
    """Module A (and optional Module C) in place; returns (noise_floor, automatic_gain)."""
    r = f32 if exact else _identity
    sanitize_and_high_pass(samples, sample_rate, exact_f32=exact)
    noise_floor = percentile_noise_floor(samples, sample_rate)
    sum_sq = _suppress(samples, sample_rate, noise_floor, r(MODULE_A_NS_STRENGTH), r(MODULE_A_NS_MINIMUM_GAIN), r)
    if tilt is not None:
        if tilt == "lowboost":
            low_shelf_warmth(samples, sample_rate, exact_f32=exact)
        elif tilt == "preemph":
            high_frequency_emphasis(samples, exact_f32=exact)
        else:
            raise ValueError(f"unknown tilt {tilt!r}")
        sum_sq = _sum_sq_of(samples)
        # The filter changes the noise level: guard with the larger floor.
        noise_floor = max(noise_floor, percentile_noise_floor(samples, sample_rate))
    measured_rms = _measured_rms(sum_sq, len(samples), r)
    gain = snr_capped_gain(measured_rms, noise_floor, exact_f32=exact)
    _apply_gain(samples, r(1.0 * gain), exact)
    return noise_floor, gain


def _v2_dsp(samples: list[float], sample_rate: int, gated: bool, exact: bool) -> tuple[float, float]:
    """QuietWhisper v2 (A2) in place; returns (noise_floor, automatic_gain).

    The floor is reported for both variants but only the gate uses it.
    """
    r = f32 if exact else _identity
    sum_sq = sanitize_and_high_pass(samples, sample_rate, exact_f32=exact)
    noise_floor = minimum_statistics_floor(samples, sample_rate, exact_f32=exact)
    if gated:
        sum_sq = _suppress(samples, sample_rate, noise_floor, r(MODULE_A_NS_STRENGTH), r(MODULE_A_NS_MINIMUM_GAIN), r)
    measured_rms = _measured_rms(sum_sq, len(samples), r)
    peak = max((abs(sample) for sample in samples if math.isfinite(sample)), default=0.0)
    gain = peak_limited_gain(measured_rms, peak, exact_f32=exact)
    _apply_gain(samples, r(1.0 * gain), exact)
    return noise_floor, gain


def _rust_dsp(samples: list[float], sample_rate: int, exact: bool) -> tuple[float | None, float]:
    """``enhance_audio_with_vad`` with the default config, in place."""
    r = f32 if exact else _identity
    sum_sq = sanitize_and_high_pass(samples, sample_rate, exact_f32=exact)
    noise_floor = silent_noise_floor(samples, sample_rate)
    if noise_floor is not None:
        strength, minimum_gain = NOISE_SUPPRESSION["medium"]
        sum_sq = _suppress(samples, sample_rate, noise_floor, r(strength), r(minimum_gain), r)
    measured_rms = _measured_rms(sum_sq, len(samples), r)
    gain = automatic_gain(measured_rms) if exact else (
        min(max(0.1 / measured_rms, 0.5), 4.0) if measured_rms > 0.0001 else 1.0)
    _apply_gain(samples, r(1.0 * gain), exact)
    return noise_floor, gain


def process_samples(samples: Sequence[float], sample_rate: int, *, profile: str = "normal",
                    exact_f32: bool = True) -> dict[str, Any]:
    """Enhance mono samples and run the profile's VAD.

    The input is rounded to ``f32`` first (the app's samples are ``f32``).
    ``dsp_ms`` is this Python implementation's wall time, not the Rust cost.
    """
    if profile not in PROFILES:
        raise ValueError(f"unknown profile {profile!r}; choose from {', '.join(PROFILES)}")
    spec = PROFILES[profile]
    work = _round_all(samples, exact_f32)
    input_rms = meter(work)[0]
    started = time.perf_counter()
    noise_floor: float | None = None
    gain = 1.0
    vad_noise_floor: float | None = None
    if work and sample_rate > 0:
        if spec.dsp == "rust":
            noise_floor, gain = _rust_dsp(work, sample_rate, exact_f32)
        elif spec.dsp in ("v2", "v2_gated"):
            noise_floor, gain = _v2_dsp(work, sample_rate, spec.dsp == "v2_gated", exact_f32)
        else:
            noise_floor, gain = _module_a_dsp(work, sample_rate, spec.tilt, exact_f32)
    if spec.vad == "energy":
        analysis = EnergyVad().analyze_with_meter(work, sample_rate)
    else:
        vad = DualFeatureVadV2 if spec.vad == "dual_v2" else DualFeatureVad
        analysis, vad_noise_floor = vad(exact_f32=exact_f32).analyze_with_meter(work, sample_rate)
    dsp_ms = (time.perf_counter() - started) * 1000.0
    result: dict[str, Any] = {
        "samples": work,
        "sample_rate": sample_rate,
        "profile": profile,
        "vad_passed": analysis.contains_voice,
        "voiced_ms": analysis.voiced_ms,
        "trailing_silence_ms": analysis.trailing_silence_ms,
        "input_rms": input_rms,
        "output_rms": analysis.rms,
        "output_peak": analysis.peak,
        "estimated_noise_floor": noise_floor,
        "applied_agc_gain": gain,
        "dsp_ms": dsp_ms,
    }
    if vad_noise_floor is not None:
        result["vad_noise_floor"] = vad_noise_floor
    return result


# --------------------------------------------------------------------------- #
# WAV I/O (wav.rs)
# --------------------------------------------------------------------------- #
I16_MAX = 32767


def _round_half_away(value: float) -> int:
    """Rust ``f32::round``: halfway cases away from zero."""
    return int(math.floor(value + 0.5)) if value >= 0 else int(math.ceil(value - 0.5))


def pcm16_values(samples: Iterable[float]) -> list[int]:
    """The PCM16 integers ``write_pcm16_wav`` stores for ``samples``."""
    scale = f32(float(I16_MAX))
    values = []
    for sample in samples:
        normalized = _finite_clamped(sample)
        values.append(max(-32768, min(32767, _round_half_away(f32(normalized * scale)))))
    return values


def pcm16_bytes(samples: Iterable[float]) -> bytes:
    values = pcm16_values(samples)
    return struct.pack(f"<{len(values)}h", *values)


def _wav_header(data_size: int, sample_rate: int) -> bytes:
    return b"".join((
        b"RIFF", struct.pack("<I", 36 + data_size), b"WAVEfmt ", struct.pack("<I", 16),
        struct.pack("<HH", 1, 1), struct.pack("<I", sample_rate), struct.pack("<I", sample_rate * 2),
        struct.pack("<HH", 2, 16), b"data", struct.pack("<I", data_size),
    ))


def write_pcm16_wav(path: str | Path, samples: Sequence[float], sample_rate: int) -> None:
    """Canonical 44-byte-header mono PCM16 WAV, quantized as ``wav.rs`` does."""
    data = pcm16_bytes(samples)
    if len(data) > 0xFFFFFFFF - 36:
        raise ValueError("WAV artifact is too large")
    Path(path).write_bytes(_wav_header(len(data), sample_rate) + data)


def read_pcm16_wav(path: str | Path) -> tuple[list[float], int]:
    """Strict reader of the canonical layout ``write_pcm16_wav`` produces."""
    data = Path(path).read_bytes()

    def field(at: int) -> int:
        return struct.unpack_from("<I", data, at)[0]

    valid = len(data) >= 44 and (
        data[0:4] == b"RIFF"
        and field(4) == len(data) - 8
        and data[8:16] == b"WAVEfmt "
        and field(16) == 16
        and data[20:24] == bytes([1, 0, 1, 0])
        and field(24) > 0
        and field(24) * 2 == field(28)
        and data[32:36] == bytes([2, 0, 16, 0])
        and data[36:40] == b"data"
        and field(40) == len(data) - 44
        and field(40) % 2 == 0
    )
    if not valid:
        raise ValueError("WAV artifact has an unexpected layout")
    count = (len(data) - 44) // 2
    values = struct.unpack_from(f"<{count}h", data, 44)
    scale = float(I16_MAX)
    return _round_all(value / scale for value in values), field(24)


def load_wav_mono(path: str | Path) -> tuple[list[float], int]:
    """Read a PCM WAV of any channel count as ``f32`` mono samples.

    16-bit samples become ``i16 / 32767`` like ``read_pcm16_wav``; 24- and
    32-bit integer PCM are scaled by their own positive maximum and unsigned
    8-bit PCM by 128. Channels are averaged with ``interleaved_to_mono``.
    """
    try:
        with wave.open(str(path), "rb") as stream:
            channels = stream.getnchannels()
            width = stream.getsampwidth()
            rate = stream.getframerate()
            frames = stream.readframes(stream.getnframes())
    except (wave.Error, EOFError) as exc:
        raise ValueError(f"{path}: unsupported or malformed WAV ({exc})") from exc
    if width == 2:
        count = len(frames) // 2
        values: Sequence[int] = struct.unpack(f"<{count}h", frames[:count * 2])
        scale = float(I16_MAX)
    elif width == 1:
        values = [byte - 128 for byte in frames]
        scale = 128.0
    elif width == 3:
        values = [int.from_bytes(frames[i:i + 3], "little", signed=True) for i in range(0, len(frames) - 2, 3)]
        scale = float(2 ** 23 - 1)
    elif width == 4:
        count = len(frames) // 4
        values = struct.unpack(f"<{count}i", frames[:count * 4])
        scale = float(2 ** 31 - 1)
    else:
        raise ValueError(f"{path}: unsupported sample width {width}")
    samples = _round_all(value / scale for value in values)
    return interleaved_to_mono(samples, channels), rate


def process_wav_file(input_path: str | Path, output_path: str | Path | None = None, *, profile: str = "normal",
                     target_sample_rate: int | None = None, exact_f32: bool = True) -> dict[str, Any]:
    """Read, optionally resample, enhance and VAD one WAV; optionally write PCM16.

    Returns the ``process_samples`` metrics without the sample list, plus the
    source/output rates, ``sample_count`` and ``output_path`` when written.
    """
    samples, source_rate = load_wav_mono(input_path)
    rate = source_rate
    if target_sample_rate is not None and target_sample_rate != source_rate:
        samples = resample_linear(samples, source_rate, target_sample_rate)
        rate = target_sample_rate
    result = process_samples(samples, rate, profile=profile, exact_f32=exact_f32)
    processed = result.pop("samples")
    result["source_sample_rate"] = source_rate
    result["sample_count"] = len(processed)
    if output_path is not None:
        write_pcm16_wav(output_path, processed, rate)
        result["output_path"] = str(output_path)
    return result


# --------------------------------------------------------------------------- #
# Golden vectors
# --------------------------------------------------------------------------- #
GOLDEN_SAMPLE_RATE = 16_000
GOLDEN_PROFILES = {  # version -> profiles; the schema is "whisper-dsp-golden/<version>"
    1: ("normal", "quiet_whisper"),
    2: ("normal", "quiet_whisper_v2", "quiet_whisper_v2_gated"),
}


def _tone(seconds: float, frequency: float, rms: float, sample_rate: int = GOLDEN_SAMPLE_RATE) -> list[float]:
    amplitude = rms * math.sqrt(2.0)
    count = int(round(seconds * sample_rate))
    return _round_all(math.sin(2.0 * math.pi * frequency * index / sample_rate) * amplitude for index in range(count))


def _lcg_noise(count: int, rms: float, seed: int) -> list[float]:
    """Deterministic uniform noise from a 32-bit LCG (no ``random`` state)."""
    state = seed & 0xFFFFFFFF
    amplitude = rms * math.sqrt(3.0)
    values = []
    for _ in range(count):
        state = (1664525 * state + 1013904223) & 0xFFFFFFFF
        values.append((state / 0x100000000 * 2.0 - 1.0) * amplitude)
    return _round_all(values)


def _silence(seconds: float, sample_rate: int = GOLDEN_SAMPLE_RATE) -> list[float]:
    return [0.0] * int(round(seconds * sample_rate))


def _mix(first: Sequence[float], second: Sequence[float]) -> list[float]:
    return _round_all(a + b for a, b in zip(first, second))


def _tight_recording() -> list[float]:
    """0.8 s of alternating strong/weak syllables with one 40 ms pause (5%)."""
    pattern = "SSSWWW" * 3 + "__" + "SSSWWW" * 3 + "SS"
    frame = GOLDEN_SAMPLE_RATE // 50
    count = len(pattern) * frame
    voiced = _mix(_tone(count / GOLDEN_SAMPLE_RATE, 220.0, 0.018), _tone(count / GOLDEN_SAMPLE_RATE, 1_760.0, 0.008))
    breath = _lcg_noise(count, 0.004, 131)
    room = _lcg_noise(count, 0.0003, 132)
    sources = {"S": voiced, "W": breath, "_": room}
    return [sources[pattern[index // frame]][index] for index in range(count)]


def _speech_over_white_noise() -> list[float]:
    """0.2 s of quiet speech-like tones inside 0.6 s of -51 dBFS white noise."""
    noise = _lcg_noise(int(0.6 * GOLDEN_SAMPLE_RATE), 10 ** (-51 / 20), 151)
    speech = _silence(0.2) + _mix(_tone(0.2, 250.0, 0.01), _tone(0.2, 2_000.0, 0.005)) + _silence(0.2)
    return _mix(noise, speech)


def _whisper_with_click() -> list[float]:
    """0.2 s holding a whisper burst and a loud click, so the output peak caps the gain."""
    samples = _silence(0.06) + _lcg_noise(int(0.08 * GOLDEN_SAMPLE_RATE), 0.004, 171) + _silence(0.06)
    click = len(samples) // 2
    samples[click:click + 3] = _round_all((0.2, -0.25, 0.1))
    return samples


def golden_inputs(version: int = 1) -> dict[str, list[float]]:
    """Synthetic, license-free inputs at 16 kHz (no corpus audio)."""
    inputs = _golden_inputs_v1()
    if version >= 2:
        inputs["tight_recording"] = _tight_recording()
        inputs["speech_over_white_noise"] = _speech_over_white_noise()
        inputs["whisper_with_click"] = _whisper_with_click()
    return inputs


def _golden_inputs_v1() -> dict[str, list[float]]:
    quiet = 10 ** (-28 / 20) / math.sqrt(2.0)  # -28 dBFS peak sine
    return {
        "digital_silence": _silence(0.2),
        "hum_60hz": _tone(0.3, 60.0, 0.003),
        "loud_tone_300hz": _tone(0.2, 300.0, 0.3),
        "quiet_tone_minus28db": _tone(0.3, 300.0, quiet),
        "hf_whisper_burst": _silence(0.1) + _lcg_noise(int(0.2 * GOLDEN_SAMPLE_RATE), 0.003, 113) + _silence(0.1),
        "multi_segment": _silence(0.1) + _tone(0.15, 440.0, 0.05) + _silence(0.15) + _tone(0.2, 220.0, 0.02)
        + _silence(0.1),
    }


def _digest(samples: Sequence[float]) -> str:
    return hashlib.sha256(pcm16_bytes(samples)).hexdigest()


def _f32_text(samples: Sequence[float]) -> list[float]:
    """Nine significant digits: enough to parse back to the identical ``f32``."""
    return [float(f"{value:.9g}") for value in samples]


def export_golden_vectors(output_path: str | Path | None = None, *, version: int = 1) -> dict[str, Any]:
    """Process the synthetic inputs with the golden profiles; optionally write JSON."""
    if version not in GOLDEN_PROFILES:
        raise ValueError(f"unknown golden version {version!r}")
    profiles = GOLDEN_PROFILES[version]
    vectors = []
    for name, samples in golden_inputs(version).items():
        outputs = {}
        for profile in profiles:
            result = process_samples(samples, GOLDEN_SAMPLE_RATE, profile=profile)
            outputs[profile] = {
                "samples": _f32_text(result["samples"]),
                "pcm16_sha256": _digest(result["samples"]),
                "metrics": {key: result[key] for key in (
                    "vad_passed", "voiced_ms", "trailing_silence_ms", "input_rms", "output_rms", "output_peak",
                    "estimated_noise_floor", "applied_agc_gain") if key in result},
            }
        vectors.append({
            "name": name, "sample_rate": GOLDEN_SAMPLE_RATE, "sample_count": len(samples),
            "input": _f32_text(samples), "input_pcm16_sha256": _digest(samples), "outputs": outputs,
        })
    data = {
        "schema": f"whisper-dsp-golden/{version}",
        "generator": "scripts/whisper_dsp_research.py",
        "profiles": list(profiles),
        "sample_encoding": "f32 values printed with 9 significant digits; parse as f32 for the exact value",
        "tolerance": {"max_abs_sample_error_f32": 1e-5, "vad_agreement": "exact"},
        "vectors": vectors,
    }
    if output_path is not None:
        with Path(output_path).open("x", encoding="utf-8", newline="\n") as stream:
            json.dump(data, stream, ensure_ascii=False, separators=(",", ":"))
            stream.write("\n")
    return data


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #


def _positive_int(value: str) -> int:
    try:
        number = int(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("must be an integer") from exc
    if number <= 0:
        raise argparse.ArgumentTypeError("must be > 0")
    return number


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Research DSP/VAD front ends for whispered and quiet speech.")
    parser.add_argument("--input", metavar="WAV", help="WAV to process")
    parser.add_argument("--output", metavar="WAV", help="write the processed audio as a new PCM16 WAV")
    parser.add_argument("--profile", choices=list(PROFILES), default="normal", help="front-end profile (default: normal)")
    parser.add_argument("--target-sample-rate", type=_positive_int, metavar="HZ",
                        help="resample to this rate before processing (the app uses 16000 for Whisper-family backends)")
    parser.add_argument("--json", action="store_true", help="print metrics as JSON")
    parser.add_argument("--export-golden-vectors", nargs="?", const="-", metavar="PATH",
                        help="write synthetic golden vectors to a new file (stdout when PATH is omitted)")
    parser.add_argument("--golden-version", type=int, choices=sorted(GOLDEN_PROFILES), default=1,
                        help="golden vector set to export (default: 1)")
    args = parser.parse_args(argv)
    if args.export_golden_vectors is None and not args.input:
        parser.error("--input or --export-golden-vectors is required")
    if args.output and not args.input:
        parser.error("--output requires --input")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        if args.export_golden_vectors is not None:
            if args.export_golden_vectors == "-":
                print(json.dumps(export_golden_vectors(version=args.golden_version), ensure_ascii=False))
            else:
                export_golden_vectors(args.export_golden_vectors, version=args.golden_version)
            if not args.input:
                return 0
        if args.output and Path(args.output).exists():
            raise OSError(f"{args.output} exists; outputs are never overwritten")
        result = process_wav_file(args.input, args.output, profile=args.profile,
                                  target_sample_rate=args.target_sample_rate)
    except (OSError, ValueError) as exc:
        print(f"[whisper_dsp_research] error: {exc}", file=sys.stderr)
        return 2
    if args.json:
        print(json.dumps(result, ensure_ascii=False, indent=2))
    else:
        for key, value in result.items():
            print(f"{key}: {value}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
