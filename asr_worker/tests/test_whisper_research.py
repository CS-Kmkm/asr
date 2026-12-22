from __future__ import annotations

import contextlib
import hashlib
import importlib.util
import io
import json
import math
import random
import struct
import sys
import tempfile
import unittest
import wave
from pathlib import Path

_SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "whisper_dsp_research.py"


def _load_research_module():  # noqa: ANN202
    spec = importlib.util.spec_from_file_location("whisper_dsp_research_under_test", _SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    # Dataclasses resolve their module through sys.modules while the class is built.
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


wdr = _load_research_module()
f32 = wdr.f32
_GOLDEN_DIR = _SCRIPT.parents[1] / "docs" / "eval_set"
RATE = 16_000
FRAME = 320  # 20 ms at 16 kHz
PI32 = f32(math.pi)


def tone(seconds: float, frequency: float, rms: float, rate: int = RATE) -> list[float]:
    amplitude = rms * math.sqrt(2.0)
    return [math.sin(2.0 * math.pi * frequency * i / rate) * amplitude for i in range(round(seconds * rate))]


def silence(seconds: float, rate: int = RATE) -> list[float]:
    return [0.0] * round(seconds * rate)


def noise(seconds: float, rms: float, seed: int, rate: int = RATE) -> list[float]:
    """Uniform white noise: broadband, so its pre-emphasized level exceeds its full-band level."""
    generator = random.Random(seed)
    amplitude = rms * math.sqrt(3.0)
    return [generator.uniform(-amplitude, amplitude) for _ in range(round(seconds * rate))]


def frames(samples: list[float], size: int = FRAME) -> list[list[float]]:
    return [samples[start:start + size] for start in range(0, len(samples), size)]


def write_pcm16(path: Path, values: list[int], *, rate: int = RATE, channels: int = 1, width: int = 2) -> Path:
    with wave.open(str(path), "wb") as stream:
        stream.setnchannels(channels)
        stream.setsampwidth(width)
        stream.setframerate(rate)
        if width == 2:
            stream.writeframes(struct.pack(f"<{len(values)}h", *values))
        else:
            stream.writeframes(bytes(values))
    return path


def to_pcm16(samples: list[float]) -> list[int]:
    return [round(max(-1.0, min(1.0, value)) * 32767) for value in samples]


class RustParityTests(unittest.TestCase):
    """Ports of src-tauri/src/audio/{dsp,vad,wav}.rs behavior and tests."""

    def test_f32_and_duration_helpers(self) -> None:
        self.assertEqual(f32(0.1), struct.unpack("<f", struct.pack("<f", 0.1))[0])
        self.assertEqual(f32(1e40), math.inf)
        self.assertEqual(f32(-1e40), -math.inf)
        self.assertEqual(wdr.duration_to_samples(20, 16_000), 320)
        self.assertEqual(wdr.duration_to_samples(20, 44_100), 882)
        self.assertEqual(wdr.duration_to_samples(10, 22_050), 220)
        self.assertEqual(wdr.samples_to_duration_ms(1_600, 16_000), 100.0)
        self.assertEqual(wdr.samples_to_duration_ns(1, 3), 333_333_333)
        self.assertEqual(wdr.samples_to_duration_ns(5, 0), 0)

    def test_meter_clamps_and_ignores_non_finite_samples(self) -> None:
        self.assertEqual(wdr.meter([]), (0.0, 0.0))
        self.assertEqual(wdr.meter([2.0, -3.0, math.nan, math.inf]), (f32(math.sqrt(0.5)), 1.0))
        self.assertEqual(wdr.meter([-0.25, 0.25]), (0.25, 0.25))

    def test_noise_floor_uses_only_vad_silent_frames(self) -> None:
        samples = [0.002] * 480 + [0.008] * 480 + [0.2] * 24_000
        self.assertLess(abs(wdr.silent_noise_floor(samples, 24_000) - 0.008), 1e-6)
        self.assertIsNone(wdr.silent_noise_floor([0.2] * 24_000, 24_000))
        dense = [0.02] * 2_400
        before = list(dense)
        self.assertIsNone(wdr.suppress_stationary_noise(dense, 24_000, "high"))
        self.assertEqual(dense, before)
        # The floor never drops below 0.0005, and "off" leaves samples untouched.
        self.assertEqual(wdr.silent_noise_floor([0.0] * 960, 24_000), f32(0.0005))
        quiet = [0.001] * 960
        self.assertIsNone(wdr.suppress_stationary_noise(quiet, 24_000, "off"))
        self.assertEqual(quiet, [0.001] * 960)
        with self.assertRaises(ValueError):
            wdr.suppress_stationary_noise(quiet, 24_000, "extreme")

    def test_a_frame_at_the_raw_voice_floor_stays_voiced_after_enhancement(self) -> None:
        # The default AudioEnhancementConfig (Medium, gain 1.0, automatic gain),
        # the configuration profile "normal" reproduces.
        processed = f32(0.002)
        minimum_gain = f32(f32(1.0 * 0.5) * f32(0.2))
        floor = f32(f32(2.0 * processed) / minimum_gain)

        def rust_tone(seconds: float, rms: float) -> list[float]:
            count = int(f32(f32(seconds) * f32(float(RATE))))
            values = []
            for i in range(count):
                phase = f32(f32(f32(f32(float(i)) * 2.0) * PI32) * 300.0)
                phase = f32(phase / f32(float(RATE)))
                values.append(f32(f32(f32(math.sin(phase)) * f32(rms)) * f32(math.sqrt(2.0))))
            return values

        samples = rust_tone(1.0, 0.6) + rust_tone(0.5, 0.009)
        start = len(samples)
        samples += rust_tone(0.2, min(floor, 0.6))
        end = len(samples)
        samples += rust_tone(0.5, 0.009)
        self.assertEqual(end - start, 3_200)
        result = wdr.process_samples(samples, RATE, profile="normal")
        for frame in frames(result["samples"][start:end]):
            self.assertGreaterEqual(wdr.meter(frame)[0], processed)

    def test_high_pass_rejects_dc_and_sanitizes_non_finite_input(self) -> None:
        dt = f32(1.0 / f32(float(RATE)))
        rc = f32(1.0 / f32(f32(2.0 * PI32) * f32(70.0)))
        alpha = f32(rc / f32(rc + dt))
        samples = [0.5] * RATE
        total = wdr.sanitize_and_high_pass(samples, RATE)
        self.assertEqual(samples[0], f32(alpha * 0.5))
        self.assertLess(abs(samples[-1]), 5e-6)
        self.assertLess(wdr.meter(samples[RATE // 2:])[0], 5e-6)
        expected_total = 0.0
        for value in samples:
            expected_total += value * value
        self.assertEqual(total, expected_total)
        dirty = [math.nan, math.inf, -math.inf, 0.25]
        wdr.sanitize_and_high_pass(dirty, RATE)
        self.assertEqual(dirty, [0.0, 0.0, 0.0, f32(alpha * 0.25)])

    def test_automatic_gain_and_soft_limit_match_the_rust_curves(self) -> None:
        self.assertEqual(wdr.automatic_gain(f32(0.0001)), 1.0)
        self.assertEqual(wdr.automatic_gain(0.05), 2.0)
        self.assertEqual(wdr.automatic_gain(0.001), 4.0)
        self.assertEqual(wdr.automatic_gain(1.0), 0.5)
        knee, width = f32(0.95), f32(0.05)
        self.assertEqual(wdr.soft_limit(0.5), 0.5)
        self.assertEqual(wdr.soft_limit(knee), knee)
        self.assertEqual(wdr.soft_limit(-knee), -knee)
        for value in (1.0, 1.2, 3.0):
            expected = f32(knee + f32(width * f32(math.tanh(f32(f32(value - knee) / width)))))
            self.assertAlmostEqual(wdr.soft_limit(value), expected, places=6)
            self.assertEqual(wdr.soft_limit(-value), -wdr.soft_limit(value))
        self.assertTrue(0.95 < wdr.soft_limit(10.0) <= 1.0)
        grid = [i / 100 for i in range(-300, 301)]
        limited = [wdr.soft_limit(value) for value in grid]
        self.assertEqual(limited, sorted(limited))
        self.assertTrue(math.isnan(wdr.soft_limit(math.nan)))

    def test_energy_vad_minimum_voice_duration_80_vs_100_ms(self) -> None:
        short = silence(0.1) + tone(0.08, 300.0, 0.05) + silence(0.1)
        analysis = wdr.EnergyVad().analyze_with_meter(short, RATE)
        self.assertEqual((analysis.contains_voice, analysis.voiced_ms, analysis.trailing_silence_ms), (False, 80.0, 100.0))
        self.assertTrue(wdr.EnergyVad(minimum_voice_duration_ms=80).analyze_with_meter(short, RATE).contains_voice)
        exact = silence(0.1) + tone(0.1, 300.0, 0.05) + silence(0.1)
        analysis = wdr.EnergyVad().analyze_with_meter(exact, RATE)
        self.assertEqual((analysis.contains_voice, analysis.voiced_ms), (True, 100.0))
        self.assertEqual(wdr.EnergyVad().analyze_with_meter([], RATE).as_tuple(), (False, 0.0, 0.0, 0.0, 0.0))

    def test_channel_mixing_and_resampler_band_limits(self) -> None:
        mixed = wdr.interleaved_to_mono([0.25, 0.75, 1.0, 0.0, 0.5], 2)
        self.assertEqual(mixed, [0.5, 0.5])
        self.assertEqual(wdr.interleaved_to_mono([0.1, 0.2], 0), [])
        self.assertEqual(wdr.resample_linear([0.1, 0.2], 16_000, 16_000), [0.1, 0.2])
        self.assertEqual(wdr.resample_linear([], 48_000, 16_000), [])

        def amplitude(frequency: float) -> float:
            signal = [f32(math.sin(2.0 * math.pi * frequency * i / 48_000)) * 0.5 for i in range(48_000)]
            output = wdr.resample_linear(signal, 48_000, 16_000)
            self.assertEqual(len(output), 16_000)
            return wdr.meter(output[1_000:])[0]

        speech = amplitude(1_000.0)
        self.assertTrue(0.34 < speech < 0.36, speech)
        self.assertLess(amplitude(14_000.0), speech * 0.01)


class Pcm16Tests(unittest.TestCase):
    def test_reads_back_what_it_writes_and_rejects_altered_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            path = root / "roundtrip.wav"
            written = [0.0, 0.5, -0.5, 1.0, -1.0]
            wdr.write_pcm16_wav(path, written, 16_000)
            data = path.read_bytes()
            self.assertEqual(len(data), 44 + 2 * len(written))
            read, rate = wdr.read_pcm16_wav(path)
            self.assertEqual(rate, 16_000)
            self.assertEqual(len(read), len(written))
            for value, expected in zip(read, written):
                self.assertLess(abs(value - expected), 1e-4)
            self.assertEqual(read[1], f32(16_384 / 32_767))
            with wave.open(str(path), "rb") as stream:
                self.assertEqual((stream.getnchannels(), stream.getsampwidth(), stream.getframerate()), (1, 2, 16_000))
            stereo, no_rate = bytearray(data), bytearray(data)
            stereo[22] = 2
            no_rate[24:28] = b"\0\0\0\0"
            for name, altered in (("truncated", data[:-2]), ("odd", data + b"\0"), ("stereo", bytes(stereo)),
                                  ("no_rate", bytes(no_rate)), ("header", data[:20])):
                with self.subTest(name=name):
                    target = root / f"{name}.wav"
                    target.write_bytes(altered)
                    with self.assertRaises(ValueError):
                        wdr.read_pcm16_wav(target)

    def test_quantization_rounds_half_away_from_zero_like_f32_round(self) -> None:
        self.assertEqual(wdr.pcm16_values([0.5, -0.5, 1.0, -1.0, 2.0, -2.0, math.nan, math.inf]),
                         [16_384, -16_384, 32_767, -32_767, 32_767, -32_767, 0, 0])
        self.assertEqual((wdr._round_half_away(2.5), wdr._round_half_away(-2.5), wdr._round_half_away(0.49999997)), (3, -3, 0))
        scale = f32(32_767.0)
        found = 0
        for even in range(0, 400, 2):
            sample = f32((even + 0.5) / 32_767)
            if f32(sample * scale) == even + 0.5:
                # Python's round() would pick the even neighbor here; Rust rounds away from zero.
                self.assertEqual(round(even + 0.5), even)
                self.assertEqual(wdr.pcm16_values([sample, -sample]), [even + 1, -(even + 1)])
                found += 1
        self.assertGreater(found, 0)

    def test_general_wav_loader_mixes_channels_and_widths(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            stereo = write_pcm16(root / "stereo.wav", [16_384, 0, -32_767, 32_767], channels=2, rate=24_000)
            samples, rate = wdr.load_wav_mono(stereo)
            self.assertEqual(rate, 24_000)
            self.assertEqual(samples, [f32(16_384 / 32_767) / 2, 0.0])
            unsigned = write_pcm16(root / "u8.wav", [192, 64, 128], width=1)
            self.assertEqual(wdr.load_wav_mono(unsigned)[0], [0.5, -0.5, 0.0])
            broken = root / "broken.wav"
            broken.write_bytes(b"RIFF....")
            with self.assertRaises(ValueError):
                wdr.load_wav_mono(broken)


class ModuleATests(unittest.TestCase):
    def test_percentile_floor_and_snr_capped_gain(self) -> None:
        self.assertEqual(wdr.percentile_noise_floor([], RATE), f32(0.0002))
        self.assertEqual(wdr.percentile_noise_floor([0.0] * 3_200, RATE), f32(0.0002))
        levels = [0.001 * (i + 1) for i in range(20)]
        samples = [value for level in levels for value in [level] * FRAME]
        # levels[((20 - 1) * 15) // 100] = levels[2]
        self.assertAlmostEqual(wdr.percentile_noise_floor(samples, RATE), 0.003, places=7)
        self.assertAlmostEqual(wdr.snr_capped_gain(0.01, 0.0002), 8.0, places=5)
        self.assertAlmostEqual(wdr.snr_capped_gain(0.001, 0.0002), 14.0, places=5)
        self.assertAlmostEqual(wdr.snr_capped_gain(0.01, 0.001), 2.8, places=5)
        self.assertEqual(wdr.snr_capped_gain(0.00005, 0.0002), 1.0)
        self.assertEqual(wdr.snr_capped_gain(1.0, 0.0002), 0.5)
        # Speech-level "noise" removes the boost (unity gain) rather than crushing the speech.
        self.assertEqual(wdr.snr_capped_gain(0.02, 0.1), 1.0)
        self.assertEqual(wdr.snr_capped_gain(0.3, 0.3), 0.5)

    def test_continuous_loud_speech_is_not_crushed_by_the_noise_cap(self) -> None:
        # A 0.3 RMS tone with no silence: its percentile "noise floor" is the speech itself.
        loud = wdr.golden_inputs()["loud_tone_300hz"]
        for profile in ("quiet_whisper", "ablation_a_agc"):
            with self.subTest(profile=profile):
                result = wdr.process_samples(loud, RATE, profile=profile)
                self.assertTrue(result["vad_passed"])
                self.assertEqual(result["applied_agc_gain"], 0.5)
                self.assertGreaterEqual(result["output_rms"], 0.10)

    def test_quiet_tone_with_pauses_gets_more_gain_than_the_app_maximum(self) -> None:
        quiet_rms = 10 ** (-28 / 20) / math.sqrt(2.0)
        samples = silence(0.3) + tone(0.4, 300.0, quiet_rms) + silence(0.3)
        module_a = wdr.process_samples(samples, RATE, profile="ablation_a_agc")
        normal = wdr.process_samples(samples, RATE, profile="normal")
        self.assertEqual(normal["applied_agc_gain"], 4.0)
        self.assertEqual(module_a["estimated_noise_floor"], f32(0.0002))
        self.assertGreater(module_a["applied_agc_gain"], 4.0)
        self.assertLessEqual(module_a["applied_agc_gain"], 16.0)
        self.assertLessEqual(module_a["estimated_noise_floor"] * module_a["applied_agc_gain"], 0.0028 + 1e-6)
        self.assertGreater(module_a["output_rms"], normal["output_rms"])
        self.assertTrue(module_a["vad_passed"] and normal["vad_passed"])

    def test_snr_cap_bounds_the_boosted_noise_floor(self) -> None:
        background = noise(1.0, 0.001, seed=3)
        samples = list(background)
        start = round(0.3 * RATE)
        for index, value in enumerate(tone(0.4, 300.0, 0.01)):
            samples[start + index] += value
        result = wdr.process_samples(samples, RATE, profile="ablation_a_agc")
        floor, gain = result["estimated_noise_floor"], result["applied_agc_gain"]
        self.assertGreater(floor, 0.0005)
        self.assertLess(gain, 16.0)
        self.assertLessEqual(floor * gain, 0.0045 * (1 + 1e-6))
        self.assertAlmostEqual(floor * gain, 0.0028, places=6)

    def test_stationary_room_noise_stays_rejected(self) -> None:
        room = noise(1.0, 0.002, seed=11)
        for profile in ("ablation_a_agc", "normal", "quiet_whisper"):
            with self.subTest(profile=profile):
                result = wdr.process_samples(room, RATE, profile=profile)
                self.assertFalse(result["vad_passed"])
        module_a = wdr.process_samples(room, RATE, profile="ablation_a_agc")
        self.assertLessEqual(module_a["estimated_noise_floor"] * module_a["applied_agc_gain"], 0.0045 * (1 + 1e-6))
        self.assertLess(module_a["output_rms"], 0.0045)


class ModuleBTests(unittest.TestCase):
    def test_mains_hum_is_rejected_by_its_low_hf_ratio(self) -> None:
        hum = tone(0.5, 60.0, 0.003)
        emphasized = [value - 0.97 * previous for value, previous in zip(hum, [0.0, *hum[:-1]])]
        frame = slice(5 * FRAME, 6 * FRAME)
        hf_rms = math.sqrt(sum(value * value for value in emphasized[frame]) / FRAME)
        self.assertLess(hf_rms / wdr.meter(hum[frame])[0], 0.05)
        analysis, _ = wdr.DualFeatureVad().analyze_with_meter(hum, RATE)
        self.assertEqual((analysis.contains_voice, analysis.voiced_ms), (False, 0.0))
        quieter = wdr.process_samples(tone(0.5, 60.0, 0.001), RATE, profile="ablation_b_vad")
        self.assertFalse(quieter["vad_passed"])

    def test_broadband_whisper_burst_passes_with_hangover(self) -> None:
        burst = silence(0.2) + noise(0.06, 0.003, seed=5) + silence(0.3)
        analysis, floor = wdr.DualFeatureVad().analyze_with_meter(burst, RATE)
        self.assertEqual(floor, f32(0.0002))
        # Three raw-active frames, then six hangover frames.
        self.assertTrue(analysis.contains_voice)
        self.assertAlmostEqual(analysis.voiced_ms, 180.0)
        self.assertAlmostEqual(analysis.trailing_silence_ms, 180.0)
        energy = wdr.EnergyVad().analyze_with_meter(burst, RATE)
        self.assertEqual((energy.contains_voice, energy.voiced_ms), (False, 0.0))

    def test_single_frame_spike_is_rejected_but_two_frames_start_a_hangover(self) -> None:
        spike = silence(0.2) + tone(0.02, 300.0, 0.05) + silence(0.3)
        analysis, _ = wdr.DualFeatureVad().analyze_with_meter(spike, RATE)
        self.assertEqual(analysis.contains_voice, False)
        self.assertAlmostEqual(analysis.voiced_ms, 20.0)
        double = silence(0.2) + tone(0.04, 300.0, 0.05) + silence(0.3)
        analysis, _ = wdr.DualFeatureVad().analyze_with_meter(double, RATE)
        self.assertTrue(analysis.contains_voice)
        # Two raw-active frames, six hangover frames, then nine trailing silent frames.
        self.assertAlmostEqual(analysis.voiced_ms, 160.0)
        self.assertAlmostEqual(analysis.trailing_silence_ms, 180.0)
        self.assertFalse(wdr.EnergyVad().analyze_with_meter(double, RATE).contains_voice)

    def test_quiet_profiles_pass_a_burst_the_app_vad_drops(self) -> None:
        burst = wdr.golden_inputs()["hf_whisper_burst"]
        self.assertFalse(wdr.process_samples(burst, RATE, profile="normal")["vad_passed"])
        for profile in ("ablation_b_vad", "quiet_whisper", "quiet_whisper_tilt_lowboost", "quiet_whisper_preemph"):
            with self.subTest(profile=profile):
                result = wdr.process_samples(burst, RATE, profile=profile)
                self.assertTrue(result["vad_passed"])
                self.assertIn("vad_noise_floor", result)


V2_PROFILES = ("quiet_whisper_v2", "quiet_whisper_v2_gated")


class QuietWhisperV2Tests(unittest.TestCase):
    """Sections A1-A3 of docs/tasks/issue-131-quiet-whisper-v2.md."""

    def test_floor_is_the_quietest_five_frame_mean_power(self) -> None:
        def floor(levels: list[float], extra: int = 0) -> float:
            samples = [value for level in levels for value in [level] * FRAME]
            return wdr.minimum_statistics_floor(samples + [0.0] * extra, RATE)

        # One 20 ms dip is averaged with its neighbors instead of setting the floor.
        self.assertAlmostEqual(floor([0.01] * 6 + [0.001] + [0.01] * 6),
                               math.sqrt((4 * 0.01 ** 2 + 0.001 ** 2) / 5), places=7)
        self.assertAlmostEqual(floor([0.02] * 4 + [0.001] * 5 + [0.02] * 4), 0.001, places=7)
        # Leading digital silence is dropped, and so is a dropout with the frames it cuts into;
        # digital silence that is a fifth of the rest is the real background.
        self.assertAlmostEqual(floor([0.0] * 10 + [0.01] * 6), 0.01, places=7)
        self.assertAlmostEqual(floor([0.01] * 8 + [0.004, 0.0, 0.0, 0.003] + [0.01] * 8), 0.01, places=7)
        self.assertEqual(floor([0.01] * 6 + [0.0] * 5), f32(1e-5))
        # Fewer than five frames use all of them; an incomplete last frame is ignored.
        self.assertAlmostEqual(floor([0.01, 0.02], extra=FRAME - 1), math.sqrt(0.00025), places=7)
        # Without a complete frame the whole input is one frame.
        self.assertAlmostEqual(wdr.minimum_statistics_floor([0.01] * 100, RATE), 0.01, places=7)
        for samples in ([], [0.0] * RATE):
            self.assertEqual(wdr.minimum_statistics_floor(samples, RATE), f32(1e-5))

    def test_gain_is_limited_by_the_output_peak(self) -> None:
        self.assertEqual(wdr.peak_limited_gain(f32(0.0001), 0.0002), 1.0)
        self.assertEqual(wdr.peak_limited_gain(0.001, 0.01), 16.0)
        self.assertEqual(wdr.peak_limited_gain(0.5, 0.9), 0.5)
        self.assertAlmostEqual(wdr.peak_limited_gain(0.01, 0.25), 3.6, places=6)
        # Below the 0.5 minimum when the peak requires it, and with manual gain included.
        self.assertAlmostEqual(wdr.peak_limited_gain(0.5, 1.9), 0.9 / 1.9, places=6)
        self.assertAlmostEqual(4.0 * wdr.peak_limited_gain(0.01, 0.1, manual_gain=4.0) * 0.1, 0.9, places=6)

    def test_tight_recording_keeps_its_gain(self) -> None:
        tight = wdr.golden_inputs(2)["tight_recording"]
        self.assertLess(wdr.process_samples(tight, RATE, profile="quiet_whisper")["applied_agc_gain"], 1.1)
        for profile in V2_PROFILES:
            with self.subTest(profile=profile):
                result = wdr.process_samples(tight, RATE, profile=profile)
                self.assertGreater(result["applied_agc_gain"], 5.0)
                self.assertAlmostEqual(result["output_rms"], 0.08, places=5)
                self.assertTrue(result["vad_passed"])

    def test_output_peak_stays_below_the_limiter(self) -> None:
        inputs = {**wdr.golden_inputs(2), "full_scale": noise(0.3, 0.57, seed=21),
                  "square": ([1.0] * 200 + [-1.0] * 200) * 8}
        for name, samples in inputs.items():
            for profile in V2_PROFILES:
                with self.subTest(name=name, profile=profile):
                    result = wdr.process_samples(samples, RATE, profile=profile)
                    self.assertLessEqual(result["output_peak"], 0.9 + 1e-6)
        click = wdr.process_samples(inputs["whisper_with_click"], RATE, profile="quiet_whisper_v2")
        self.assertAlmostEqual(click["output_peak"], 0.9, places=6)

    def test_stationary_sounds_are_rejected(self) -> None:
        cases = {"digital_silence": silence(1.0)}
        for level in (0.0005, 0.0028, 0.01):
            cases[f"noise_{level}"] = noise(1.0, level, seed=11)
            cases[f"late_noise_{level}"] = silence(0.2) + noise(1.0, level, seed=12)
            for frequency in (50.0, 60.0, 120.0):
                cases[f"hum_{frequency}_{level}"] = tone(1.0, frequency, level)
        for name, samples in cases.items():
            for profile in V2_PROFILES:
                with self.subTest(name=name, profile=profile):
                    result = wdr.process_samples(samples, RATE, profile=profile)
                    self.assertEqual((result["vad_passed"], result["voiced_ms"]), (False, 0.0))

    def test_noise_after_speech_does_not_hold_the_endpoint(self) -> None:
        samples = wdr.golden_inputs(2)["speech_over_white_noise"]
        for profile in V2_PROFILES:
            with self.subTest(profile=profile):
                result = wdr.process_samples(samples, RATE, profile=profile)
                # 200 ms of speech plus the six-frame hangover, then released.
                self.assertEqual((result["vad_passed"], result["voiced_ms"], result["trailing_silence_ms"]),
                                 (True, 320.0, 80.0))
                decisions = wdr.DualFeatureVadV2().frame_decisions(result["samples"], RATE)
                self.assertEqual(decisions[-4:], [(False, False)] * 4)
        # A soft tail holds the endpoint without counting as voice.
        tail = [0.0005] * (10 * FRAME) + [0.1] * (3 * FRAME) + [0.0005] * (8 * FRAME) + [0.002] * (2 * FRAME)
        self.assertEqual(wdr.DualFeatureVadV2().frame_decisions(tail, RATE)[-3:],
                         [(False, False), (False, True), (False, True)])
        self.assertEqual(wdr.DualFeatureVadV2().frame_decisions([], RATE), [])


class ProfileTests(unittest.TestCase):
    def test_profile_registry_and_result_shape(self) -> None:
        self.assertEqual(list(wdr.PROFILES), ["normal", "ablation_a_agc", "ablation_b_vad", "quiet_whisper",
                                              "quiet_whisper_tilt_lowboost", "quiet_whisper_preemph",
                                              "quiet_whisper_v2", "quiet_whisper_v2_gated"])
        samples = silence(0.1) + tone(0.2, 300.0, 0.05) + silence(0.1)
        for profile in wdr.PROFILES:
            with self.subTest(profile=profile):
                result = wdr.process_samples(samples, RATE, profile=profile)
                self.assertTrue({"samples", "sample_rate", "profile", "vad_passed", "voiced_ms", "trailing_silence_ms",
                                 "input_rms", "output_rms", "output_peak", "estimated_noise_floor", "applied_agc_gain",
                                 "dsp_ms"} <= set(result))
                self.assertEqual((result["profile"], result["sample_rate"], len(result["samples"])), (profile, RATE, len(samples)))
                self.assertTrue(result["vad_passed"])
                self.assertTrue(all(abs(value) <= 1.0 for value in result["samples"]))
                empty = wdr.process_samples([], RATE, profile=profile)
                self.assertEqual((empty["samples"], empty["vad_passed"], empty["voiced_ms"]), ([], False, 0.0))
        with self.assertRaisesRegex(ValueError, "unknown profile"):
            wdr.process_samples(samples, RATE, profile="loud")

    def test_module_c_filters(self) -> None:
        dc = [0.1] * 4_000
        wdr.low_shelf_warmth(dc, RATE)
        self.assertAlmostEqual(dc[0], 0.1 + 0.5 * 0.1 * (1 - math.exp(-2 * math.pi * 500 / RATE)), places=7)
        self.assertAlmostEqual(dc[-1], 0.15, places=6)
        impulse = [0.5, 0.0, 0.0]
        wdr.high_frequency_emphasis(impulse)
        self.assertEqual(impulse, [0.5, -f32(f32(0.35) * 0.5), 0.0])
        step = [1.0, 1.0, 1.0]
        wdr.high_frequency_emphasis(step)
        self.assertEqual(step, [1.0, f32(1.0 - f32(0.35)), f32(1.0 - f32(0.35))])

    def test_tilt_profiles_change_audio_and_keep_the_larger_noise_floor(self) -> None:
        samples = wdr.golden_inputs()["multi_segment"]
        base = wdr.process_samples(samples, RATE, profile="quiet_whisper")
        for profile in ("quiet_whisper_tilt_lowboost", "quiet_whisper_preemph"):
            with self.subTest(profile=profile):
                tilted = wdr.process_samples(samples, RATE, profile=profile)
                self.assertNotEqual(tilted["samples"], base["samples"])
                self.assertGreaterEqual(tilted["estimated_noise_floor"], base["estimated_noise_floor"])
                self.assertLessEqual(tilted["estimated_noise_floor"] * tilted["applied_agc_gain"], 0.0045 * (1 + 1e-6))
                self.assertTrue(tilted["vad_passed"])

    def test_plain_float_path_agrees_on_vad_decisions(self) -> None:
        inputs = wdr.golden_inputs()
        for name in ("digital_silence", "loud_tone_300hz", "hf_whisper_burst", "multi_segment"):
            for profile in ("normal", "quiet_whisper", "quiet_whisper_v2", "quiet_whisper_v2_gated"):
                with self.subTest(name=name, profile=profile):
                    exact = wdr.process_samples(inputs[name], RATE, profile=profile)
                    approximate = wdr.process_samples(inputs[name], RATE, profile=profile, exact_f32=False)
                    self.assertEqual(approximate["vad_passed"], exact["vad_passed"])


class FileAndGoldenTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.golden = wdr.export_golden_vectors()

    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        mono = to_pcm16(silence(0.1, 24_000) + tone(0.2, 300.0, 0.05, 24_000) + silence(0.1, 24_000))
        self.source = write_pcm16(self.root / "stereo.wav", [value for sample in mono for value in (sample, sample)],
                                  rate=24_000, channels=2)

    def test_process_wav_file_resamples_writes_and_stays_compact(self) -> None:
        output = self.root / "processed.wav"
        result = wdr.process_wav_file(self.source, output, profile="quiet_whisper", target_sample_rate=16_000)
        self.assertNotIn("samples", result)
        self.assertEqual((result["sample_rate"], result["source_sample_rate"], result["sample_count"]), (16_000, 24_000, 6_400))
        self.assertEqual(result["output_path"], str(output))
        self.assertTrue(result["vad_passed"])
        json.dumps(result)
        samples, rate = wdr.read_pcm16_wav(output)
        self.assertEqual((rate, len(samples)), (16_000, 6_400))
        unchanged = wdr.process_wav_file(self.source)
        self.assertNotIn("output_path", unchanged)
        self.assertEqual((unchanged["sample_rate"], unchanged["sample_count"]), (24_000, 9_600))
        with self.assertRaises(ValueError):
            wdr.process_wav_file(self.source, profile="loud")
        broken = self.root / "broken.wav"
        broken.write_bytes(b"not a wav")
        with self.assertRaises(ValueError):
            wdr.process_wav_file(broken)

    def test_golden_vectors_are_deterministic_and_self_consistent(self) -> None:
        data = self.golden
        self.assertEqual(data["schema"], "whisper-dsp-golden/1")
        self.assertEqual(data["profiles"], ["normal", "quiet_whisper"])
        self.assertEqual([vector["name"] for vector in data["vectors"]], list(wdr.golden_inputs()))
        self.assertEqual(wdr.export_golden_vectors(), data)
        decisions = {}
        for vector in data["vectors"]:
            self.assertEqual(len(vector["input"]), vector["sample_count"])
            self.assertEqual(hashlib.sha256(wdr.pcm16_bytes([f32(v) for v in vector["input"]])).hexdigest(),
                             vector["input_pcm16_sha256"])
            for profile, output in vector["outputs"].items():
                self.assertEqual(len(output["samples"]), vector["sample_count"])
                digest = hashlib.sha256(wdr.pcm16_bytes([f32(v) for v in output["samples"]])).hexdigest()
                self.assertEqual(digest, output["pcm16_sha256"])
                decisions[(vector["name"], profile)] = output["metrics"]["vad_passed"]
        for key, expected in ((("digital_silence", "normal"), False), (("hum_60hz", "normal"), False),
                              (("loud_tone_300hz", "normal"), True), (("quiet_tone_minus28db", "normal"), True),
                              (("hf_whisper_burst", "normal"), False), (("multi_segment", "normal"), True),
                              (("digital_silence", "quiet_whisper"), False), (("hf_whisper_burst", "quiet_whisper"), True),
                              (("multi_segment", "quiet_whisper"), True)):
            self.assertEqual(decisions[key], expected, key)

    def test_committed_golden_files_are_reproduced(self) -> None:
        v2 = wdr.export_golden_vectors(version=2)
        self.assertEqual((v2["schema"], v2["profiles"]), ("whisper-dsp-golden/2", ["normal", *V2_PROFILES]))
        self.assertEqual([vector["name"] for vector in v2["vectors"]], list(wdr.golden_inputs(2)))
        for name, data in (("whisper_dsp_golden_v1.json", self.golden), ("whisper_dsp_golden_v2.json", v2)):
            with self.subTest(name=name):
                # Not assertEqual: its diff of megabytes of samples would never finish.
                committed = json.loads((_GOLDEN_DIR / name).read_text(encoding="utf-8"))
                self.assertTrue(committed == data, f"{name} differs from the generator")
        path = self.root / "v2.json"
        self.assertEqual(wdr.main(["--export-golden-vectors", str(path), "--golden-version", "2"]), 0)
        self.assertTrue(json.loads(path.read_text(encoding="utf-8")) == v2)
        with self.assertRaises(ValueError):
            wdr.export_golden_vectors(version=3)

    def test_golden_file_and_cli_never_overwrite(self) -> None:
        path = self.root / "golden.json"
        self.assertEqual(wdr.export_golden_vectors(path), self.golden)
        self.assertEqual(json.loads(path.read_text(encoding="utf-8")), self.golden)
        with self.assertRaises(FileExistsError):
            wdr.export_golden_vectors(path)
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            self.assertEqual(wdr.main(["--export-golden-vectors", str(path)]), 2)
        self.assertIn("error", stderr.getvalue())

        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            self.assertEqual(wdr.main(["--input", str(self.source), "--profile", "quiet_whisper", "--json",
                                       "--target-sample-rate", "16000"]), 0)
        report = json.loads(stdout.getvalue())
        self.assertEqual((report["profile"], report["sample_rate"]), ("quiet_whisper", 16_000))
        self.assertNotIn("samples", report)
        output = self.root / "cli.wav"
        with contextlib.redirect_stdout(io.StringIO()):
            self.assertEqual(wdr.main(["--input", str(self.source), "--output", str(output)]), 0)
        saved = output.read_bytes()
        with contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(wdr.main(["--input", str(self.source), "--output", str(output)]), 2)
        self.assertEqual(output.read_bytes(), saved)
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            wdr.main([])


if __name__ == "__main__":
    unittest.main()
