from __future__ import annotations

import contextlib
import copy
import csv
import importlib.util
import io
import json
import os
import random
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

_SCRIPT = Path(__file__).resolve().parents[2] / "scripts" / "score_asr.py"
_SPEC = importlib.util.spec_from_file_location("score_manifest_script", _SCRIPT)
assert _SPEC is not None and _SPEC.loader is not None
score_asr = importlib.util.module_from_spec(_SPEC)
sys.modules[_SPEC.name] = score_asr
_SPEC.loader.exec_module(score_asr)


class ManifestScoreTests(unittest.TestCase):
    def setUp(self) -> None:
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.path = self.root / "manifests" / "synthetic-smoke.json"
        self.path.parent.mkdir()
        self.manifest = {
            "schema": "asr-bench-manifest/1", "name": "synthetic-smoke",
            "created_by": "test", "selection": {"profile": "smoke", "seed": 1},
            "sources": [{"source": "fixture", "revision": "synthetic", "license": "test"}],
            "items": [
                self.item("ja", " あ い。 ", "ja-JP"),
                self.item("en", "hello, world!", "en-US"),
                self.item("short", "a", "en-US"),
                self.item("missing", "unseen", "en-US"),
            ],
        }
        self.path.write_text(json.dumps(self.manifest, ensure_ascii=False), encoding="utf-8")
        self.bench = {
            "config": {
                "backend": "mock", "model": "mock", "quantization": "4bit",
                "whisper_decode_profile": "standard", "device_policy": "cpu",
                "worker_health": {"device": "cpu", "compute_type": "int8"},
                "manifest": {"name": "synthetic-smoke", "item_count": 4}, "timestamp": "now",
            },
            "warm": {"samples": [
                {"audio": "elsewhere/ja.wav", "text": "あい"},
                {"audio": "elsewhere/en.wav", "text": "hello world"},
                {"audio": "elsewhere/short.wav", "text": "b"},
                {"audio": "elsewhere/extra.wav", "text": "extra"},
                {"audio": "elsewhere/en.wav", "text": "different"},
            ]},
            "cold": {"samples": [{"audio": "en.wav", "text": "cold differs"}]},
        }

    def item(self, item_id: str, reference: str, language: str) -> dict:
        return {
            "id": item_id, "audio_path": f"../audio/{item_id}.wav", "reference": reference,
            "language": language, "source": "fixture", "duration": 0.01,
            "split": "test", "pool": "dev", "dataset_id": "synthetic", "revision": "synthetic",
            "locale": language, "item_id": item_id, "group": item_id, "speaker": None,
            "audio_sha256": "0" * 64, "source_audio_sha256": "0" * 64,
            "provenance": "synthetic", "license": "test",
        }

    def options(self, *flags: str):  # noqa: ANN202
        args = score_asr.parse_args(list(flags))
        args._terms = []
        return score_asr.Options(args)

    def score(self, *flags: str) -> dict:
        return score_asr.score_manifest(self.bench, score_asr.load_manifest(self.path), self.path, self.options(*flags))

    def cli(self, *flags: str) -> tuple[int, str, str]:
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            status = score_asr.main(list(flags))
        return status, stdout.getvalue(), stderr.getvalue()

    def test_loader_resolves_relative_and_absolute_paths(self) -> None:
        loaded = score_asr.load_manifest(self.path)
        self.assertEqual(Path(loaded["items"][0]["audio_path"]), self.root / "audio" / "ja.wav")
        self.manifest["items"][0]["audio_path"] = str(self.root / "ja.wav")
        self.path.write_text(json.dumps(self.manifest), encoding="utf-8")
        self.assertEqual(score_asr.load_manifest(self.path)["items"][0]["audio_path"], str(self.root / "ja.wav"))

    def test_loader_rejects_schema_duplicates_and_malformed_fields(self) -> None:
        invalid = []
        for field, value in (("schema", "asr-bench-manifest/2"), ("items", {}), ("items", []), ("sources", None), ("name", 1)):
            data = copy.deepcopy(self.manifest)
            data[field] = value
            invalid.append(data)
        data = copy.deepcopy(self.manifest)
        data["items"].append(data["items"][0])
        invalid.append(data)
        for field, value in (("reference", None), ("language", ""), ("audio_path", "wrong.wav")):
            data = copy.deepcopy(self.manifest)
            data["items"][0][field] = value
            invalid.append(data)
        for data in invalid:
            with self.subTest(data=data):
                self.path.write_text(json.dumps(data), encoding="utf-8")
                with self.assertRaises(ValueError):
                    score_asr.load_manifest(self.path)

    def test_raw_normalized_japanese_rule_and_micro_averages(self) -> None:
        result = self.score()
        ja, en, short = result["rows"]
        self.assertEqual(ja["raw"]["cer"], {"errors": 2, "ref_len": 4, "cer": 0.5})
        self.assertEqual(ja["normalized"]["cer"]["cer"], 0.0)
        for policy in ("raw", "normalized"):
            self.assertIsNone(ja[policy]["wer"])
            self.assertEqual(ja[policy]["wer_reason"], "ja: no word segmentation; CER is primary")
        self.assertEqual(en["raw"]["wer"]["wer"], 1.0)
        self.assertEqual(en["normalized"]["wer"]["wer"], 0.0)
        overall = result["overall"]
        self.assertEqual(overall["normalized"]["cer"]["cer"], 1 / 13)
        self.assertEqual(overall["normalized"]["wer"]["wer"], 1 / 3)
        self.assertEqual(overall["normalized"]["wer_files"], 2)
        for policy in ("raw", "normalized"):
            for metric in ("cer", "wer"):
                included = [r[policy][metric] for r in result["rows"] if r[policy][metric] is not None]
                self.assertEqual(overall[policy][metric][metric],
                                 sum(m["errors"] for m in included) / sum(m["ref_len"] for m in included))
        groups = {g["language"]: g for g in result["groups"]}
        self.assertIsNone(groups["ja-JP"]["raw"]["wer"])
        self.assertEqual(groups["en-US"]["normalized"]["cer"]["cer"], 1 / 11)
        self.assertEqual(short["raw"]["cer"]["cer"], 1.0)

    def test_raw_preserves_internal_whitespace_case_and_width_but_applies_nfc(self) -> None:
        opts = self.options()
        metrics = score_asr._manifest_metrics("  e\u0301  Ａ!  ", "é A", "en-US", opts)
        self.assertEqual(metrics["raw"]["cer"]["ref_len"], 5)
        self.assertEqual(metrics["raw"]["cer"]["errors"], 3)
        self.assertEqual(metrics["normalized"]["cer"]["cer"], 0.0)
        self.assertGreater(metrics["raw"]["wer"]["wer"], 0)

    def test_normalization_flags_and_all_japanese_wer(self) -> None:
        row = self.score("--cer-keep-punctuation", "--wer-keep-case", "--wer-keep-punctuation")["rows"][1]
        self.assertGreater(row["normalized"]["cer"]["cer"], 0)
        self.assertEqual(row["normalized"]["wer"]["wer"], 1.0)
        metrics = score_asr._manifest_metrics("東京", "東京", "JA_jp", self.options())
        overall = score_asr._aggregate_manifest([metrics])
        self.assertIsNone(overall["normalized"]["wer"])
        self.assertEqual(overall["raw"]["wer_reason"], score_asr.JA_WER_REASON)

    def test_missing_extra_and_divergent_samples_use_first_warm(self) -> None:
        result = self.score()
        self.assertEqual(result["missing_items"], ["missing"])
        self.assertEqual(result["unmatched_audio"], ["extra.wav"])
        self.assertEqual(result["divergent_audio"], ["en.wav"])
        self.assertEqual(result["rows"][1]["n_samples"], 3)
        self.assertEqual(result["rows"][1]["normalized"]["wer"]["wer"], 0)
        self.assertEqual(result["config"], self.bench["config"])
        self.assertNotIn("conditions", result)

    def test_empty_references_have_consistent_aggregate_rates(self) -> None:
        for hypothesis, expected in (("", 0.0), ("inserted", 1.0)):
            row = score_asr._manifest_metrics("", hypothesis, "en-US", self.options())
            overall = score_asr._aggregate_manifest([row])
            for policy in ("raw", "normalized"):
                for metric in ("cer", "wer"):
                    self.assertEqual(overall[policy][metric][metric], expected)

    def test_json_csv_baseline_and_markdown_cli(self) -> None:
        bench_path = self.root / "bench.json"
        bench_path.write_text(json.dumps(self.bench), encoding="utf-8")
        csv_path = self.root / "score.csv"
        flags = ["--bench", str(bench_path), "--manifest", str(self.path)]
        status, stdout, stderr = self.cli(*flags, "--json", "--csv", str(csv_path))
        self.assertEqual(status, 0)
        self.assertIn("warning: 1 manifest item(s) missing", stderr)
        report = json.loads(stdout)
        with csv_path.open(encoding="utf-8", newline="") as stream:
            rows = list(csv.DictReader(stream))
        self.assertEqual(len(rows), 3)
        self.assertEqual(rows[0]["raw_wer"], "")
        self.assertEqual(rows[0]["raw_wer_reason"], score_asr.JA_WER_REASON)
        self.assertEqual(float(rows[1]["normalized_wer"]), 0)
        saved = csv_path.read_bytes()
        self.assertEqual(self.cli(*flags, "--csv", str(csv_path))[0], 2)
        self.assertEqual(csv_path.read_bytes(), saved)
        baseline_path = self.root / "previous.json"
        report["config"] = copy.deepcopy(report["config"])
        report["config"].update(backend="previous", model="previous", quantization="8bit",
                                    whisper_decode_profile="fast", device_policy="cuda", timestamp="old")
        report["config"]["manifest"]["name"] = "previous"
        report["overall"]["normalized"]["cer"]["cer"] = 0.5
        baseline_path.write_text(json.dumps(report), encoding="utf-8")
        status, stdout, stderr = self.cli(*flags, "--json", "--baseline", str(baseline_path))
        self.assertEqual(status, 0)
        self.assertIn("warning: 1 manifest item(s) missing", stderr)
        comparison = json.loads(stdout)["baseline"]
        self.assertAlmostEqual(comparison["overall"]["normalized"]["cer"], 1 / 13 - 0.5)
        self.assertEqual(comparison["groups"][0]["normalized"]["cer"], 0)
        keys = {d["condition"] for d in comparison["differing_conditions"]}
        self.assertTrue({"backend", "model", "quantization", "whisper_decode_profile", "device_policy", "manifest.name"} <= keys)
        self.assertNotIn("timestamp", keys)
        status, markdown, _ = self.cli(*flags, "--baseline", str(baseline_path))
        self.assertEqual(status, 0)
        for text in ("raw CER", "normalized CER", "fixture / ja-JP", "missing_items", "extra.wav", "Baseline deltas", "condition `backend`"):
            self.assertIn(text, markdown)

    def test_no_matches_still_reports_missing_and_unmatched(self) -> None:
        self.bench["warm"]["samples"] = [{"audio": "extra.wav", "text": "x"}]
        self.bench["cold"] = {}
        path = self.root / "empty.json"
        path.write_text(json.dumps(self.bench), encoding="utf-8")
        csv_path = self.root / "no-matches.csv"
        status, stdout, _ = self.cli("--bench", str(path), "--manifest", str(self.path), "--json", "--csv", str(csv_path))
        self.assertEqual(status, 1)
        report = json.loads(stdout)
        self.assertEqual(len(report["missing_items"]), 4)
        self.assertEqual(report["unmatched_audio"], ["extra.wav"])
        with csv_path.open(encoding="utf-8", newline="") as stream:
            reader = csv.DictReader(stream)
            self.assertIn("normalized_cer", reader.fieldnames)
            self.assertIn("raw_wer_reason", reader.fieldnames)
            self.assertEqual(list(reader), [])

    def test_empty_manifest_is_rejected_with_a_specific_message(self) -> None:
        self.manifest["items"] = []
        self.path.write_text(json.dumps(self.manifest), encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "manifest must contain at least one item"):
            score_asr.load_manifest(self.path)
        bench_path = self.root / "bench.json"
        bench_path.write_text(json.dumps(self.bench), encoding="utf-8")
        status, _, stderr = self.cli("--bench", str(bench_path), "--manifest", str(self.path))
        self.assertEqual(status, 2)
        self.assertIn("manifest must contain at least one item", stderr)

    def test_legacy_bench_with_no_matches_also_writes_csv_header(self) -> None:
        bench_path = self.root / "bench.json"
        bench_path.write_text(json.dumps(self.bench), encoding="utf-8")
        refs_path = self.root / "refs.json"
        refs_path.write_text(json.dumps({"absent.wav": "not recorded"}), encoding="utf-8")
        csv_path = self.root / "no-legacy-matches.csv"
        status, _, _ = self.cli("--bench", str(bench_path), "--ref", str(refs_path), "--csv", str(csv_path))
        self.assertEqual(status, 1)
        with csv_path.open(encoding="utf-8", newline="") as stream:
            reader = csv.DictReader(stream)
            self.assertIn("cer_ref_len", reader.fieldnames)
            self.assertEqual(list(reader), [])

    def test_manifest_mismatch_and_missing_items_warn_without_failing(self) -> None:
        self.bench["config"]["manifest"] = {"name": "different", "item_count": 10}
        bench_path = self.root / "bench.json"
        bench_path.write_text(json.dumps(self.bench), encoding="utf-8")
        status, stdout, stderr = self.cli("--bench", str(bench_path), "--manifest", str(self.path), "--json")
        self.assertEqual(status, 0)
        report = json.loads(stdout)
        self.assertEqual(len(report["warnings"]), 3)
        for warning in report["warnings"]:
            self.assertIn("warning: " + warning, stderr)
        self.bench["config"]["manifest"] = {"name": "synthetic-smoke", "item_count": 4}
        self.bench["warm"]["samples"].append({"audio": "missing.wav", "text": "unseen"})
        with contextlib.redirect_stderr(io.StringIO()) as stream:
            report = self.score()
        self.assertEqual(report["warnings"], [])
        self.assertEqual(stream.getvalue(), "")

    def test_malformed_baselines_raise_value_error_and_exit_two(self) -> None:
        result = self.score()
        bench_path = self.root / "bench.json"
        bench_path.write_text(json.dumps(self.bench), encoding="utf-8")
        baseline_path = self.root / "invalid-baseline.json"
        invalid = [[], None, {"mode": "pair"}]
        for keys, value in (
            (("groups",), None), (("groups",), {}), (("groups", 0), "bad"),
            (("groups", 0), {}), (("groups", 0, "source"), []), (("groups", 0, "language"), None),
            (("groups", 0, "raw"), []), (("groups", 0, "files"), "bad"),
            (("groups", 0, "normalized", "cer"), 1),
            (("groups", 0, "normalized", "wer"), {"errors": 0, "ref_len": 1}),
            (("overall",), []), (("overall", "files"), -1), (("overall", "raw"), None),
            (("overall", "normalized", "cer", "cer"), "bad"),
            (("overall", "normalized", "cer", "cer"), None),
            (("overall", "normalized", "cer", "cer"), True),
            (("overall", "normalized", "cer", "cer"), float("nan")),
            (("overall", "raw", "cer", "errors"), -1),
            (("config",), []), (("config", "manifest"), []),
            (("manifest",), []), (("normalization",), "bad"), (("missing_items",), [None]),
        ):
            data = copy.deepcopy(result)
            target = data
            for key in keys[:-1]:
                target = target[key]
            target[keys[-1]] = value
            invalid.append(data)
        duplicate = copy.deepcopy(result)
        duplicate["groups"].append(duplicate["groups"][0])
        invalid.append(duplicate)
        for data in invalid:
            with self.subTest(baseline=data):
                with self.assertRaises(ValueError):
                    score_asr.compare_baseline(result, data)
                baseline_path.write_text(json.dumps(data), encoding="utf-8")
                status, _, stderr = self.cli("--bench", str(bench_path), "--manifest", str(self.path),
                                             "--baseline", str(baseline_path))
                self.assertEqual(status, 2)
                self.assertIn("baseline score JSON", stderr)
                self.assertNotIn("Traceback", stderr)

    def test_baseline_prioritizes_conditions_summarizes_lists_and_compares_counts(self) -> None:
        result = self.score()
        result["config"]["worker_cmd"] = ["local-python", "-m", "asr_worker"]
        result["config"]["audio"] = [f"local/{i}.wav" for i in range(100)]
        result["config"]["audio_format"] = [{"sample_rate": 16000}]
        previous = copy.deepcopy(result)
        previous["config"].update(backend="old", model="old", quantization="8bit",
                                   whisper_decode_profile="fast", device_policy="cuda", worker_cmd=["remote-python"],
                                   audio=[f"remote/{i}.wav" for i in range(90)])
        previous["config"]["audio_format"] = [{"sample_rate": 24000}]
        previous["config"]["manifest"].update(name="old", path="remote/manifest.json")
        previous["manifest"]["path"] = "remote/scoring.json"
        previous["overall"]["files"] = 2
        previous["missing_items"].append("another")
        comparison = score_asr.compare_baseline(result, previous)
        differences = comparison["differing_conditions"]
        self.assertEqual([d["condition"] for d in differences[:6]],
                         ["backend", "model", "quantization", "whisper_decode_profile", "device_policy", "manifest.name"])
        by_key = {d["condition"]: d for d in differences}
        for key in ("worker_cmd", "audio", "manifest.path", "scoring_manifest.path"):
            self.assertNotIn(key, by_key)
        self.assertIn("audio_format", by_key)
        self.assertEqual(by_key["scored_item_count"], {"condition": "scored_item_count", "baseline": 2, "current": 3})
        self.assertEqual(by_key["missing_item_count"]["baseline"], 2)
        self.assertEqual(by_key["missing_item_count"]["current"], 1)
        informational = {d["key"]: d for d in comparison["informational"]}
        self.assertEqual(set(informational), {"worker_cmd", "audio", "manifest.path", "scoring_manifest.path"})
        summary = informational["audio"]["current"]
        self.assertEqual(summary["count"], 100)
        self.assertEqual(len(summary["sha256"]), 12)
        self.assertNotIn("local/0.wav", score_asr.render_baseline_markdown(comparison))
        self.assertNotIn("remote/0.wav", json.dumps(comparison))
        markdown = score_asr.render_baseline_markdown(comparison)
        self.assertIn("### Informational (machine-local)", markdown)
        self.assertIn("- `audio`:", markdown)
        self.assertIn("- `worker_cmd`:", markdown)
        self.assertNotIn("condition `audio`", markdown)

    def test_only_machine_local_changes_are_informational(self) -> None:
        result = self.score()
        result["config"]["audio"] = [str(self.root / "audio" / "en.wav")]
        result["config"]["audio_format"] = [{"sample_rate": 16000}]
        result["config"]["worker_cmd"] = ["local-python"]
        previous = copy.deepcopy(result)
        previous["config"]["audio"] = [str(self.root / "other-pc" / "en.wav")]
        previous["config"]["worker_cmd"] = ["other-python"]
        previous["config"]["manifest"]["path"] = "other/manifest.json"
        previous["manifest"]["path"] = "other/scoring.json"
        comparison = score_asr.compare_baseline(result, previous)
        self.assertEqual(comparison["differing_conditions"], [])
        self.assertEqual(len(comparison["informational"]), 4)
        markdown = score_asr.render_baseline_markdown(comparison)
        self.assertIn("Differing conditions: none", markdown)
        self.assertIn("Informational (machine-local)", markdown)

    def test_audio_format_changes_are_comparison_conditions(self) -> None:
        result = self.score()
        result["config"]["audio_format"] = [{"sample_rate": 16000, "channels": 1, "sample_width_bytes": 2}]
        for field, value in (("sample_rate", 24000), ("channels", 2), ("sample_width_bytes", 3)):
            with self.subTest(field=field):
                previous = copy.deepcopy(result)
                previous["config"]["audio_format"][0][field] = value
                comparison = score_asr.compare_baseline(result, previous)
                self.assertEqual([item["condition"] for item in comparison["differing_conditions"]], ["audio_format"])
                self.assertNotIn("Differing conditions: none", score_asr.render_baseline_markdown(comparison))

    def test_manifest_markdown_reuses_header_and_distinguishes_counts_and_terms(self) -> None:
        opts = self.options()
        opts.terms = ["hello", "world"]
        report = score_asr.score_manifest(self.bench, score_asr.load_manifest(self.path), self.path, opts)
        legacy = score_asr.score_bench(self.bench, {"en.wav": "hello, world!"}, opts)
        manifest_md = score_asr.render_manifest_markdown(report)
        legacy_md = score_asr.render_bench_markdown(legacy)
        for line in score_asr.render_condition_header(self.bench["config"]):
            self.assertIn(line, manifest_md)
            self.assertIn(line, legacy_md)
        for text in ("backend: `mock`", "model: `mock`", "quantization: `4bit`", "profile: `standard`",
                     "device: `cpu`", "policy: `cpu`", "| samples | items |", "normalized term recall (%)",
                     "| en | 3 | - |", "| **overall** | - | 3 |", "100.00 (2/2)"):
            self.assertIn(text, manifest_md)

    def test_output_writes_reports_and_never_overwrites(self) -> None:
        bench_path = self.root / "bench.json"
        bench_path.write_text(json.dumps(self.bench), encoding="utf-8")
        flags = ["--bench", str(bench_path), "--manifest", str(self.path)]
        for suffix, extra in (("json", ["--json"]), ("md", [])):
            output = self.root / f"report.{suffix}"
            status, stdout, _ = self.cli(*flags, *extra, "--output", str(output))
            self.assertEqual((status, stdout), (0, ""))
            saved = output.read_bytes()
            if suffix == "json":
                report = json.loads(saved.decode("utf-8"))
                self.assertEqual(report["config"], self.bench["config"])
                self.assertNotIn("conditions", report)
            else:
                self.assertIn("# ASR accuracy (manifest)", saved.decode("utf-8"))
            self.assertEqual(self.cli(*flags, "--output", str(output))[0], 2)
            self.assertEqual(output.read_bytes(), saved)
        output = self.root / "pair.json"
        self.assertEqual(self.cli("--ref", "a", "--hyp", "b", "--json", "--output", str(output))[:2], (0, ""))
        self.assertEqual(json.loads(output.read_text(encoding="utf-8"))["mode"], "pair")
        self.assertEqual(self.cli(*flags, "--output", str(self.root / "absent" / "report.json"))[0], 2)

    def test_invalid_arguments_or_inputs_do_not_reserve_output_and_allow_retry(self) -> None:
        bench_path = self.root / "bench.json"
        bench_path.write_text(json.dumps(self.bench), encoding="utf-8")
        invalid_baseline = self.root / "bad-baseline.json"
        invalid_baseline.write_text("{}", encoding="utf-8")
        invalid_manifest = self.root / "bad-manifest.json"
        invalid_manifest.write_text("{}", encoding="utf-8")
        output = self.root / "retry.json"
        for flags in (
            [], ["--hyp", "unpaired"], ["--csv", "no-bench.csv"],
            ["--bench", str(self.root / "absent.json"), "--manifest", str(self.path)],
            ["--bench", str(bench_path), "--manifest", str(invalid_manifest)],
            ["--bench", str(bench_path), "--manifest", str(self.path), "--baseline", str(invalid_baseline)],
        ):
            with self.subTest(flags=flags):
                self.assertEqual(self.cli(*flags, "--output", str(output))[0], 2)
                self.assertFalse(output.exists())
        self.assertEqual(self.cli("--hyp", "a", "--ref", "a", "--json", "--output", str(output))[0], 0)
        self.assertEqual(json.loads(output.read_text(encoding="utf-8"))["cer"]["cer"], 0)

    def test_failed_output_removes_only_its_own_empty_file(self) -> None:
        original_open = Path.open
        for failure in ("empty", "partial", "replacement"):
            with self.subTest(failure=failure):
                output = self.root / f"failed-{failure}.json"

                def failing_open(path, mode="r", *args, **kwargs):  # noqa: ANN001, ANN202
                    stream = original_open(path, mode, *args, **kwargs)
                    if mode == "x":
                        def fail_write(text):  # noqa: ANN001, ANN202
                            if failure == "partial":
                                os.write(stream.fileno(), b"partial report")
                            elif failure == "replacement":
                                stream.close()
                                path.rename(self.root / "original-output.json")
                                path.write_bytes(b"")
                            raise OSError("synthetic write failure")

                        stream.write = fail_write
                    return stream

                with patch.object(Path, "open", new=failing_open):
                    status, stdout, stderr = self.cli("--ref", "a", "--hyp", "a", "--json", "--output", str(output))
                self.assertEqual(status, 2)
                self.assertIn("synthetic write failure", stderr)
                self.assertEqual(json.loads(stdout)["mode"], "pair")
                if failure == "empty":
                    self.assertFalse(output.exists())
                    self.assertEqual(self.cli("--ref", "a", "--hyp", "a", "--output", str(output))[0], 0)
                else:
                    self.assertTrue(output.exists())
                    self.assertEqual(output.read_bytes(), b"partial report" if failure == "partial" else b"")
        existing = self.root / "existing-empty.json"
        existing.write_bytes(b"")
        self.assertEqual(self.cli("--ref", "a", "--hyp", "a", "--output", str(existing))[0], 2)
        self.assertTrue(existing.exists())

    def mixed(self) -> tuple[dict, Path]:
        """Speech items with speakers and front-end telemetry, plus non-speech items."""
        items = [
            self.item("s1", "今日は3時に会議がありません", "ja-JP"),
            self.item("s2", "1,000円ではない", "ja-JP"),
            self.item("s3", "こんにちは", "ja-JP"),
            self.item("n1", "", "ja-JP"),
            self.item("n2", "  ", "ja-JP"),
        ]
        for item, speaker in zip(items, ("spk-a", "spk-a", "spk-b", None, None)):
            item["speaker"] = speaker
        for item in items[3:]:
            item["source"] = "noise"
        manifest = dict(self.manifest, name="mixed", items=items)
        path = self.root / "manifests" / "mixed.json"
        path.write_text(json.dumps(manifest, ensure_ascii=False), encoding="utf-8")
        passed = {"vad_passed": True, "vad_rejected": False, "voiced_ms": 900.0, "dsp_ms": 1.5,
                  "applied_agc_gain": 2.0, "input_rms": 0.01, "output_rms": 0.05, "estimated_noise_floor": 0.0002}
        rejected = dict(passed, vad_passed=False, vad_rejected=True, voiced_ms=40.0)
        confidence = {"segment_count": 1, "mean_avg_logprob": -0.3, "min_avg_logprob": -0.3, "max_no_speech_prob": 0.1}
        bench = {
            "config": {"backend": "faster-whisper", "front_end": "quiet_whisper"},
            "warm": {"samples": [
                {"audio": "s1.wav", "text": "今日は3時に会議があります", "segment_metrics": confidence, **passed},
                {"audio": "s2.wav", "text": "100円ではない", **passed},
                {"audio": "s3.wav", "text": "", "wall_ms": 0.0, "duration_ms": 0.0, **rejected},
                {"audio": "n1.wav", "text": "ご視聴ありがとうございました", **passed},
                {"audio": "n2.wav", "text": "", **rejected},
            ]},
            # Cold samples never replace the first warm sample's text or telemetry.
            "cold": {"samples": [{"audio": "s1.wav", "text": "", **rejected}]},
        }
        return bench, path

    def score_mixed(self, bench: dict, path: Path) -> dict:
        with contextlib.redirect_stderr(io.StringIO()):
            return score_asr.score_manifest(bench, score_asr.load_manifest(path), path, self.options())

    def test_rows_carry_speaker_speech_flag_telemetry_and_retention(self) -> None:
        bench, path = self.mixed()
        rows = {row["id"]: row for row in self.score_mixed(bench, path)["rows"]}
        s1 = rows["s1"]
        self.assertEqual((s1["speaker"], s1["is_speech"], s1["hypothesis"]), ("spk-a", True, "今日は3時に会議があります"))
        self.assertEqual({key: s1[key] for key in score_asr.FRONT_END_ROW_FIELDS},
                         {"vad_passed": True, "vad_rejected": False, "voiced_ms": 900.0, "dsp_ms": 1.5, "applied_agc_gain": 2.0})
        self.assertNotIn("input_rms", s1)
        self.assertEqual(s1["segment_metrics"]["max_no_speech_prob"], 0.1)
        self.assertEqual(s1["retention"], {"number_hits": 1, "number_total": 1, "negation_hits": 0, "negation_total": 1})
        self.assertEqual(rows["s2"]["retention"], {"number_hits": 0, "number_total": 1, "negation_hits": 1, "negation_total": 1})
        self.assertNotIn("segment_metrics", rows["s2"])
        self.assertTrue(rows["s3"]["vad_rejected"])
        for item_id in ("n1", "n2"):
            self.assertFalse(rows[item_id]["is_speech"])
            self.assertNotIn("speaker", rows[item_id])
            self.assertNotIn("retention", rows[item_id])
        # Items without telemetry or a speaker keep the earlier row shape.
        plain = self.score()["rows"][0]
        self.assertNotIn("speaker", plain)
        self.assertNotIn("vad_rejected", plain)
        self.assertTrue(plain["is_speech"])

    def test_nonspeech_hallucinations_do_not_corrupt_speech_micro_cer(self) -> None:
        bench, path = self.mixed()
        result = self.score_mixed(bench, path)
        overall = result["overall"]
        # Speech only: s1 2/14, s2 1/9, s3 5/5 normalized; n1's 14 inserted characters are excluded.
        self.assertEqual(overall["normalized"]["cer"], {"errors": 8, "ref_len": 28, "cer": 8 / 28, "empty_reference_files": 2})
        self.assertEqual(overall["raw"]["cer"]["cer"], 9 / 29)
        self.assertEqual(overall["speech"], {
            "speech_item_count": 3, "vad_pass_count": 2, "vad_pass_rate": 2 / 3,
            "false_rejection_count": 1, "false_rejection_rate": 1 / 3,
            "empty_output_count": 1, "empty_output_rate": 1 / 3,
            "e2e_cer": 8 / 28, "conditional_passed_cer": 3 / 23,
        })
        self.assertEqual(overall["nonspeech"], {
            "nonspeech_item_count": 2, "nonspeech_vad_pass_count": 1, "nonspeech_vad_pass_rate": 0.5,
            "nonspeech_hallucination_count": 1, "nonspeech_hallucination_rate": 0.5,
        })
        self.assertEqual(overall["retention"], {
            "number_span_retention": 0.5, "number_hits": 1, "number_total": 2,
            "negation_retention": 0.5, "negation_hits": 1, "negation_total": 2,
        })
        speech_group, noise_group = result["groups"]
        self.assertEqual((speech_group["source"], noise_group["source"]), ("fixture", "noise"))
        self.assertEqual(speech_group["normalized"]["cer"], {"errors": 8, "ref_len": 28, "cer": 8 / 28})
        self.assertEqual(speech_group["speech"], overall["speech"])
        self.assertEqual(speech_group["nonspeech"]["nonspeech_item_count"], 0)
        self.assertIsNone(speech_group["nonspeech"]["nonspeech_hallucination_rate"])
        # A non-speech-only group keeps the empty-reference convention.
        self.assertEqual(noise_group["normalized"]["cer"], {"errors": 14, "ref_len": 0, "cer": 1.0})
        self.assertEqual(noise_group["speech"]["speech_item_count"], 0)
        for key in ("vad_pass_rate", "false_rejection_rate", "empty_output_rate", "e2e_cer", "conditional_passed_cer"):
            self.assertIsNone(noise_group["speech"][key])
        self.assertEqual(noise_group["nonspeech"]["nonspeech_hallucination_rate"], 0.5)
        self.assertIsNone(noise_group["retention"]["number_span_retention"])

    def test_speech_summary_edge_cases(self) -> None:
        opts = self.options()
        rows = [dict(score_asr._manifest_metrics("あいう", "", "ja-JP", opts), is_speech=True, hypothesis="", vad_rejected=True)]
        speech = score_asr._aggregate_manifest(rows)["speech"]
        self.assertEqual((speech["vad_pass_count"], speech["false_rejection_rate"]), (0, 1.0))
        self.assertEqual(speech["e2e_cer"], 1.0)
        self.assertIsNone(speech["conditional_passed_cer"])
        # Punctuation-only output is still a hallucination; whitespace-only output is not.
        for hypothesis, expected in (("。", 1), (" \n", 0)):
            row = dict(score_asr._manifest_metrics("", hypothesis, "ja-JP", opts), is_speech=False, hypothesis=hypothesis)
            self.assertEqual(score_asr._aggregate_manifest([row])["nonspeech"]["nonspeech_hallucination_count"], expected)
        # Rows without the new fields (older callers) fall back to the reference length and edit counts.
        legacy = [score_asr._manifest_metrics("", "x", "en-US", opts), score_asr._manifest_metrics("ab", "ab", "en-US", opts)]
        aggregate = score_asr._aggregate_manifest(legacy)
        self.assertEqual(aggregate["nonspeech"]["nonspeech_hallucination_count"], 1)
        self.assertEqual(aggregate["speech"]["speech_item_count"], 1)
        self.assertEqual(aggregate["speech"]["empty_output_count"], 0)
        self.assertEqual(aggregate["normalized"]["cer"]["cer"], 0.0)

    def test_number_and_negation_surface_extraction(self) -> None:
        self.assertEqual(score_asr.number_spans("合計１，２３４．５円と12:30、3."), ["1234.5", "12:30", "3"])
        self.assertEqual(score_asr.number_spans("1,000円と1000円と3,14と1,0000"), ["1000", "1000", "3,14", "1,0000"])
        self.assertEqual(score_asr.number_spans("数字なし"), [])
        self.assertEqual(score_asr.negation_markers("行かなかった。 食べ　ませんでした じゃない、ではない ない"),
                         ["なかった", "ませんでした", "じゃない", "ではない", "ない"])
        self.assertEqual(score_asr.negation_markers("行きません"), ["ません"])
        self.assertEqual(score_asr.retention_counts("2と2と3", "2と3と3"),
                         {"number_hits": 2, "number_total": 3, "negation_hits": 0, "negation_total": 0})
        self.assertEqual(score_asr.retention_counts("ありません、ない", "ありませんでした"),
                         {"number_hits": 0, "number_total": 0, "negation_hits": 0, "negation_total": 2})

    def test_mixed_markdown_reports_speech_nonspeech_and_retention(self) -> None:
        bench, path = self.mixed()
        markdown = score_asr.render_manifest_markdown(self.score_mixed(bench, path))
        self.assertIn("## Speech, non-speech and retention", markdown)
        self.assertIn("| **overall** | 3 | 66.67 | 33.33 | 33.33 | 28.57 | 13.04 | 50.00 (1/2) | 50.00 (1/2) | 2 | 50.00 | 50.00 |",
                      markdown)
        self.assertIn("| noise / ja-JP | 0 | n/a | n/a | n/a | n/a | n/a | n/a (0/0) | n/a (0/0) | 2 | 50.00 | 50.00 |", markdown)

    @staticmethod
    def paired_row(item_id: str, errors: int, ref_len: int = 5, *, rejected: bool = False,
                   speaker: str | None = None, speech: bool = True) -> dict:
        row = {"id": item_id, "is_speech": speech, "vad_rejected": rejected,
               "normalized": {"cer": {"errors": errors, "ref_len": ref_len, "cer": errors / ref_len if ref_len else 0.0}}}
        if speaker is not None:
            row["speaker"] = speaker
        return row

    def test_paired_utterance_comparison_and_constant_bootstrap(self) -> None:
        current = [self.paired_row(f"u{i}", 1, 4) for i in range(10)]
        baseline = [self.paired_row(f"u{i}", 0, 4) for i in range(10)]
        current += [self.paired_row("only-current", 0), self.paired_row("noise", 3, 0, speech=False)]
        baseline += [self.paired_row("only-baseline", 0), self.paired_row("noise", 0, 0, speech=False)]
        utterance = score_asr.compare_paired(current, baseline)["utterance"]
        self.assertEqual({key: utterance[key] for key in (
            "paired_count", "current_only_count", "baseline_only_count", "improved_count", "worsened_count", "unchanged_count")},
            {"paired_count": 10, "current_only_count": 1, "baseline_only_count": 1,
             "improved_count": 0, "worsened_count": 10, "unchanged_count": 0})
        self.assertEqual(utterance["normalized_cer_delta"], 0.25)
        self.assertEqual(utterance["mean_per_utterance_cer_delta"], 0.25)
        self.assertEqual(utterance["false_rejection_rate_delta"], 0.0)
        self.assertEqual(utterance["bootstrap"], {
            "normalized_cer_delta": {"ci_low": 0.25, "ci_high": 0.25, "b": 2000, "seed": 20261214},
            "false_rejection_rate_delta": {"ci_low": 0.0, "ci_high": 0.0, "b": 2000, "seed": 20261214},
        })
        self.assertNotIn("speaker", score_asr.compare_paired(current, baseline))

    def test_paired_bootstrap_is_seeded_and_follows_the_documented_protocol(self) -> None:
        current, baseline = [], []
        for i in range(24):
            current.append(self.paired_row(f"u{i:02d}", i % 3, 6, rejected=i % 8 == 0))
            baseline.append(self.paired_row(f"u{i:02d}", (i + 1) % 3, 6, rejected=i % 6 == 0))
        first = score_asr.compare_paired(current, baseline)["utterance"]
        second = score_asr.compare_paired(list(reversed(current)), baseline)["utterance"]
        self.assertEqual(first, second)
        for metric in ("normalized_cer_delta", "false_rejection_rate_delta"):
            ci = first["bootstrap"][metric]
            self.assertEqual((ci["b"], ci["seed"]), (score_asr.BOOTSTRAP_RESAMPLES, score_asr.BOOTSTRAP_SEED))
            self.assertLess(ci["ci_low"], ci["ci_high"])
            self.assertLessEqual(ci["ci_low"], first[metric])
            self.assertGreaterEqual(ci["ci_high"], first[metric])
        # B=2000 resamples of N utterances drawn with random.Random(20261214).choices, sorted by id;
        # 2.5th/97.5th percentiles by linear interpolation.
        units = sorted((row["id"], row["normalized"]["cer"]["errors"], int(row["vad_rejected"])) for row in current)
        before = {row["id"]: (row["normalized"]["cer"]["errors"], int(row["vad_rejected"])) for row in baseline}
        pairs = [(errors, rejected, *before[item_id]) for item_id, errors, rejected in units]
        rng = random.Random(20261214)
        deltas = []
        for _ in range(2000):
            sample = rng.choices(pairs, k=len(pairs))
            deltas.append(sum(p[0] for p in sample) / (6 * len(sample)) - sum(p[2] for p in sample) / (6 * len(sample)))
        deltas.sort()
        rank = 1999 * 0.025
        low = int(rank)
        expected = deltas[low] + (deltas[low + 1] - deltas[low]) * (rank - low)
        self.assertAlmostEqual(first["bootstrap"]["normalized_cer_delta"]["ci_low"], expected, places=12)

    def test_paired_speaker_cluster_bootstrap(self) -> None:
        current = [self.paired_row(f"a{i}", 0, speaker="a") for i in range(3)]
        baseline = [self.paired_row(f"a{i}", 1, speaker="a") for i in range(3)]
        current += [self.paired_row("b0", 1, speaker="b", rejected=True), self.paired_row("b1", 1, speaker="b")]
        baseline += [self.paired_row("b0", 0, speaker="b"), self.paired_row("b1", 0, speaker="b")]
        current += [self.paired_row("c0", 1, speaker="c"), self.paired_row("anonymous", 2)]
        baseline += [self.paired_row("c0", 1, speaker="c"), self.paired_row("anonymous", 2)]
        paired = score_asr.compare_paired(current, baseline)
        self.assertEqual(paired["utterance"]["paired_count"], 7)
        speaker = paired["speaker"]
        self.assertEqual({key: speaker[key] for key in (
            "speaker_count", "unattributed_count", "improved_speakers", "worsened_speakers", "unchanged_speakers")},
            {"speaker_count": 3, "unattributed_count": 1, "improved_speakers": 1, "worsened_speakers": 1, "unchanged_speakers": 1})
        self.assertAlmostEqual(speaker["normalized_cer_delta"], 3 / 30 - 4 / 30)
        self.assertAlmostEqual(speaker["false_rejection_rate_delta"], 1 / 6)
        self.assertEqual(set(speaker["per_speaker"]), {"a", "b", "c"})
        self.assertAlmostEqual(speaker["per_speaker"]["a"]["normalized_cer_delta"], -0.2)
        self.assertEqual(speaker["per_speaker"]["b"]["paired_count"], 2)
        self.assertEqual(speaker["per_speaker"]["b"]["false_rejection_rate_delta"], 0.5)
        self.assertEqual(speaker["per_speaker"]["c"]["normalized_cer_delta"], 0.0)
        cer_ci = speaker["bootstrap"]["normalized_cer_delta"]
        frr_ci = speaker["bootstrap"]["false_rejection_rate_delta"]
        self.assertEqual((cer_ci["b"], cer_ci["seed"], frr_ci["b"], frr_ci["seed"]), (2000, 20261214, 2000, 20261214))
        # Pooling whole speakers keeps every resample within the per-speaker extremes.
        self.assertTrue(-0.2 - 1e-12 <= cer_ci["ci_low"] <= cer_ci["ci_high"] <= 0.2 + 1e-12)
        self.assertTrue(0.0 <= frr_ci["ci_low"] <= frr_ci["ci_high"] <= 0.5)
        self.assertEqual(score_asr.compare_paired(current, baseline), paired)

    def test_baseline_with_rows_adds_paired_comparison_and_markdown(self) -> None:
        bench, path = self.mixed()
        result = self.score_mixed(bench, path)
        previous = copy.deepcopy(result)
        for row in previous["rows"]:
            if row["id"] == "s3":
                row["vad_rejected"] = False
                row["normalized"]["cer"].update(errors=1, cer=0.2)
        comparison = score_asr.compare_baseline(result, previous)
        utterance = comparison["paired"]["utterance"]
        self.assertEqual((utterance["paired_count"], utterance["worsened_count"], utterance["unchanged_count"]), (3, 1, 2))
        self.assertAlmostEqual(utterance["normalized_cer_delta"], 8 / 28 - 4 / 28)
        self.assertAlmostEqual(utterance["false_rejection_rate_delta"], 1 / 3)
        self.assertEqual(comparison["paired"]["speaker"]["speaker_count"], 2)
        self.assertEqual(comparison["overall"]["normalized"]["cer"], 0)
        markdown = score_asr.render_baseline_markdown(comparison)
        self.assertIn("### Paired speech items", markdown)
        self.assertIn("utterances: 3 paired; improved 0, worsened 1, unchanged 2", markdown)
        self.assertIn("B=2000, seed=20261214", markdown)
        self.assertIn("speaker cluster bootstrap", markdown)

    def test_legacy_baselines_without_rows_still_compare(self) -> None:
        bench, path = self.mixed()
        result = self.score_mixed(bench, path)
        legacy = copy.deepcopy(result)
        del legacy["rows"]
        for aggregate in [legacy["overall"], *legacy["groups"]]:
            for key in ("speech", "nonspeech", "retention"):
                del aggregate[key]
        comparison = score_asr.compare_baseline(result, legacy)
        self.assertNotIn("paired", comparison)
        self.assertEqual(comparison["overall"]["normalized"]["cer"], 0)
        self.assertNotIn("Paired speech items", score_asr.render_baseline_markdown(comparison))
        legacy["rows"] = None
        self.assertNotIn("paired", score_asr.compare_baseline(result, legacy))

    def test_malformed_baseline_rows_raise_value_error_and_exit_two(self) -> None:
        bench, path = self.mixed()
        result = self.score_mixed(bench, path)
        bench_path = self.root / "mixed-bench.json"
        bench_path.write_text(json.dumps(bench, ensure_ascii=False), encoding="utf-8")
        baseline_path = self.root / "bad-rows.json"
        cases = []
        for mutate in (
            lambda data: data.update(rows={}),
            lambda data: data["rows"].append("bad"),
            lambda data: data["rows"].append({"id": "s1", "normalized": data["rows"][0]["normalized"]}),
            lambda data: data["rows"][0].pop("id"),
            lambda data: data["rows"][0].pop("normalized"),
            lambda data: data["rows"][0]["normalized"].update(cer=None),
            lambda data: data["rows"][0]["normalized"]["cer"].update(errors=-1),
            lambda data: data["rows"][0]["normalized"]["cer"].update(ref_len=1.5),
        ):
            data = copy.deepcopy(result)
            mutate(data)
            cases.append(data)
        for data in cases:
            with self.subTest(rows=data["rows"]):
                with self.assertRaisesRegex(ValueError, "baseline score JSON has invalid rows"):
                    score_asr.compare_baseline(result, data)
                baseline_path.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")
                status, _, stderr = self.cli("--bench", str(bench_path), "--manifest", str(path), "--baseline", str(baseline_path))
                self.assertEqual(status, 2)
                self.assertIn("baseline score JSON has invalid rows", stderr)
                self.assertNotIn("Traceback", stderr)

    def test_invalid_cli_and_existing_pair_bench_defaults(self) -> None:
        for flags in (("--manifest", str(self.path)), ("--csv", "new.csv"), ("--baseline", "old.json"), ("--bench", "x")):
            self.assertEqual(self.cli(*flags)[0], 2)
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            score_asr.parse_args(["--manifest", str(self.path), "--ref", "ref.json"])
        status, stdout, _ = self.cli("--hyp", "hello world", "--ref", "Hello, World!", "--json")
        self.assertEqual(status, 0)
        self.assertEqual(json.loads(stdout)["wer"]["wer"], 0)
        self.assertEqual(self.cli("--self-test")[0], 0)
        refs = {"en.wav": "Hello, WORLD!"}
        legacy = score_asr.score_bench(self.bench, refs, self.options())
        self.assertEqual(legacy["overall"]["wer"], 0)
        self.assertEqual(legacy["rows"][0]["n_samples"], 3)
        self.assertEqual(score_asr.compare_baseline(legacy, legacy)["overall"], {"cer": 0, "wer": 0})


if __name__ == "__main__":
    unittest.main()
