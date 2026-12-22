#!/usr/bin/env python3
"""Compare Haas GGUF files and audio front ends on frozen manifests (Issue #131).

Each run is one manifest x front end x model file, recognized by the pinned
``speech.exe asr`` in one process. Prepared audio and texts stay in the output
folder under ``bench_data/``; the summary holds aggregates only. Existing runs
are reused, never overwritten, and refused when their inputs have changed.

    python scripts/eval_haas_weights.py --output bench_data/results/issue-131/dev \\
        --manifest jvs-whisper-dev-v1 --front-end quiet_whisper --front-end quiet_whisper_v2 \\
        --model base=.../Haas-629M-ja-v1.5-Q8_0.gguf --compare quiet_whisper/base:quiet_whisper_v2/base
"""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
from concurrent.futures import ProcessPoolExecutor
from pathlib import Path

import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))
import score_asr  # noqa: E402
import whisper_dsp_research as dsp  # noqa: E402

BOOTSTRAP, SEED = 2000, 20261214


def prepare(job: tuple[str, str, str, float | None, bool, int]) -> tuple[bool, float, float]:
    """Writes one prepared WAV; returns (VAD passed, automatic gain, output peak)."""
    source, target, profile, noise_dbfs, tight, seed = job
    samples, rate = dsp.load_wav_mono(source)
    audio = np.asarray(dsp.resample_linear(samples, rate, 16_000), dtype=np.float32)
    if tight:
        # Keep 3.5% of the speech span as silence on either side.
        frames = audio[: len(audio) // 320 * 320].reshape(-1, 320)
        level = np.sqrt((frames ** 2).mean(1))
        active = np.flatnonzero(level > np.quantile(level, 0.95) * 0.1)
        start, end = active[0] * 320, (active[-1] + 1) * 320
        pad = int((end - start) * 0.035)
        audio = audio[max(0, start - pad): end + pad]
    if noise_dbfs is not None:
        audio = audio + np.random.default_rng(seed).standard_normal(len(audio)) * 10 ** (noise_dbfs / 20)
    result = dsp.process_samples(audio.astype(np.float32).tolist(), 16_000, profile=profile)
    dsp.write_pcm16_wav(target, result["samples"], 16_000)
    return result["vad_passed"], result["applied_agc_gain"], result["output_peak"]


def digest(path: Path) -> str:
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def reuse(path: Path, inputs: dict[str, str]) -> dict:
    stored = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(stored, dict) or stored.get("inputs") != inputs:
        raise SystemExit(f"{path} was made from other inputs; use a new --output")
    return stored


def run(args: argparse.Namespace, manifest: str, front_end: str, label: str, model: Path, model_digest: str,
        pool: ProcessPoolExecutor) -> dict:
    condition = manifest + ("-tight" if args.tight else "") + (f"-white{args.noise_dbfs:g}" if args.noise_dbfs is not None else "")
    path = args.output / f"{condition}.{front_end}.{label}.json"
    base = Path("bench_data/manifests")
    prepared_from = {"manifest": digest(base / f"{manifest}.json"), "dsp": digest(Path(dsp.__file__)), "prepare": digest(Path(__file__))}
    inputs = {**prepared_from, "model": model_digest, "scorer": digest(Path(score_asr.__file__)), "speech": digest(args.speech)}
    if path.exists():
        return reuse(path, inputs)
    items = json.loads((base / f"{manifest}.json").read_text(encoding="utf-8"))["items"]
    folder = args.output / "audio" / f"{condition}.{front_end}"
    folder.mkdir(parents=True, exist_ok=True)
    wavs = [folder / f"{index:04d}.wav" for index in range(len(items))]
    record = folder / "prepared.json"
    if not record.exists():
        jobs = [(str(base / item["audio_path"]), str(wav), front_end, args.noise_dbfs, args.tight, index)
                for index, (item, wav) in enumerate(zip(items, wavs))]
        items_prepared = list(pool.map(prepare, jobs, chunksize=4))
        record.write_text(json.dumps({"inputs": prepared_from, "items": items_prepared}), encoding="utf-8")
    prepared = reuse(record, prepared_from)["items"]
    heard = [str(wav.resolve()) for wav, (passed, *_) in zip(wavs, prepared) if passed]
    output = ""
    if heard:
        output = subprocess.run([str(args.speech), "asr", str(model), *heard, "--format", "json"], check=True,
                                capture_output=True, encoding="utf-8").stdout
    texts = {Path(row["file"]).name: row["text"] for row in map(json.loads, output.splitlines())}
    if len(texts) != len(heard):
        raise SystemExit(f"{path.name}: {len(heard)} files gave {len(texts)} results")
    rows = []
    for item, wav, (passed, gain, peak) in zip(items, wavs, prepared):
        stats = score_asr.cer_stats(item["reference"], texts.get(wav.name, ""))
        rows.append({"id": item["id"], "speaker": item.get("speaker"), "passed": passed, "gain": gain, "peak": peak,
                     "text": texts.get(wav.name, ""), "errors": stats["errors"], "length": stats["ref_len"]})
    result = {"condition": condition, "front_end": front_end, "model": label, "inputs": inputs, "rows": rows}
    path.write_text(json.dumps(result, ensure_ascii=False), encoding="utf-8")
    return result


def cer(rows: list[dict]) -> float | None:
    length = sum(row["length"] for row in rows)
    return 100 * sum(row["errors"] for row in rows) / length if length else None


def aggregate(result: dict) -> dict:
    rows = result["rows"]
    passed = [row for row in rows if row["passed"]]
    return {"condition": result["condition"], "front_end": result["front_end"], "model": result["model"], "items": len(rows),
            "vad_passed": len(passed), "cer_e2e": cer(rows), "cer_conditional": cer(passed),
            "nonempty": sum(bool(row["text"].strip()) for row in rows),
            "gain_median": float(np.median([row["gain"] for row in rows])), "peak_max": max(row["peak"] for row in rows)}


def compare(baseline: dict, candidate: dict) -> dict:
    """Paired CER difference (points) over items both front ends passed, and over all items."""
    out: dict = {"condition": baseline["condition"], "baseline": f"{baseline['front_end']}/{baseline['model']}",
                 "candidate": f"{candidate['front_end']}/{candidate['model']}"}
    pairs = list(zip(baseline["rows"], candidate["rows"]))
    for scope, chosen in (("conditional", [(b, c) for b, c in pairs if b["passed"] and c["passed"]]), ("e2e", pairs)):
        speakers = [b["speaker"] or b["id"] for b, _ in chosen]
        values = np.array([[c["errors"] - b["errors"], b["length"]] for b, c in chosen], dtype=float)
        if not len(values) or not values[:, 1].sum():
            continue
        names = sorted(set(speakers))
        clusters = np.array([values[[s == name for s in speakers]].sum(0) for name in names])
        rng = np.random.default_rng(SEED)

        def interval(units: np.ndarray) -> list[float]:
            sums = units[rng.integers(0, len(units), (BOOTSTRAP, len(units)))].sum(1)
            return [round(float(v), 3) for v in np.quantile(100 * sums[:, 0] / sums[:, 1], [0.025, 0.975])]

        out[scope] = {"items": len(values), "delta_pt": round(100 * values[:, 0].sum() / values[:, 1].sum(), 3),
                      "utterance_ci95": interval(values), "speaker_ci95": interval(clusters),
                      "improved": int((values[:, 0] < 0).sum()), "worse": int((values[:, 0] > 0).sum())}
    return out


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--manifest", action="append", required=True)
    parser.add_argument("--front-end", action="append", required=True, choices=list(dsp.PROFILES))
    parser.add_argument("--model", action="append", required=True, metavar="LABEL=GGUF")
    parser.add_argument("--compare", action="append", default=[], metavar="FRONT/LABEL:FRONT/LABEL")
    parser.add_argument("--noise-dbfs", type=float, help="add white noise at this RMS")
    parser.add_argument("--tight", action="store_true", help="trim to the speech span plus 3.5%% silence on either side")
    parser.add_argument("--workers", type=int, default=8)
    parser.add_argument("--summary", type=Path, help="new aggregate JSON (no texts)")
    parser.add_argument("--speech", type=Path, default=Path(os.environ.get("LOCALAPPDATA", "")) / "LocalVoice/speech.cpp/runtime-0.20.0/speech.exe")
    args = parser.parse_args()
    if args.summary and args.summary.exists():
        raise SystemExit(f"refusing to overwrite {args.summary}")
    models = {label: Path(path) for label, _, path in (spec.partition("=") for spec in args.model)}
    digests = {label: digest(path) for label, path in models.items()}
    args.output.mkdir(parents=True, exist_ok=True)
    results, aggregates, comparisons = {}, [], []
    with ProcessPoolExecutor(args.workers) as pool:
        for manifest in args.manifest:
            for front_end in args.front_end:
                for label, model in models.items():
                    result = run(args, manifest, front_end, label, model, digests[label], pool)
                    results[manifest, f"{front_end}/{label}"] = result
                    aggregates.append(aggregate(result))
                    print(json.dumps(aggregates[-1]), flush=True)
            for spec in args.compare:
                left, right = spec.split(":")
                comparisons.append(compare(results[manifest, left], results[manifest, right]))
                print(json.dumps(comparisons[-1]), flush=True)
    if args.summary:
        args.summary.write_text(json.dumps({"models": digests, "bootstrap": BOOTSTRAP, "seed": SEED, "runs": aggregates,
                                            "comparisons": comparisons}, indent=1) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
