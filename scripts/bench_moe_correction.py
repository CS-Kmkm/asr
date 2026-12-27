#!/usr/bin/env python3
"""Controlled local MoE correction LLM benchmark harness.

Launches ``llama-server.exe`` for one GGUF model at a time, fronts it with a
transparent streaming localhost proxy to record per-request wall latency,
TTFT, and llama.cpp timings (tok/s) without modifying the application's own
``correction_eval`` binary, polls GPU VRAM (``nvidia-smi``) and server RSS,
scores the resulting outputs with ``scripts/eval_correction.py``, and shuts
down ``llama-server.exe`` cleanly.

Uses only the Python standard library.
"""
from __future__ import annotations

import argparse
import ctypes
import http.client
import http.server
import json
import math
import os
import statistics
import subprocess
import sys
import shutil
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
from collections import Counter
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_DATASET = ROOT / "docs" / "eval_set" / "correction" / "correction-offline-v1.json"
DEFAULT_LLAMA_SERVER = Path(shutil.which("llama-server") or "llama-server")


# ---------------------------------------------------------------------------
# Windows process memory (RSS) helper via Win32 GetProcessMemoryInfo
# ---------------------------------------------------------------------------


class _PROCESS_MEMORY_COUNTERS(ctypes.Structure):
    _fields_ = [
        ("cb", ctypes.c_ulong),
        ("PageFaultCount", ctypes.c_ulong),
        ("PeakWorkingSetSize", ctypes.c_size_t),
        ("WorkingSetSize", ctypes.c_size_t),
        ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPagedPoolUsage", ctypes.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
        ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
        ("PagefileUsage", ctypes.c_size_t),
        ("PeakPagefileUsage", ctypes.c_size_t),
    ]


def get_process_rss_mib(pid: int) -> tuple[float | None, float | None]:
    """Return (current_rss_mib, peak_rss_mib) for a Windows process."""
    if os.name != "nt":
        return None, None
    PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
    PROCESS_VM_READ = 0x0010
    kernel32 = ctypes.windll.kernel32
    psapi = ctypes.windll.psapi
    handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, False, pid)
    if not handle:
        handle = kernel32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not handle:
        return None, None
    try:
        counters = _PROCESS_MEMORY_COUNTERS()
        counters.cb = ctypes.sizeof(_PROCESS_MEMORY_COUNTERS)
        ok = psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb)
        if not ok:
            return None, None
        mib = 1024.0 * 1024.0
        return counters.WorkingSetSize / mib, counters.PeakWorkingSetSize / mib
    finally:
        kernel32.CloseHandle(handle)


def query_gpu_vram_mib() -> tuple[int | None, int | None, int | None]:
    """Return (used_mib, total_mib, gpu_util_pct) from nvidia-smi."""
    try:
        out = subprocess.check_output(
            [
                "nvidia-smi",
                "--query-gpu=memory.used,memory.total,utilization.gpu",
                "--format=csv,noheader,nounits",
            ],
            text=True,
            timeout=5,
            stderr=subprocess.DEVNULL,
        ).strip()
        first = out.splitlines()[0]
        parts = [int(x.strip()) for x in first.split(",")]
        return parts[0], parts[1], parts[2]
    except Exception:
        return None, None, None


class ResourceMonitor:
    def __init__(self, pids: int | list[int] | None, interval_s: float = 0.25) -> None:
        if pids is None:
            self.pids: list[int] = []
        elif isinstance(pids, int):
            self.pids = [pids]
        else:
            self.pids = [p for p in pids if p > 0]
        self.interval_s = interval_s
        self.samples: list[dict[str, Any]] = []
        self._stop = threading.Event()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> None:
        self._thread.start()

    def stop(self) -> None:
        self._stop.set()
        self._thread.join(timeout=5)

    def _run(self) -> None:
        while not self._stop.is_set():
            vram_used, vram_total, gpu_util = query_gpu_vram_mib()
            rss_cur_sum = 0.0
            rss_peak_sum = 0.0
            got_rss = False
            for pid in self.pids:
                rc, rp = get_process_rss_mib(pid)
                if rc is not None:
                    rss_cur_sum += rc
                    got_rss = True
                if rp is not None:
                    rss_peak_sum += rp
                    got_rss = True
            self.samples.append(
                {
                    "ts": time.time(),
                    "vram_used_mib": vram_used,
                    "vram_total_mib": vram_total,
                    "gpu_util_pct": gpu_util,
                    "rss_mib": round(rss_cur_sum, 2) if got_rss else None,
                    "peak_rss_mib": round(rss_peak_sum, 2) if got_rss else None,
                }
            )
            self._stop.wait(self.interval_s)


# ---------------------------------------------------------------------------
# Transparent streaming reverse proxy to capture exact wall/TTFT/timings
# ---------------------------------------------------------------------------


class ProxyMetrics:
    def __init__(self) -> None:
        self._lock = threading.Lock()
        self.records: list[dict[str, Any]] = []
        self.system_prompts: list[str] = []
        self.active = False

    def reset(self, active: bool = True) -> None:
        with self._lock:
            self.records = []
            self.active = active

    def record_system_prompt(self, text: str) -> None:
        with self._lock:
            if text and text not in self.system_prompts:
                self.system_prompts.append(text)

    def get_system_prompts(self) -> list[str]:
        with self._lock:
            return list(self.system_prompts)

    def add(self, rec: dict[str, Any]) -> None:
        with self._lock:
            if self.active:
                self.records.append(rec)

    def snapshot(self) -> list[dict[str, Any]]:
        with self._lock:
            return list(self.records)


def make_proxy_server(
    listen_port: int,
    target_port: int,
    metrics: ProxyMetrics,
    target_host: str = "127.0.0.1",
) -> http.server.ThreadingHTTPServer:
    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, fmt: str, *args: Any) -> None:
            return

        def do_GET(self) -> None:
            conn = http.client.HTTPConnection(target_host, target_port, timeout=120)
            try:
                conn.request("GET", self.path)
                resp = conn.getresponse()
                body = resp.read()
                self.send_response(resp.status, resp.reason)
                for k, v in resp.getheaders():
                    if k.lower() in ("transfer-encoding", "connection", "content-length"):
                        continue
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(body)))
                self.send_header("Connection", "close")
                self.end_headers()
                self.wfile.write(body)
            finally:
                conn.close()

        def do_POST(self) -> None:
            length = int(self.headers.get("Content-Length", "0"))
            raw_body = self.rfile.read(length) if length > 0 else b""
            if self.path.endswith("/chat/completions") and raw_body:
                try:
                    req_obj = json.loads(raw_body.decode("utf-8", errors="replace"))
                    msgs = req_obj.get("messages") if isinstance(req_obj, dict) else None
                    if isinstance(msgs, list) and msgs and isinstance(msgs[0], dict) and msgs[0].get("role") == "system":
                        content = msgs[0].get("content")
                        if isinstance(content, str):
                            metrics.record_system_prompt(content)
                except Exception:
                    pass
            t0 = time.perf_counter()
            ttft_ms: float | None = None
            timings: dict[str, Any] | None = None
            usage: dict[str, Any] | None = None
            prefix_state: dict[str, Any] | None = None
            content_chars = 0
            status_code = 0

            conn = http.client.HTTPConnection(target_host, target_port, timeout=300)
            try:
                fwd_headers = {
                    "Content-Type": self.headers.get("Content-Type", "application/json"),
                    "Content-Length": str(len(raw_body)),
                    "Connection": "close",
                }
                conn.request("POST", self.path, body=raw_body, headers=fwd_headers)
                resp = conn.getresponse()
                status_code = resp.status
                is_sse = "text/event-stream" in (resp.getheader("Content-Type") or "").lower()

                self.send_response(resp.status, resp.reason)
                for k, v in resp.getheaders():
                    if k.lower() in ("transfer-encoding", "connection", "content-length"):
                        continue
                    self.send_header(k, v)
                if is_sse:
                    self.send_header("Connection", "close")
                    self.end_headers()
                    buf = b""
                    while True:
                        line = resp.readline()
                        if not line:
                            break
                        try:
                            self.wfile.write(line)
                            self.wfile.flush()
                        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
                            break
                        if line.startswith(b"data:"):
                            payload = line[5:].strip()
                            if payload and payload != b"[DONE]":
                                try:
                                    obj = json.loads(payload.decode("utf-8", errors="replace"))
                                    if isinstance(obj, dict):
                                        if "timings" in obj and isinstance(obj["timings"], dict):
                                            timings = obj["timings"]
                                        if "usage" in obj and isinstance(obj["usage"], dict):
                                            usage = obj["usage"]
                                        if "prefix_state" in obj and isinstance(obj["prefix_state"], dict):
                                            prefix_state = obj["prefix_state"]
                                        choices = obj.get("choices") or []
                                        if choices and isinstance(choices[0], dict):
                                            delta = choices[0].get("delta") or {}
                                            piece = delta.get("content")
                                            if piece:
                                                if ttft_ms is None:
                                                    ttft_ms = (time.perf_counter() - t0) * 1000.0
                                                content_chars += len(piece)
                                except Exception:
                                    pass
                else:
                    body = resp.read()
                    self.send_header("Content-Length", str(len(body)))
                    self.send_header("Connection", "close")
                    self.end_headers()
                    self.wfile.write(body)
                    try:
                        obj = json.loads(body.decode("utf-8", errors="replace"))
                        if isinstance(obj, dict):
                            timings = obj.get("timings")
                            usage = obj.get("usage")
                            prefix_state = obj.get("prefix_state")
                    except Exception:
                        pass
            except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError, http.client.HTTPException, OSError):
                pass
            finally:
                conn.close()

            wall_ms = (time.perf_counter() - t0) * 1000.0
            rec: dict[str, Any] = {
                "path": self.path,
                "status": status_code,
                "wall_ms": round(wall_ms, 2),
                "ttft_ms": round(ttft_ms, 2) if ttft_ms is not None else None,
                "content_chars": content_chars,
                "timings": timings,
                "usage": usage,
            }
            if prefix_state is not None:
                rec["prefix_state"] = prefix_state
            metrics.add(rec)

    return http.server.ThreadingHTTPServer(("127.0.0.1", listen_port), Handler)


def percentile(values: list[float], p: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    if len(ordered) == 1:
        return round(ordered[0], 2)
    rank = (p / 100.0) * (len(ordered) - 1)
    lo = int(math.floor(rank))
    hi = int(math.ceil(rank))
    if lo == hi:
        return round(ordered[lo], 2)
    frac = rank - lo
    return round(ordered[lo] + frac * (ordered[hi] - ordered[lo]), 2)


def wait_for_health(port: int, proc: subprocess.Popen[bytes], timeout_s: float = 240.0) -> float:
    t0 = time.perf_counter()
    url = f"http://127.0.0.1:{port}/health"
    while True:
        if proc.poll() is not None:
            raise RuntimeError(f"llama-server exited early with code {proc.returncode}")
        try:
            with urllib.request.urlopen(url, timeout=2) as resp:
                if resp.status == 200:
                    return (time.perf_counter() - t0) * 1000.0
        except Exception:
            pass
        if time.perf_counter() - t0 > timeout_s:
            raise TimeoutError(f"llama-server did not become healthy within {timeout_s}s")
        time.sleep(0.5)


def run_correction_eval(
    eval_exe: Path | None,
    dataset: Path,
    settings_path: Path,
    out_jsonl: Path,
    cases: list[str] | None = None,
) -> None:
    if eval_exe and eval_exe.exists():
        cmd = [str(eval_exe)]
    else:
        cmd = [
            os.environ.get("CARGO", "cargo"),
            "run",
            "--quiet",
            "--manifest-path",
            str(ROOT / "src-tauri" / "Cargo.toml"),
            "--example",
            "correction_eval",
            "--",
        ]
    cmd += ["--dataset", str(dataset.resolve()), "--out", str(out_jsonl.resolve()), "--settings", str(settings_path.resolve())]
    for c in cases or []:
        cmd += ["--case", c]
    subprocess.run(cmd, check=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Benchmark a local GGUF MoE model on correction-offline-v1.")
    parser.add_argument("--name", required=True, help="Model label / alias")
    parser.add_argument("--model", type=Path, default=None, help="Path to GGUF model file (required unless --external-url)")
    parser.add_argument(
        "--external-url",
        default=None,
        help="Already-running OpenAI-compatible server base URL (e.g. http://127.0.0.1:8086 for sync-strata); skips launching llama-server",
    )
    parser.add_argument(
        "--monitor-pid",
        type=int,
        action="append",
        default=[],
        help="Process PID(s) to monitor RSS for when using --external-url (repeatable)",
    )
    parser.add_argument(
        "--baseline-vram-mib",
        type=int,
        default=None,
        help="Override pre-server baseline GPU VRAM in MiB (useful with --external-url)",
    )
    parser.add_argument(
        "--prewarm-prefix-states",
        action="store_true",
        help="Register system prompts seen during warmup via POST /v1/prefix_states (sync-strata Nemotron-H)",
    )
    parser.add_argument("--llama-server", type=Path, default=DEFAULT_LLAMA_SERVER)
    parser.add_argument("--dataset", type=Path, default=DEFAULT_DATASET)
    parser.add_argument("--eval-exe", type=Path, default=ROOT / "src-tauri" / "target" / "debug" / "examples" / "correction_eval.exe")
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--ctx-size", type=int, default=4096)
    parser.add_argument("--port", type=int, default=18081)
    parser.add_argument("--proxy-port", type=int, default=18080)
    parser.add_argument("--warmup-cases", type=int, default=2)
    parser.add_argument("--extra-arg", action="append", default=[], help="Extra llama-server CLI arg (repeatable)")
    parser.add_argument("--smoke-only", action="store_true", help="Only run 2 smoke-test cases instead of full 36")
    args = parser.parse_args(argv)

    if not args.external_url and args.model is None:
        parser.error("--model is required unless --external-url is set")

    args.out_dir.mkdir(parents=True, exist_ok=True)
    dataset_data = json.loads(args.dataset.read_text(encoding="utf-8"))
    all_case_ids = [c["id"] for c in dataset_data["cases"]]

    baseline_vram, total_vram, _ = query_gpu_vram_mib()
    if args.baseline_vram_mib is not None:
        baseline_vram = args.baseline_vram_mib

    target_host = "127.0.0.1"
    target_port = args.port
    server_cmd: list[str] = []
    proc: subprocess.Popen[bytes] | None = None
    log_fh = None

    if args.external_url:
        parsed = urllib.parse.urlparse(args.external_url)
        target_host = parsed.hostname or "127.0.0.1"
        target_port = parsed.port or (443 if parsed.scheme == "https" else 80)
        print(f"[{args.name}] using external server at http://{target_host}:{target_port}", flush=True)
    else:
        server_cmd = [
            str(args.llama_server),
            "-m",
            str(args.model),
            "--host",
            "127.0.0.1",
            "--port",
            str(args.port),
            "-c",
            str(args.ctx_size),
            "-fa",
            "on",
            "-ctk",
            "q8_0",
            "-ctv",
            "q8_0",
            "--reasoning",
            "off",
            "--alias",
            args.name,
            *args.extra_arg,
        ]
        log_path = args.out_dir / "llama-server.log"
        print(f"[{args.name}] starting llama-server: {' '.join(server_cmd)}", flush=True)
        log_fh = log_path.open("wb")
        proc = subprocess.Popen(server_cmd, stdout=log_fh, stderr=subprocess.STDOUT)

    metrics = ProxyMetrics()
    proxy = make_proxy_server(args.proxy_port, target_port, metrics, target_host=target_host)
    proxy_thread = threading.Thread(target=proxy.serve_forever, daemon=True)
    proxy_thread.start()

    monitor: ResourceMonitor | None = None
    try:
        if proc is not None:
            load_ms = wait_for_health(args.port, proc)
            print(f"[{args.name}] server healthy in {load_ms:.1f} ms (pid={proc.pid})", flush=True)
            monitor = ResourceMonitor([proc.pid], interval_s=0.25)
        else:
            load_ms = 0.0
            monitor = ResourceMonitor(args.monitor_pid, interval_s=0.25)
        monitor.start()

        settings_path = args.out_dir / "settings.json"
        settings_path.write_text(
            json.dumps(
                {
                    "textCorrectionEnabled": True,
                    "correctionProvider": "local",
                    "localCorrectionBaseUrl": f"http://127.0.0.1:{args.proxy_port}/v1",
                    "localCorrectionModel": args.name,
                    "localCorrectionMaxTokens": 4096,
                },
                indent=2,
            ),
            encoding="utf-8",
        )

        # Direct page-fault / kernel warmup with generous timeout (avoids cold SSD faults hitting app deadline)
        metrics.reset(active=False)
        print(f"[{args.name}] direct model warmup (120s timeout)...", flush=True)
        try:
            warm_body = json.dumps(
                {
                    "model": args.name,
                    "messages": [
                        {"role": "system", "content": "Rewrite the transcript cleanly."},
                        {"role": "user", "content": "えーと、明日の定例会議は10時からです。"},
                    ],
                    "temperature": 0,
                    "max_tokens": 32,
                    "stream": False,
                    "chat_template_kwargs": {"enable_thinking": False},
                }
            ).encode("utf-8")
            wreq = urllib.request.Request(
                f"http://{target_host}:{target_port}/v1/chat/completions",
                data=warm_body,
                headers={"Content-Type": "application/json"},
            )
            wt0 = time.perf_counter()
            with urllib.request.urlopen(wreq, timeout=120) as wresp:
                wobj = json.loads(wresp.read().decode("utf-8", errors="replace"))
                wt = wobj.get("timings") or {}
                print(
                    f"[{args.name}] direct warmup done in {(time.perf_counter()-wt0)*1000:.0f} ms "
                    f"(prompt={wt.get('prompt_per_second')} tok/s, gen={wt.get('predicted_per_second')} tok/s)",
                    flush=True,
                )
        except Exception as e:
            print(f"[{args.name}] direct warmup warning: {e}", flush=True)

        # Warmup via app correction_eval
        warmup_ids = list(all_case_ids[: max(1, args.warmup_cases)])
        if args.prewarm_prefix_states:
            seen_modes: set[str] = set()
            for c in dataset_data["cases"]:
                mode = str(c.get("correction_mode") or "")
                if mode and mode not in seen_modes:
                    seen_modes.add(mode)
                    if c["id"] not in warmup_ids:
                        warmup_ids.append(c["id"])
        warmup_out = args.out_dir / "warmup.jsonl"
        metrics.reset(active=False)
        print(f"[{args.name}] warmup ({len(warmup_ids)} cases)...", flush=True)
        run_correction_eval(args.eval_exe, args.dataset, settings_path, warmup_out, cases=warmup_ids)

        prefix_states_registered: list[dict[str, Any]] = []
        if args.prewarm_prefix_states:
            sys_prompts = metrics.get_system_prompts()
            print(f"[{args.name}] prewarming {len(sys_prompts)} prefix state(s) via /v1/prefix_states...", flush=True)
            for idx, sp in enumerate(sys_prompts):
                ps_body = json.dumps(
                    {
                        "messages": [{"role": "system", "content": sp}],
                        "chat_template_kwargs": {"enable_thinking": False},
                        "ttl_ms": 600000,
                    },
                    ensure_ascii=False,
                ).encode("utf-8")
                ps_req = urllib.request.Request(
                    f"http://{target_host}:{target_port}/v1/prefix_states",
                    data=ps_body,
                    headers={"Content-Type": "application/json"},
                )
                with urllib.request.urlopen(ps_req, timeout=120) as ps_resp:
                    ps_obj = json.loads(ps_resp.read().decode("utf-8", errors="replace"))
                    prefix_states_registered.append(ps_obj)
                    print(
                        f"[{args.name}] prefix_state[{idx}] registered: id={ps_obj.get('state_id')} "
                        f"tokens={ps_obj.get('prefix_tokens')} status={ps_obj.get('status')}",
                        flush=True,
                    )

        # Timed evaluation
        run_ids = all_case_ids[:2] if args.smoke_only else None
        outputs_jsonl = args.out_dir / ("smoke_outputs.jsonl" if args.smoke_only else "outputs.jsonl")
        metrics.reset(active=True)
        t_eval_start = time.perf_counter()
        print(f"[{args.name}] running evaluation ({'2 smoke' if args.smoke_only else len(all_case_ids)} cases)...", flush=True)
        run_correction_eval(args.eval_exe, args.dataset, settings_path, outputs_jsonl, cases=run_ids)
        eval_wall_s = time.perf_counter() - t_eval_start

        req_records = metrics.snapshot()
        monitor.stop()

        # Score with scripts/eval_correction.py
        sys.path.insert(0, str(ROOT / "scripts"))
        import eval_correction  # type: ignore

        raw_rows = eval_correction.read_jsonl(outputs_jsonl)
        scored_rows = eval_correction.score_outputs(dataset_data, raw_rows)
        report = eval_correction.build_report(dataset_data, args.name, scored_rows)
        score_path = args.out_dir / ("smoke_score.json" if args.smoke_only else "score.json")
        score_path.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding="utf-8")

        # Failure code breakdown
        failure_counts: Counter[str] = Counter()
        for r in scored_rows:
            for code in r["score"]["failures"]:
                failure_counts[code] += 1

        fallback_count = sum(1 for r in raw_rows if not r.get("accepted", False))
        error_counts = Counter(r.get("error") for r in raw_rows if r.get("error"))

        # Latency & throughput stats
        wall_ms_list = [r["wall_ms"] for r in req_records if r.get("path", "").endswith("/chat/completions")]
        ttft_ms_list = [r["ttft_ms"] for r in req_records if r.get("ttft_ms") is not None]
        pred_tps_list = []
        prompt_tps_list = []
        total_pred_tokens = 0
        total_pred_ms = 0.0
        total_prompt_tokens = 0
        total_prompt_ms = 0.0
        for r in req_records:
            t = r.get("timings")
            if isinstance(t, dict):
                if t.get("predicted_per_second"):
                    pred_tps_list.append(float(t["predicted_per_second"]))
                if t.get("prompt_per_second"):
                    prompt_tps_list.append(float(t["prompt_per_second"]))
                if t.get("predicted_n") and t.get("predicted_ms"):
                    total_pred_tokens += int(t["predicted_n"])
                    total_pred_ms += float(t["predicted_ms"])
                if t.get("prompt_n") and t.get("prompt_ms"):
                    total_prompt_tokens += int(t["prompt_n"])
                    total_prompt_ms += float(t["prompt_ms"])

        vram_vals = [s["vram_used_mib"] for s in monitor.samples if s["vram_used_mib"] is not None]
        rss_vals = [s["peak_rss_mib"] or s["rss_mib"] for s in monitor.samples if (s["peak_rss_mib"] or s["rss_mib"]) is not None]
        peak_vram = max(vram_vals) if vram_vals else None
        peak_rss = round(max(rss_vals), 2) if rss_vals else None

        prefix_state_results = Counter(
            r["prefix_state"].get("result")
            for r in req_records
            if isinstance(r.get("prefix_state"), dict) and r["prefix_state"].get("result")
        )

        bench_summary = {
            "name": args.name,
            "model_path": str(args.model) if args.model is not None else None,
            "external_url": args.external_url,
            "server_cmd": server_cmd,
            "prewarm_prefix_states": args.prewarm_prefix_states,
            "prefix_states_registered": prefix_states_registered,
            "prefix_state_results": dict(prefix_state_results),
            "smoke_only": args.smoke_only,
            "load_ms": round(load_ms, 2),
            "eval_wall_s": round(eval_wall_s, 2),
            "cases_evaluated": len(raw_rows),
            "requests_captured": len(wall_ms_list),
            "overall": report["summary"]["overall"],
            "by_language": report["summary"]["by_language"],
            "by_category": report["summary"]["by_category"],
            "guard": report.get("guard"),
            "fallback_count": fallback_count,
            "fallback_rate": round(fallback_count / max(1, len(raw_rows)), 4),
            "error_counts": dict(error_counts),
            "failure_counts": dict(sorted(failure_counts.items())),
            "latency_ms": {
                "p50": percentile(wall_ms_list, 50),
                "p95": percentile(wall_ms_list, 95),
                "mean": round(statistics.mean(wall_ms_list), 2) if wall_ms_list else None,
                "min": round(min(wall_ms_list), 2) if wall_ms_list else None,
                "max": round(max(wall_ms_list), 2) if wall_ms_list else None,
            },
            "ttft_ms": {
                "p50": percentile(ttft_ms_list, 50),
                "p95": percentile(ttft_ms_list, 95),
                "mean": round(statistics.mean(ttft_ms_list), 2) if ttft_ms_list else None,
            },
            "throughput_tok_s": {
                "weighted_gen_tok_s": round(total_pred_tokens / (total_pred_ms / 1000.0), 2) if total_pred_ms > 0 else None,
                "mean_gen_tok_s": round(statistics.mean(pred_tps_list), 2) if pred_tps_list else None,
                "median_gen_tok_s": round(statistics.median(pred_tps_list), 2) if pred_tps_list else None,
                "weighted_prompt_tok_s": round(total_prompt_tokens / (total_prompt_ms / 1000.0), 2) if total_prompt_ms > 0 else None,
                "total_predicted_tokens": total_pred_tokens,
                "total_prompt_tokens": total_prompt_tokens,
            },
            "memory_mib": {
                "baseline_vram_mib": baseline_vram,
                "peak_vram_mib": peak_vram,
                "delta_vram_mib": (peak_vram - baseline_vram) if (peak_vram is not None and baseline_vram is not None) else None,
                "total_vram_mib": total_vram,
                "peak_server_rss_mib": peak_rss,
                "sample_count": len(monitor.samples),
            },
            "per_request": req_records,
        }
        bench_path = args.out_dir / ("smoke_benchmark.json" if args.smoke_only else "benchmark.json")
        bench_path.write_text(json.dumps(bench_summary, ensure_ascii=False, indent=2), encoding="utf-8")
        print(
            f"[{args.name}] DONE: pass={bench_summary['overall']['passed']}/{bench_summary['overall']['outputs']} "
            f"fallback={fallback_count} p50={bench_summary['latency_ms']['p50']}ms "
            f"p95={bench_summary['latency_ms']['p95']}ms gen={bench_summary['throughput_tok_s']['weighted_gen_tok_s']}tok/s "
            f"peak_vram={peak_vram}MiB peak_rss={peak_rss}MiB",
            flush=True,
        )
        return 0
    finally:
        if monitor is not None:
            monitor.stop()
        proxy.shutdown()
        proxy.server_close()
        if proc is not None:
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait(timeout=5)
            if log_fh is not None:
                log_fh.close()
            print(f"[{args.name}] llama-server stopped cleanly.", flush=True)


if __name__ == "__main__":
    sys.exit(main())
