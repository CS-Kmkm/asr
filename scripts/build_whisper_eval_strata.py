#!/usr/bin/env python3
"""Build local Phase 4 acoustic strata manifests: quiet voiced speech and non-speech guards.

quiet_clean / quiet_noisy attenuate every item of an existing asr-bench-manifest/1
(optionally adding seeded stationary room noise); nonspeech synthesizes speech-free
clips whose correct transcript is empty. Outputs are derived audio under bench_data/
and are never committed or redistributed. The script uses only the standard library,
so each waveform is reproducible from the input manifest, options and seed.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import random
import re
import shutil
import struct
import sys
import tempfile
import wave
from pathlib import Path
from typing import Any


MANIFEST_SCHEMA = "asr-bench-manifest/1"
CREATED_BY = "scripts/build_whisper_eval_strata.py"
DEFAULT_CACHE = Path(__file__).resolve().parents[1] / "bench_data"
DEFAULT_SEED = 20261103
DEFAULT_ATTENUATION_DB = -24.0
DEFAULT_NOISE_RMS = 0.0012
DEFAULT_NONSPEECH_COUNT = 30
SAMPLE_RATE = 16000
PCM_SCALE = 32768.0
MODES = ("quiet_clean", "quiet_noisy", "nonspeech")
NONSPEECH_SUB_STRATA = ("digital_silence", "stationary_hum", "unvoiced_breath_burst")
NONSPEECH_DURATION_S = (2.5, 6.0)
# Sampled inside [0.0008, 0.003] with a margin so PCM16 rounding stays in range.
HUM_RMS_RANGE = (0.00081, 0.00297)
BURST_RMS_RANGE = (0.004, 0.025)
BURST_DURATION_S = (0.15, 0.45)
BURST_BAND_HZ = (400.0, 4000.0)
PINK_WARMUP = 4096
FILTER_WARMUP = 256
# Relative amplitudes of the unit-RMS hum and broadband components of room tone.
HUM_WEIGHT = 0.5
PINK_WEIGHT = 1.0


class StrataError(RuntimeError):
    """Raised for an invalid input, option, or output failure."""


def safe_name(value: str) -> str:
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.-]*", value) or value.endswith("."):
        raise StrataError(f"unsafe name: {value!r}; use letters, digits, dots, underscores or hyphens")
    if value.split(".")[0].upper() in {"CON", "PRN", "AUX", "NUL", *(f"COM{i}" for i in range(10)), *(f"LPT{i}" for i in range(10))}:
        raise StrataError(f"reserved Windows filename: {value!r}")
    return value


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(block)
    return digest.hexdigest()


def seeded_rng(key: str) -> random.Random:
    """Per-item generator keyed by content, so results ignore processing order."""
    return random.Random(int.from_bytes(hashlib.sha256(key.encode("utf-8")).digest(), "big"))


def db_tag(db: float) -> str:
    """Encode an attenuation for IDs: -24.0 -> m24db, -24.5 -> m24p5db, 0.0 -> 0db."""
    magnitude = f"{abs(db):.6f}".rstrip("0").rstrip(".")
    if magnitude == "0":
        return "0db"
    return f"{'m' if db < 0 else 'p'}{magnitude.replace('.', 'p')}db"


# --------------------------------------------------------------------------- #
# PCM16 I/O and signal helpers
# --------------------------------------------------------------------------- #
def wav_frames(path: Path) -> int:
    """Return the frame count of a 16 kHz mono 16-bit PCM WAV, or fail."""
    try:
        with wave.open(str(path), "rb") as audio:
            layout = (audio.getnchannels(), audio.getsampwidth(), audio.getframerate(), audio.getcomptype())
            frames = audio.getnframes()
    except (OSError, EOFError, wave.Error) as exc:
        raise StrataError(f"cannot read WAV {path}: {exc}") from exc
    if layout != (1, 2, SAMPLE_RATE, "NONE"):
        raise StrataError(f"expected 16 kHz mono 16-bit PCM WAV: {path}")
    if frames <= 0:
        raise StrataError(f"empty WAV: {path}")
    return frames


def read_pcm16(path: Path) -> list[int]:
    frames = wav_frames(path)
    try:
        with wave.open(str(path), "rb") as audio:
            data = audio.readframes(frames)
    except (OSError, EOFError, wave.Error) as exc:
        raise StrataError(f"cannot read WAV {path}: {exc}") from exc
    if len(data) != frames * 2:
        raise StrataError(f"truncated WAV: {path}")
    return list(struct.unpack(f"<{frames}h", data))


def write_pcm16(path: Path, samples: list[int]) -> None:
    with wave.open(str(path), "wb") as output:
        output.setnchannels(1)
        output.setsampwidth(2)
        output.setframerate(SAMPLE_RATE)
        output.writeframes(struct.pack(f"<{len(samples)}h", *samples))


def normalized_rms(samples: list[int]) -> float:
    """RMS on the [-1.0, 1.0] scale: sqrt(mean((sample / 32768) ** 2))."""
    return math.sqrt(math.fsum((sample / PCM_SCALE) ** 2 for sample in samples) / len(samples))


def raw_rms(values: list[float]) -> float:
    return math.sqrt(math.fsum(value * value for value in values) / len(values)) if values else 0.0


def to_pcm16(values: list[float]) -> list[int]:
    return [max(-32768, min(32767, int(round(value)))) for value in values]


def pink_noise(count: int, rng: random.Random) -> list[float]:
    """Paul Kellet's refined pink filter fed by seeded uniform white noise, DC removed."""
    b0 = b1 = b2 = b3 = b4 = b5 = b6 = 0.0
    result = []
    for index in range(PINK_WARMUP + count):
        white = rng.random() * 2.0 - 1.0
        b0 = 0.99886 * b0 + white * 0.0555179
        b1 = 0.99332 * b1 + white * 0.0750759
        b2 = 0.96900 * b2 + white * 0.1538520
        b3 = 0.86650 * b3 + white * 0.3104856
        b4 = 0.55000 * b4 + white * 0.5329522
        b5 = -0.7616 * b5 - white * 0.0168980
        pink = b0 + b1 + b2 + b3 + b4 + b5 + b6 + white * 0.5362
        b6 = white * 0.115926
        if index >= PINK_WARMUP:
            result.append(pink)
    mean = math.fsum(result) / count
    return [value - mean for value in result]


def room_noise(count: int, rng: random.Random, target_rms: float) -> list[float]:
    """Stationary room tone in PCM16 units: 60/120 Hz hum plus pink-like noise at target_rms (normalized)."""
    phase60 = rng.random() * 2.0 * math.pi
    phase120 = rng.random() * 2.0 * math.pi
    pink = pink_noise(count, rng)
    hum = [math.sin(2.0 * math.pi * 60.0 * n / SAMPLE_RATE + phase60)
           + 0.5 * math.sin(2.0 * math.pi * 120.0 * n / SAMPLE_RATE + phase120) for n in range(count)]
    hum_scale = HUM_WEIGHT / (raw_rms(hum) or 1.0)
    pink_scale = PINK_WEIGHT / (raw_rms(pink) or 1.0)
    mixed = [h * hum_scale + p * pink_scale for h, p in zip(hum, pink)]
    scale = target_rms * PCM_SCALE / (raw_rms(mixed) or 1.0)
    return [value * scale for value in mixed]


def biquad(values: list[float], kind: str, cutoff: float, q: float = 1.0 / math.sqrt(2.0)) -> list[float]:
    """RBJ audio-EQ-cookbook second-order low-pass or high-pass filter."""
    w0 = 2.0 * math.pi * cutoff / SAMPLE_RATE
    cos_w0 = math.cos(w0)
    alpha = math.sin(w0) / (2.0 * q)
    if kind == "lowpass":
        b0, b1 = (1.0 - cos_w0) / 2.0, 1.0 - cos_w0
    elif kind == "highpass":
        b0, b1 = (1.0 + cos_w0) / 2.0, -(1.0 + cos_w0)
    else:
        raise ValueError(f"unsupported filter kind: {kind}")
    a0, a1, a2 = 1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha
    b0, b1, b2, a1, a2 = b0 / a0, b1 / a0, b0 / a0, a1 / a0, a2 / a0
    x1 = x2 = y1 = y2 = 0.0
    result = []
    for x0 in values:
        y0 = b0 * x0 + b1 * x1 + b2 * x2 - a1 * y1 - a2 * y2
        result.append(y0)
        x1, x2, y1, y2 = x0, x1, y0, y1
    return result


def breath_bursts(count: int, rng: random.Random) -> tuple[list[float], list[dict[str, float]]]:
    """1-3 band-limited noise bursts with Hann envelopes: breath/mic-brush, no periodic source."""
    output = [0.0] * count
    bursts = 1 + min(2, int(rng.random() * 3))
    slot = count // bursts  # One burst per slot keeps bursts apart (slots exceed 800 ms).
    details = []
    for index in range(bursts):
        length = int(round((BURST_DURATION_S[0] + rng.random() * (BURST_DURATION_S[1] - BURST_DURATION_S[0])) * SAMPLE_RATE))
        level = BURST_RMS_RANGE[0] + rng.random() * (BURST_RMS_RANGE[1] - BURST_RMS_RANGE[0])
        start = index * slot + int(rng.random() * (slot - length + 1))
        white = [rng.random() * 2.0 - 1.0 for _ in range(FILTER_WARMUP + length)]
        band = biquad(biquad(white, "highpass", BURST_BAND_HZ[0]), "lowpass", BURST_BAND_HZ[1])[FILTER_WARMUP:]
        shaped = [value * (0.5 - 0.5 * math.cos(2.0 * math.pi * offset / (length - 1))) for offset, value in enumerate(band)]
        scale = level * PCM_SCALE / (raw_rms(shaped) or 1.0)
        for offset, value in enumerate(shaped):
            output[start + offset] += value * scale
        details.append({"start_s": start / SAMPLE_RATE, "duration_s": length / SAMPLE_RATE, "rms": level})
    return output, details


# --------------------------------------------------------------------------- #
# Input manifest
# --------------------------------------------------------------------------- #
def optional_str(item: dict[str, Any], field: str, default: str, context: str) -> str:
    value = item.get(field, default)
    if not isinstance(value, str):
        raise StrataError(f"invalid {field} in {context}")
    return value


def load_input_manifest(path: Path) -> tuple[dict[str, Any], list[tuple[dict[str, Any], Path]]]:
    """Validate an asr-bench-manifest/1 and every referenced 16 kHz mono PCM16 WAV."""
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise StrataError(f"cannot read manifest {path}: {exc}") from exc
    if not isinstance(data, dict) or data.get("schema") != MANIFEST_SCHEMA:
        raise StrataError(f"{path}: expected schema {MANIFEST_SCHEMA!r}")
    items = data.get("items")
    if not isinstance(items, list) or not items:
        raise StrataError(f"{path}: items must be a nonempty list")
    seen = set()
    result = []
    for index, item in enumerate(items):
        context = f"{path} items[{index}]"
        if not isinstance(item, dict):
            raise StrataError(f"each item must be an object: {context}")
        for field in ("id", "audio_path", "reference", "language", "source"):
            if not isinstance(item.get(field), str) or (field != "reference" and not item[field]):
                raise StrataError(f"item {field} must be a string (nonempty except reference): {context}")
        safe_name(item["id"])
        if item["id"] in seen:
            raise StrataError(f"duplicate item id: {item['id']}")
        seen.add(item["id"])
        relative = Path(item["audio_path"])
        if relative.is_absolute() or relative.drive or relative.root:
            raise StrataError(f"audio_path must be relative to the manifest: {context}")
        if relative.name != item["id"] + ".wav":
            raise StrataError(f"audio basename must be <id>.wav: {context}")
        if item.get("pool", "dev") not in {"dev", "holdout"}:
            raise StrataError(f"invalid pool in {context}")
        if item.get("speaker") is not None and not isinstance(item["speaker"], str):
            raise StrataError(f"invalid speaker in {context}")
        for field in ("split", "dataset_id", "revision", "locale", "item_id", "group", "license",
                      "source_audio_sha256", "provenance"):
            optional_str(item, field, "", context)
        audio = path.parent / relative
        wav_frames(audio)
        result.append((item, audio))
    return data, result


# --------------------------------------------------------------------------- #
# Strata generation
# --------------------------------------------------------------------------- #
def quiet_items(options: argparse.Namespace, out: str, staged: Path,
                loaded: tuple[dict[str, Any], list[tuple[dict[str, Any], Path]]]) -> tuple[list[dict[str, Any]], list[Any], dict[str, Any]]:
    data, entries = loaded
    input_name = data["name"] if isinstance(data.get("name"), str) and data["name"] else options.manifest.stem
    stratum = options.mode
    items = []
    for source, audio in entries:
        context = f"{options.manifest} item {source['id']}"
        samples = read_pcm16(audio)
        source_rms = normalized_rms(samples)
        input_hash = sha256_file(audio)
        language = source["language"]
        for db in options.attenuate_db:
            gain = 10.0 ** (db / 20.0)
            scaled = [sample * gain for sample in samples]
            if stratum == "quiet_noisy":
                rng = seeded_rng(f"{options.seed}:{source['id']}:quiet_noisy:{db}")
                noise = room_noise(len(samples), rng, options.noise_rms)
                scaled = [speech + room for speech, room in zip(scaled, noise)]
            output = to_pcm16(scaled)
            item_id = safe_name(f"{source['id']}-{stratum.replace('_', '-')}-{db_tag(db)}")
            target = staged / f"{item_id}.wav"
            write_pcm16(target, output)
            item = {
                "id": item_id,
                "audio_path": (Path("..") / "audio" / out / f"{item_id}.wav").as_posix(),
                "reference": source["reference"], "language": language, "duration": len(output) / SAMPLE_RATE,
                "source": source["source"], "split": optional_str(source, "split", "", context),
                "pool": source.get("pool", "dev"),
                "dataset_id": optional_str(source, "dataset_id", source["source"], context),
                "revision": optional_str(source, "revision", "", context),
                "locale": optional_str(source, "locale", language.lower().replace("-", "_"), context),
                "item_id": optional_str(source, "item_id", source["id"], context),
                "group": optional_str(source, "group", source["id"], context),
                "speaker": source.get("speaker"),
                "audio_sha256": sha256_file(target),
                "source_audio_sha256": optional_str(source, "source_audio_sha256", input_hash, context),
                "input_audio_sha256": input_hash,
                "provenance": f"derived://{stratum}/{input_name}/{source['id']}?attenuation_db={db}",
                "source_provenance": optional_str(source, "provenance", "", context),
                "license": optional_str(source, "license", "unknown", context),
                "stratum": stratum, "source_item_id": source["id"], "attenuation_db": db,
                "target_rms": normalized_rms(output), "source_rms": source_rms,
            }
            if stratum == "quiet_noisy":
                item.update(noise_rms=options.noise_rms, seed=options.seed)
            items.append(item)
    sources = data.get("sources")
    if not isinstance(sources, list) or not sources:
        sources = [{"source": name} for name in sorted({source["source"] for source, _ in entries})]
    selection = {
        "generator": CREATED_BY, "mode": stratum, "input_manifest": input_name,
        "input_manifest_sha256": sha256_file(options.manifest), "attenuation_db": list(options.attenuate_db),
        "sample_rate": SAMPLE_RATE,
    }
    if stratum == "quiet_noisy":
        selection.update(noise_rms=options.noise_rms, seed=options.seed,
                         noise="60/120 Hz hum + Kellet pink noise, per-item SHA256 seed")
    return items, sources, selection


def nonspeech_items(options: argparse.Namespace, out: str, staged: Path) -> tuple[list[dict[str, Any]], list[Any], dict[str, Any]]:
    items = []
    locale = options.language.lower().replace("-", "_")
    for index in range(options.count):
        sub_stratum = NONSPEECH_SUB_STRATA[index % len(NONSPEECH_SUB_STRATA)]
        rng = seeded_rng(f"{options.seed}:{index}:{sub_stratum}")
        low, high = NONSPEECH_DURATION_S
        frames = min(int(high * SAMPLE_RATE), max(int(low * SAMPLE_RATE), int(round((low + rng.random() * (high - low)) * SAMPLE_RATE))))
        extra: dict[str, Any] = {}
        if sub_stratum == "digital_silence":
            samples = [0] * frames
        elif sub_stratum == "stationary_hum":
            requested = HUM_RMS_RANGE[0] + rng.random() * (HUM_RMS_RANGE[1] - HUM_RMS_RANGE[0])
            samples = to_pcm16(room_noise(frames, rng, requested))
            extra["requested_rms"] = requested
        else:
            values, bursts = breath_bursts(frames, rng)
            samples = to_pcm16(values)
            extra["bursts"] = bursts
        item_id = safe_name(f"nonspeech-{sub_stratum.replace('_', '-')}-{index:04d}")
        target = staged / f"{item_id}.wav"
        write_pcm16(target, samples)
        audio_hash = sha256_file(target)
        items.append({
            "id": item_id,
            "audio_path": (Path("..") / "audio" / out / f"{item_id}.wav").as_posix(),
            "reference": "", "language": options.language, "duration": frames / SAMPLE_RATE,
            "source": "synthetic-nonspeech", "split": options.pool, "pool": options.pool,
            "dataset_id": "synthetic-nonspeech", "revision": "1", "locale": locale,
            "item_id": f"{sub_stratum.replace('_', '-')}-{index:04d}", "group": f"nonspeech-{index:04d}",
            "speaker": None, "audio_sha256": audio_hash, "source_audio_sha256": audio_hash,
            "provenance": f"synthetic://nonspeech/{options.seed}/{index}", "license": "synthetic",
            "stratum": "nonspeech", "sub_stratum": sub_stratum, "target_rms": normalized_rms(samples),
            "seed": options.seed, **extra,
        })
    sources = [{"source": "synthetic-nonspeech", "dataset_id": "synthetic-nonspeech", "config": "nonspeech",
                "split": options.pool, "revision": "1", "license": "synthetic",
                "url": f"synthetic://nonspeech/{options.seed}"}]
    selection = {
        "generator": CREATED_BY, "mode": "nonspeech", "count": options.count, "seed": options.seed,
        "pool": options.pool, "language": options.language, "sub_strata": list(NONSPEECH_SUB_STRATA),
        "duration_s": list(NONSPEECH_DURATION_S), "stationary_hum_rms": [0.0008, 0.003],
        "breath_burst_rms": list(BURST_RMS_RANGE), "breath_burst_band_hz": list(BURST_BAND_HZ),
        "sample_rate": SAMPLE_RATE,
    }
    return items, sources, selection


# --------------------------------------------------------------------------- #
# Publication
# --------------------------------------------------------------------------- #
def _publish_new(temporary: Path, destination: Path) -> None:
    """Atomically publish a completed file, without replacing any existing file."""
    if os.name == "nt":
        os.rename(temporary, destination)  # Windows rename fails if the target exists.
    else:
        os.link(temporary, destination)
        # The temporary directory owns this link and removes it on exit.


def build(options: argparse.Namespace) -> Path:
    out = safe_name(options.out)
    cache = options.cache_dir
    manifest = cache / "manifests" / f"{out}.json"
    audio_root = cache / "audio" / out
    if manifest.exists() or audio_root.exists():
        raise StrataError(f"output already exists for {out!r}; choose a new --out name")
    # Validate the input manifest and its WAVs before creating any directory.
    loaded = None if options.mode == "nonspeech" else load_input_manifest(options.manifest)
    audio_root.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix=".strata-", dir=audio_root.parent) as tmp:
        staged = Path(tmp) / "audio"
        staged.mkdir()
        if loaded is None:
            items, sources, selection = nonspeech_items(options, out, staged)
        else:
            items, sources, selection = quiet_items(options, out, staged, loaded)
        ids = [item["id"] for item in items]
        if not items or len(ids) != len(set(ids)):
            raise StrataError("generated items must be nonempty with unique IDs")
        document = {"schema": MANIFEST_SCHEMA, "name": out, "created_by": CREATED_BY,
                    "selection": selection, "sources": sources, "items": items}
        # Prepare both outputs before publishing either. Roll back only the
        # audio directory created by this run if publication fails.
        manifest.parent.mkdir(parents=True, exist_ok=True)
        staged_manifest = Path(tmp) / "manifest.json"
        with staged_manifest.open("x", encoding="utf-8", newline="\n") as stream:
            stream.write(json.dumps(document, ensure_ascii=False, indent=2) + "\n")
        if audio_root.exists():
            raise StrataError(f"audio output already exists: {audio_root}")
        published = False
        try:
            os.rename(staged, audio_root)
            published = True
            _publish_new(staged_manifest, manifest)
        except BaseException:
            if published:
                shutil.rmtree(audio_root)
            raise
    return manifest


# --------------------------------------------------------------------------- #
# CLI
# --------------------------------------------------------------------------- #
def normalize_mode(value: str) -> str:
    return value.replace("-", "_")


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--cache-dir", type=Path, default=DEFAULT_CACHE)
    parser.add_argument("--out", required=True, help="new manifest name (without .json)")
    parser.add_argument("--mode", required=True, type=normalize_mode, choices=MODES,
                        help="stratum to build (quiet-clean / quiet-noisy are accepted aliases)")
    parser.add_argument("--manifest", type=Path, help="input asr-bench-manifest/1 (quiet modes only)")
    parser.add_argument("--attenuate-db", type=float, action="append",
                        help=f"repeatable attenuation in dB, -80..0 (quiet modes; default {DEFAULT_ATTENUATION_DB})")
    parser.add_argument("--noise-rms", type=float, help=f"normalized room-noise RMS (quiet_noisy; default {DEFAULT_NOISE_RMS})")
    parser.add_argument("--seed", type=int, help=f"nonnegative seed (quiet_noisy / nonspeech; default {DEFAULT_SEED})")
    parser.add_argument("--count", type=int, help=f"number of clips (nonspeech; default {DEFAULT_NONSPEECH_COUNT})")
    parser.add_argument("--pool", choices=("dev", "holdout"), help="pool label (nonspeech; default dev)")
    parser.add_argument("--language", help="manifest language (nonspeech; default ja-JP)")
    return parser.parse_args(argv)


def resolve_options(args: argparse.Namespace) -> argparse.Namespace:
    """Apply per-mode defaults and reject options the selected mode would ignore."""
    quiet = args.mode in {"quiet_clean", "quiet_noisy"}
    unused = ["count", "pool", "language"] if quiet else ["manifest", "attenuate_db", "noise_rms"]
    if args.mode == "quiet_clean":
        unused += ["noise_rms", "seed"]
    for field in unused:
        if getattr(args, field) is not None:
            raise StrataError(f"--{field.replace('_', '-')} is not used by --mode {args.mode}")
    if args.seed is None and args.mode != "quiet_clean":
        args.seed = DEFAULT_SEED
    if args.seed is not None and args.seed < 0:
        raise StrataError("--seed must be nonnegative")
    if quiet:
        if args.manifest is None:
            raise StrataError(f"--mode {args.mode} requires --manifest")
        args.attenuate_db = args.attenuate_db or [DEFAULT_ATTENUATION_DB]
        for db in args.attenuate_db:
            if not math.isfinite(db) or not -80.0 <= db <= 0.0:
                raise StrataError(f"--attenuate-db must be finite and between -80 and 0: {db}")
        tags = [db_tag(db) for db in args.attenuate_db]
        if len(tags) != len(set(tags)):
            raise StrataError("duplicate --attenuate-db value")
        if args.mode == "quiet_noisy":
            args.noise_rms = DEFAULT_NOISE_RMS if args.noise_rms is None else args.noise_rms
            if not math.isfinite(args.noise_rms) or not 0.0 < args.noise_rms < 1.0:
                raise StrataError("--noise-rms must be finite and between 0 and 1 (exclusive)")
    else:
        args.count = DEFAULT_NONSPEECH_COUNT if args.count is None else args.count
        if args.count <= 0:
            raise StrataError("--count must be positive")
        args.pool = args.pool or "dev"
        args.language = "ja-JP" if args.language is None else args.language
        if not re.fullmatch(r"[A-Za-z]{2,3}(?:-[A-Za-z0-9]{1,8})*", args.language):
            raise StrataError(f"invalid --language: {args.language!r}")
    return args


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        print(build(resolve_options(args)))
        return 0
    except (StrataError, OSError, ValueError) as exc:
        print(f"[build_whisper_eval_strata] error: {exc}", file=sys.stderr)
        return 1
    except KeyboardInterrupt:
        print("[build_whisper_eval_strata] interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
