# Issue #130: Insertion Guard Regression & Paste Span Verification

Follow-up verification for PR #134 (`2459fa6`, *"perf(injection): add adaptive paste verification backoff, coalesce guards, and enable EM_REPLACESEL by default"*).

## Scope & Summary

PR #134 introduced three paste-latency optimizations in `src-tauri/src/injection.rs` and `src-tauri/src/injection/batch.rs`:

1. **Adaptive verification backoff (`poll_backoff`)**: replaced fixed `20 ms` polling sleep in `verify_paste` / `select_verified` with `2 / 4 / 8 / 16 / 20 ms` backoff while keeping the `2 s` verification timeout (`VERIFY_TIMEOUT`).
2. **Coalesced pre-`SendInput` UIA guards**: removed redundant `ime_composition_active` and `selection_is_empty` round-trips inside `PlatformBackend::paste_with_receipt` that duplicated `evaluate_guard(..., GuardMoment::BeforePaste, ...)` immediately before `SendInput`, while retaining final `validate_target`, `modifiers_released`, and clipboard sequence/receipt checks.
3. **Classic Win32 `EM_REPLACESEL` direct insertion enabled by default**: `native_edit_insert_enabled` now defaults to `true` (opt-out via `ASR_NATIVE_EDIT_INSERT=0`), bypassing clipboard snapshot/write/`SendInput`/restore for single-line additive caret insertions into external-process classic Win32 Unicode `Edit` controls.

### Verification Status

| Check | Status | Result |
|---|---|---|
| Insertion guard unit tests (`cargo test --lib injection`) | **PASS** | 131 passed, 0 failed, 5 ignored (2 pre-existing interactive + 3 new opt-in benchmarks) |
| Live dictation & finalization guard tests (`cargo test --lib live_dictation`) | **PASS** | 84 passed, 0 failed, 3 ignored |
| Dictate/translate pipeline tests (`cargo test --lib dictate_translate`) | **PASS** | 10 passed, 0 failed, 0 ignored |
| Non-foreground Windows 11 adaptive backoff & guard-count benchmark | **PASS** | `-17.89 ms` p50 at `1 ms` apply latency (`20.61 -> 2.73 ms`), `-13.40` to `-13.61 ms` at `3–6 ms` apply latency |
| Live Windows GUI paste span vs `47–62 ms` baseline (Win32 Edit / Chromium / Electron) | **PENDING (interactive foreground required)** | Interactive harness (`measure_win32_edit_paste_span_interactive`, `measure_chromium_paste_span_interactive`, `scripts/win32_edit_target.py`) added and verified to compile; requires user foreground desktop session |

---

## 1. Automated Insertion Guard Regression Results

Executed on Windows 11 (x64 MSVC toolchain) from the repository root:

```powershell
# Initialize x64 MSVC environment (if not already in a Developer PowerShell)
$vsEnv = & "$env:SystemRoot\System32\cmd.exe" /d /c 'call "C:\Program Files\Microsoft Visual Studio\2022\Community\VC\Auxiliary\Build\vcvars64.bat" >nul 2>&1 <nul && set'
foreach ($line in $vsEnv) { if ($line -match '^([A-Za-z_][A-Za-z0-9_()]*)=(.*)$') { [Environment]::SetEnvironmentVariable($Matches[1], $Matches[2], 'Process') } }

cargo test --manifest-path src-tauri/Cargo.toml --lib injection
cargo test --manifest-path src-tauri/Cargo.toml --lib live_dictation
cargo test --manifest-path src-tauri/Cargo.toml --lib dictate_translate
```

Observed results:

- `injection`: **131 passed, 0 failed, 5 ignored** (`2.80s`) — includes all PR #134 guard tests (`poll_backoff_grows_to_a_steady_interval`, `native_edit_insert_is_on_unless_explicitly_disabled`, `poll_backoff_outlasts_the_verification_timeout_and_advances_each_poll`, `a_final_paste_checks_ime_and_selection_once_on_each_side_of_the_write`, `a_change_during_any_text_read_before_the_paste_still_blocks_it`, `an_unreadable_field_is_fully_guarded_around_the_clipboard_write`, `verification_stops_at_the_first_poll_after_a_cancel_or_failed_guard`).
- `live_dictation`: **84 passed, 0 failed, 3 ignored** (`16.71s`).
- `dictate_translate`: **10 passed, 0 failed, 0 ignored** (`0.24s`).

---

## 2. Automated Non-Foreground Timing & Guard-Count Benchmark

Source: `src-tauri/src/injection/batch.rs` (`injection::batch::tests::benchmark_paste_span_backoff_and_guard_counts`).

Re-runnable command (non-foreground, zero clipboard/GUI mutation):

```powershell
cargo test --manifest-path src-tauri/Cargo.toml --lib injection::batch::tests::benchmark_paste_span_backoff_and_guard_counts -- --ignored --nocapture
```

Measured on Windows 11 (`N = 10` iterations per simulated target apply latency, real `std::thread::sleep` wall-clock):

| Simulated apply latency (`ms`) | Fixed 20 ms p50 (`ms`) | Fixed 20 ms p95 (`ms`) | Adaptive p50 (`ms`) | Adaptive p95 (`ms`) | Delta p50 (`ms`) | Avg polls (fixed) | Avg polls (adaptive) |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 0 | 0.01 | 0.64 | 0.01 | 0.01 | +0.00 | 0.00 | 0.00 |
| 1 | 20.61 | 22.86 | 2.73 | 5.36 | **-17.89** | 1.00 | 1.00 |
| 3 | 20.56 | 21.37 | 7.16 | 8.33 | **-13.40** | 1.00 | 1.90 |
| 6 | 20.64 | 22.86 | 7.04 | 7.85 | **-13.61** | 1.00 | 2.00 |
| 12 | 20.66 | 21.83 | 16.20 | 20.78 | **-4.46** | 1.00 | 2.90 |
| 25 | 41.26 | 43.49 | 33.21 | 34.76 | **-8.05** | 2.00 | 4.00 |

Guard & operation call counts per `batch::insert_final` (clipboard-paste path, immediate confirmation):

- `FinalGuard::Untouched`: `ime_reads=3`, `selection_reads=0`, `text_reads=4`, `calls=["write", "paste", "restore"]`
- `FinalGuard::AfterInput`: `ime_reads=3`, `selection_reads=2`, `text_reads=4`, `calls=["write", "paste", "restore"]`

---

## 3. Why Interactive Foreground Focus Is Required for Live GUI Measurement

Live Windows GUI paste-span measurement cannot be executed from a non-interactive background/sandboxed agent session because:

1. **Foreground focus restriction**: Windows blocks background processes from stealing foreground focus via `SetForegroundWindow`. Both `PlatformBackend::capture_target()` and `SendInput` operate strictly on the active foreground window.
2. **External-process classic Win32 `Edit` requirement**: `PlatformBackend::try_direct_insert` intentionally declines same-process handles (`target.process_id == std::process::id()`) and requires a child Unicode `Edit` control (`control_class == "Edit"`, `IsWindowUnicode == true`, `control_handle != window_handle`). Note that Windows 11 Notepad uses WinUI `RichEditD2DPT` rather than classic `"Edit"`, so `scripts/win32_edit_target.py` spawns a real external-process classic Win32 `"Edit"` control.
3. **Real clipboard preservation**: `ClipboardPaste` writes and restores the live Windows desktop clipboard (`ClipboardCleanup` restores the snapshot on drop).

---

## 4. Interactive Windows GUI Measurement Procedure (vs 47–62 ms Baseline)

Run these commands from an interactive Windows 11 PowerShell session on the desktop (do not touch keyboard/mouse during each 10-iteration burst).

### 4.1 Controlled Win32 Classic `Edit` A/B (`EM_REPLACESEL` DirectInsert vs ClipboardPaste)

Harness files:
- `src-tauri/src/injection/native_tests.rs` (`measure_win32_edit_paste_span_interactive`)
- `scripts/win32_edit_target.py`

```powershell
# 1. Default ON: measures InsertResult::DirectInsert (EM_REPLACESEL), 1 warmup + 10 warm iterations
Remove-Item Env:ASR_NATIVE_EDIT_INSERT -ErrorAction SilentlyContinue
cargo test --manifest-path src-tauri/Cargo.toml --lib injection::native_tests::measure_win32_edit_paste_span_interactive -- --ignored --nocapture

# 2. Opt-out OFF: measures InsertResult::ClipboardPaste with adaptive backoff + coalesced guards
$env:ASR_NATIVE_EDIT_INSERT = "0"
cargo test --manifest-path src-tauri/Cargo.toml --lib injection::native_tests::measure_win32_edit_paste_span_interactive -- --ignored --nocapture
Remove-Item Env:ASR_NATIVE_EDIT_INSERT -ErrorAction SilentlyContinue
```

If Windows blocks `SetForegroundWindow`, click the `"ASR Win32 Edit Paste Benchmark"` window within 10 seconds when prompted, then release mouse/keyboard.

### 4.2 Controlled Chromium `<textarea>` (`ClipboardPaste`)

Harness file:
- `src-tauri/src/injection/native_tests.rs` (`measure_chromium_paste_span_interactive`)

```powershell
cargo test --manifest-path src-tauri/Cargo.toml --lib injection::native_tests::measure_chromium_paste_span_interactive -- --ignored --nocapture
```

Both harnesses time the exact `batch::insert_final` call boundary corresponding to `TakeSpan::Paste` (`paste_ms` in `src-tauri/src/pipeline/dictate_translate.rs`) and print `min / p50 / p95 / max` in milliseconds.

### 4.3 End-to-End App `take_spans.paste_ms` Check (Win11 Notepad / VS Code / Chrome)

To measure real dictation takes in the running app against the `47–62 ms` `TakeSpan::Paste` baseline:

1. Start the dev build (`pnpm run tauri dev`) and perform 5–10 warm Dictate takes into each target app (Win11 Notepad, VS Code / Electron, Chrome).
2. Summarize `paste_ms` directly from the read-only SQLite DB (content-free; reads only fixed codes and integer spans):

```powershell
$since = (Get-Date).ToUniversalTime().AddMinutes(-30).ToString("yyyy-MM-ddTHH:mm:ss")
uv run --no-project python -c "import math, os, sqlite3; db = os.path.join(os.environ['APPDATA'], 'org.localvoice.input', 'dev', 'local-voice-input.sqlite3'); con = sqlite3.connect(f'file:{db}?mode=ro', uri=True); rows = [r[0] for r in con.execute('SELECT paste_ms FROM take_spans WHERE version=1 AND outcome=\"pasted\" AND paste_ms IS NOT NULL AND created_at >= ? ORDER BY paste_ms', ('$since',))]; n = len(rows); p = lambda q: rows[max(1, math.ceil(q*n))-1] if n else None; print({'n': n, 'min_ms': rows[0] if n else None, 'p50_ms': p(0.5), 'p95_ms': p(0.95), 'max_ms': rows[-1] if n else None})"
```
