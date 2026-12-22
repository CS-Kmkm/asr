from __future__ import annotations

import argparse
import contextlib
import importlib.util
import io
import json
import struct
import sys
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[2] / "scripts"
HAS_NUMPY = importlib.util.find_spec("numpy") is not None
HAS_TORCH = HAS_NUMPY and importlib.util.find_spec("torch") is not None


def load(name: str):  # noqa: ANN201
    with mock.patch.object(sys, "path", [str(SCRIPTS), *sys.path]):
        spec = importlib.util.spec_from_file_location(f"{name}_under_test", SCRIPTS / f"{name}.py")
        module = importlib.util.module_from_spec(spec)
        sys.modules[spec.name] = module
        spec.loader.exec_module(module)
    return module


def write_gguf(path: Path, tensors: list[tuple[str, tuple[int, ...], int, bytes]]) -> None:
    def string(text: str) -> bytes:
        return struct.pack("<Q", len(text.encode())) + text.encode()

    head = b"GGUF" + struct.pack("<IQQ", 3, len(tensors), 2)
    head += string("general.name") + struct.pack("<I", 8) + string("test")
    head += string("tokens") + struct.pack("<IIQ", 9, 8, 2) + string("あ") + string("い")
    data = b""
    for name, shape, kind, payload in tensors:
        head += string(name) + struct.pack("<I", len(shape)) + b"".join(struct.pack("<Q", n) for n in reversed(shape))
        head += struct.pack("<IQ", kind, len(data))
        data += payload + bytes(-len(payload) % 32)
    path.write_bytes(head + bytes(-len(head) % 32) + data)


@unittest.skipUnless(HAS_TORCH, "requires torch and numpy")
class WeightSpaceTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        import numpy
        import torch

        cls.np, cls.torch, cls.ws = numpy, torch, load("haas_weight_space")

    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)

    def test_q8_0_uses_ggml_blocks_and_rounds_half_away_from_zero(self) -> None:
        np = self.np
        values = np.zeros((2, 32), np.float32)
        values[0, :5] = [127, -127, 2.5, -2.5, 0.4]
        encoded = self.ws.encode_tensor(values, self.ws.Q8_0)
        self.assertEqual(len(encoded), 2 * 34)
        self.assertEqual(np.frombuffer(encoded, "<f2", 1)[0], 1.0)
        self.assertEqual(np.frombuffer(encoded, np.int8, 5, 2).tolist(), [127, -127, 3, -3, 0])
        self.assertEqual(encoded[34:], bytes(34))
        with self.assertRaises(ValueError):
            self.ws.encode_tensor(values, 2)

    def test_low_mel_columns_are_the_inputs_centred_on_those_bins(self) -> None:
        columns = self.ws.low_mel_columns(25)
        self.assertEqual(len(columns), 4 * 256)
        self.assertEqual(sorted(set((columns % 16).tolist())), [0, 1, 2, 3])

    def export(self, name: str = "sub.out.weight", output: str = "merged.gguf") -> Path:
        np, ws = self.np, self.ws
        rng = np.random.default_rng(0)
        weight = rng.standard_normal((4, 32)).astype(np.float16)
        other = rng.standard_normal((2, 32)).astype(np.float16)
        source, base = self.root / "f16.gguf", self.root / "q8.gguf"
        write_gguf(source, [(name, (4, 32), ws.F16, weight.tobytes()), ("pred.x", (2, 32), ws.F16, other.tobytes())])
        write_gguf(base, [(name, (4, 32), ws.Q8_0, ws.encode_tensor(weight, ws.Q8_0)),
                          ("pred.x", (2, 32), ws.Q8_0, ws.encode_tensor(other, ws.Q8_0))])
        delta = self.root / "delta.pt"
        self.torch.save({"delta": {name: self.torch.ones(4, 32)}}, delta)
        self.expected = weight.astype(np.float32) + 0.5
        with contextlib.redirect_stdout(io.StringIO()):
            ws.command_export(argparse.Namespace(model=source, base=base, delta=[f"{delta}=0.75", f"{delta}=-0.25"],
                                                 output=self.root / output))
        return self.root / output

    def test_export_replaces_only_the_merged_tensor(self) -> None:
        ws = self.ws
        output = self.export()
        merged, base = output.read_bytes(), (self.root / "q8.gguf").read_bytes()
        self.assertEqual(len(merged), len(base))
        file = ws.Gguf(output)
        shape, kind, offset = file.tensors["sub.out.weight"]
        self.assertEqual((shape, kind, file.fields["tokens"]), ((4, 32), ws.Q8_0, ["あ", "い"]))
        self.assertEqual(merged[offset:offset + 4 * 34], ws.encode_tensor(self.expected, ws.Q8_0))
        self.assertEqual(merged[:offset], base[:offset])
        self.assertEqual(merged[offset + 4 * 34:], base[offset + 4 * 34:])
        file.data.close()

    def test_export_refuses_the_prediction_network_and_existing_files(self) -> None:
        with self.assertRaisesRegex(SystemExit, "must stay frozen"):
            self.export("pred.embed.weight", "frozen.gguf")
        self.assertFalse((self.root / "frozen.gguf").exists())
        kept = self.root / "kept.gguf"
        kept.write_bytes(b"trained")
        with self.assertRaisesRegex(SystemExit, "refusing to overwrite"):
            self.export(output="kept.gguf")
        self.assertEqual(kept.read_bytes(), b"trained")


@unittest.skipUnless(HAS_NUMPY, "requires numpy")
class ComparisonTests(unittest.TestCase):
    def test_paired_delta_covers_items_that_both_front_ends_passed(self) -> None:
        module = load("eval_haas_weights")

        def result(front_end: str, rows: list[tuple[bool, int]]) -> dict:
            return {"condition": "c", "front_end": front_end, "model": "m", "rows": [
                {"id": str(i), "speaker": f"s{i % 2}", "passed": passed, "errors": errors, "length": 10,
                 "text": "x", "gain": 1.0, "peak": 0.5} for i, (passed, errors) in enumerate(rows)]}

        baseline = result("quiet_whisper", [(True, 4), (True, 2), (False, 10)])
        candidate = result("quiet_whisper_v2", [(True, 1), (True, 2), (True, 0)])
        out = module.compare(baseline, candidate)
        self.assertEqual((out["conditional"]["items"], out["conditional"]["delta_pt"]), (2, -15.0))
        self.assertEqual((out["e2e"]["items"], out["e2e"]["delta_pt"]), (3, round(-1300 / 30, 3)))
        self.assertEqual(module.compare(baseline, candidate), out)
        self.assertEqual(module.aggregate(baseline)["cer_conditional"], 30.0)

    def test_results_made_from_other_inputs_are_not_reused(self) -> None:
        module = load("eval_haas_weights")
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "run.json"
            path.write_text(json.dumps({"inputs": {"model": "a"}, "rows": []}), encoding="utf-8")
            self.assertEqual(module.reuse(path, {"model": "a"})["rows"], [])
            with self.assertRaisesRegex(SystemExit, "other inputs"):
                module.reuse(path, {"model": "b"})


class TrainingPoolTests(unittest.TestCase):
    def test_holdout_speakers_and_sentences_never_enter_the_pool(self) -> None:
        module = load("build_weight_space_pool")
        speakers = [f"jvs{n:03d}" for n in range(1, 40)]
        dev = [s for s in speakers if module.assign_pool("jvs", s) == "dev"]
        held = [s for s in speakers if s not in dev]
        self.assertTrue(dev and held)
        with tempfile.TemporaryDirectory() as folder:
            data = Path(folder)
            (data / "manifests").mkdir()
            (data / "downloads/jvs/ver1").mkdir(parents=True)
            items = [{"source": "jvs", "item_id": f"{held[0]}-S_01", "pool": "holdout", "reference": "あ"},
                     {"source": "jvs", "item_id": f"{dev[0]}-S_02", "pool": "dev", "reference": "い"}]
            (data / "manifests/m.json").write_text(json.dumps({"items": items}), encoding="utf-8")
            with zipfile.ZipFile(data / "downloads/jvs/ver1/jvs_ver1.zip", "w") as archive:
                for speaker in (dev[0], dev[1], held[0]):
                    for script in ("S_01", "S_02", "S_03"):
                        archive.writestr(f"jvs_ver1/{speaker}/parallel100/wav24kHz16bit/{script}.wav", b"x")
            fleurs = data / "downloads/fleurs/ja_jp"
            fleurs.mkdir(parents=True)
            (fleurs / "test.tsv").write_text("", encoding="utf-8")
            tarfile.open(fleurs / "test.tar.gz", "w:gz").close()
            output = data / "pool"
            arguments = ["x", "--data", folder, "--output", str(output)]
            with mock.patch.object(sys, "argv", arguments), contextlib.redirect_stdout(io.StringIO()):
                module.main()
                self.assertEqual({p.stem for p in (output / "jvs").iterdir()},
                                 {f"{dev[0]}-S_03", f"{dev[1]}-S_02", f"{dev[1]}-S_03"})
                with self.assertRaisesRegex(SystemExit, "refusing to overwrite"):
                    module.main()


if __name__ == "__main__":
    unittest.main()
