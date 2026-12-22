#!/usr/bin/env python3
"""Clean training audio for ``haas_weight_space.py`` (Issue #131), from archives already downloaded.

Only the ``dev`` pool of each source is used. Items of any evaluation manifest,
and every sentence spoken in a holdout manifest, are left out. ``open`` holds
FLEURS (CC BY 4.0); ``jvs`` holds JVS parallel100, for
local personal use only. Audio stays under ``bench_data/``.
"""
from __future__ import annotations

import argparse
import json
import tarfile
import unicodedata
import zipfile
from pathlib import Path

try:
    from scripts.bench_data import assign_pool
except ImportError:  # run as a script
    from bench_data import assign_pool


def key(text: str) -> str:
    return "".join(c for c in unicodedata.normalize("NFKC", text) if c.isalnum())


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--data", type=Path, default=Path("bench_data"))
    parser.add_argument("--output", type=Path, required=True, help="new folder")
    args = parser.parse_args()
    if args.output.exists():
        raise SystemExit(f"refusing to overwrite {args.output}")
    used_ids, holdout_texts, holdout_scripts = set(), set(), set()
    for path in (args.data / "manifests").glob("*.json"):
        document = json.loads(path.read_text(encoding="utf-8"))
        for item in document.get("items", []):
            used_ids.add((item.get("source"), item.get("item_id")))
            if item.get("pool") == "holdout":
                holdout_texts.add(key(item["reference"]))
                holdout_scripts.add(str(item.get("item_id")).split("-", 1)[-1])
    counts: dict[str, int] = {}

    def save(group: str, name: str, data: bytes) -> None:
        folder = args.output / group
        folder.mkdir(parents=True, exist_ok=True)
        (folder / name).write_bytes(data)
        counts[group] = counts.get(group, 0) + 1

    downloads = args.data / "downloads"
    fleurs = {}
    for line in (downloads / "fleurs/ja_jp/test.tsv").read_text(encoding="utf-8").splitlines():
        group, name, raw = line.split("\t")[:3]
        if assign_pool("fleurs", group) == "dev" and ("fleurs", Path(name).stem) not in used_ids and key(raw) not in holdout_texts:
            fleurs[name] = True
    with tarfile.open(downloads / "fleurs/ja_jp/test.tar.gz") as archive:
        for member in archive:
            if Path(member.name).name in fleurs:
                save("open", "fleurs-" + Path(member.name).name, archive.extractfile(member).read())

    with zipfile.ZipFile(downloads / "jvs/ver1/jvs_ver1.zip") as archive:
        names = archive.namelist()
        for name in names:
            parts = name.split("/")
            if not name.endswith(".wav") or "parallel100" not in parts:
                continue
            speaker, script = parts[-4], Path(name).stem
            if assign_pool("jvs", speaker) == "dev" and script not in holdout_scripts and ("jvs", f"{speaker}-{script}") not in used_ids:
                save("jvs", f"{speaker}-{script}.wav", archive.read(name))
    print(json.dumps(counts))


if __name__ == "__main__":
    main()
