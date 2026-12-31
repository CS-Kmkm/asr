# Issue #132: local MoE correction runtime and prefix-state contract

Status: IMPLEMENTED & VERIFIED (2026-12-31). Both strata-nemotron and strata-gemma4 implement JSON contract v1; asr
client integration (#133) and Haas-ja-v1.5 co-residency E2E checks are complete.

Scope: the contract now covers two sync-strata runtimes:

- `strata-nemotron` serving `edama-petit-0.1-31b-a3b` (Q4_0, `arch: "nemotron_h_moe"`)
- `strata-gemma4` serving `Gemma-4-26B-A4B-it` (UD-Q4_K_M, `arch: "gemma4"`)

Goal: run a local MoE correction LLM next to the resident Haas-ja ASR on the RTX 3060 12 GB machine, with thinking off
for Dictate/Translate/Edit, and hide prompt prefill behind the recording time through a reusable prefix state.

Sections marked "2026-12-22" are the original draft findings, kept as historical context. Their estimates were written
before any measurement; the measured results are in "Acceptance checks" below.

## Implementation status (2026-12-31)

### `sync-strata-engine` (`C:/Users/Koshi/sync-strata-engine`)

| PR | Commit | Content |
|---|---|---|
| #1 | `8505d2add` | `strata-nemotron.exe --serve` (`edama-petit-0.1-31b-a3b`, `arch: "nemotron_h_moe"`) and the `/v1/prefix_states` HTTP server (`terminal/serve/server.py`) |
| #2 | `cf2031c92` | `strata-gemma4.exe --serve` (`Gemma-4-26B-A4B-it (UD-Q4_K_M)`, `arch: "gemma4"`) |

`strata-gemma4` details:

- Japanese route profile: `docs/gemma4/profiles/gemma4-26b-ja-correction.g4prof`
- Permanent tokenizer: `C:/Users/Koshi/models/gemma-4-26b-a4b-it-gguf/tokenizer`
- One-command resident launcher: `tools/gemma4/serve_gemma4.ps1`, using `docs/gemma4/strata-gemma4-26b.example.json`,
  serving on `http://127.0.0.1:8087/v1`

### `asr`

- Issue #133 (closed): `PrefixStateClient` (`src-tauri/src/correction/transport/prefix_state.rs`) and press-time
  prefill, reuse and cancel-release (`src-tauri/src/pipeline/mod.rs`).
- UI presets and help text in `src/components/LocalServerSettings.tsx` and `src/i18n.tsx`:
  - `sync-strata-external`: `http://127.0.0.1:8080/v1`
  - `sync-strata-gemma4`: `http://127.0.0.1:8087/v1`, model `gemma-4-26b-a4b-it`

## Verified environment (2026-12-22)

| Item | Value | Consequence |
|---|---|---|
| Free RAM | 11.9 GiB | A 10-12 GiB pinned tier leaves almost nothing; plan for about 9.5 GiB |
| Free commit | 4.2 GiB of 35.8 GiB; page file 4 GiB, may grow to 16 GiB | Pinned buffers are charged to commit. File-backed `mmap` + `mlock` weights are not |
| VRAM in use | 2.4 GiB before any LLM | Matches the 7.5-8.3 GiB budget only without further desktop growth |
| Toolchain | MSVC 14.44, CUDA 12.3, Rust. No CMake or Ninja on PATH or in Visual Studio | A source build needs both installed first |

## Finding (2026-12-22): Strata's engine could not load edama-petit

- `engine/include/strata/artifact/model_family.hpp` (sync-strata-engine `f68a60b3c`) maps only `qwen4exp`, `qwen35moe`,
  `hy_v4_flash` and the `inkling2` names. edama-petit is `nemotron_h` (`nemotron_h_moe` in GGUF), so it is `Unknown`.
- `third_party/strata-llama` contains `nemotron-h.cpp`, but its `UPSTREAM.md` says the tree is a frozen, unedited copy
  for the picture reader, without `common/` or the server, and scheduled for deletion.
- Strata's snapshot code stores Gated DeltaNet state for Qwen layers. There is no Mamba-2 kernel in the CUDA core.
- Mainline llama.cpp supports the architecture. The model's publisher built and checked the GGUF files with it.

Resolved by sync-strata-engine PR #1 (option B below).

### Runtime options (2026-12-22)

| Option | Work | Risk |
|---|---|---|
| A. llama.cpp `llama-server` plus a thin contract layer | Placement profile, prefix endpoint, benchmark | Not sync-strata; MoE cache quality on Windows is unmeasured |
| B. Port `nemotron_h` into the Strata CUDA core (chosen) | New Mamba-2 kernels, RoPE-free attention, 128-expert routing, layout, snapshot, parity tests | Large, hard to validate, must be rebased on a fast-moving fork |
| C. Embed llama.cpp behind sync-strata's app and server | A plus integration in a second repository | Extra layer without a latency benefit for `asr` |

The JSON contract below is the same for all three, so Issue #133 does not depend on the choice.

## Memory plan (2026-12-22 estimate for edama-petit, from config.json)

There are 23 MoE layers of 128 routed experts (2 x 2688 x 1856 weights each): about 0.67 GiB per layer at Q4_0, 15.4 GiB
in total. The Q4_0 file is 16.55 GiB, so the backbone, embeddings and shared experts take about 1.1 GiB.

| Tier | Content | Estimate |
|---|---|---|
| VRAM | Backbone, routed experts of 9 MoE layers, 4K context at K q8_0 / V q8_0, compute buffers | 7.7-8.0 GiB |
| RAM (`mmap+mlock`) | Routed experts of 14 MoE layers | about 9.4 GiB |
| SSD | None after load. Acceptance: no hard faults on the model file during the benchmark | 0 |

llama.cpp accepts `q8_0` and `q4_0` separately for K and V, which covers `k8` and `k8v4`. If 9.4 GiB of locked RAM is too
much, the 13.87 GiB third-party mixed quant is the fallback. Its card reports Japanese Global-MMLU of 195/256 against
205/256 for Q4_0.

Measured placement for both runtimes is in "Acceptance checks" and in
`docs/eval_set/results/moe-correction-llm-comparison.md`.

## JSON contract v1 (interface for Issue #133)

Rules:

1. The chat request always carries the complete messages. A prefix state only saves work. A missing, expired or
   mismatched state means a full prefill, never a different prompt or an error.
2. The server compares token IDs. It never trusts `state_id` alone.
3. States live in process memory only. They contain screen text, so they are never written to disk or logged.
4. The listener binds to numeric loopback only.

The examples use `"model": "edama-petit"`. With `strata-gemma4` the client sends `"model": "gemma-4-26b-a4b-it"`; the
rest of the contract is identical.

### Prefill: `POST /v1/prefix_states`

Sent at hotkey press, after the screen terms are collected.

```json
{
  "model": "edama-petit",
  "messages": [{"role": "system", "content": "<rules + dictionary + screen terms>"}],
  "chat_template_kwargs": {"enable_thinking": false},
  "ttl_ms": 120000
}
```

Response `200`, returned once the snapshot is ready:

```json
{
  "object": "prefix_state",
  "state_id": "ps_5f0c",
  "status": "ready",
  "prefix_tokens": 612,
  "reused_tokens": 480,
  "prefill_ms": 0,
  "state_bytes": 0,
  "expires_in_ms": 120000
}
```

(Numbers show types, not measurements.)

- `messages` holds system messages only. The template raises an error without a user message, so the server renders the
  prompt with a placeholder user message and cuts it where the user text starts. The snapshot therefore ends after
  `<|im_start|>user\n`, and the transcript is the first token run after it.
- The template trims the system message and the user message. Matching uses the rendered tokens, so the client need not trim.
- `enable_thinking` changes only the text after the user message. One state serves both values.
- Closing the connection cancels the prefill.

### Use: `POST /v1/chat/completions`

```json
{
  "model": "edama-petit",
  "messages": [
    {"role": "system", "content": "<identical system text>"},
    {"role": "user", "content": "<transcript>"}
  ],
  "chat_template_kwargs": {"enable_thinking": false},
  "prefix_state": {"state_id": "ps_5f0c"},
  "temperature": 0,
  "max_tokens": 96,
  "stream": true
}
```

The last stream chunk (or the body, when not streaming) adds:

```json
{"prefix_state": {"result": "hit", "cached_tokens": 612, "evaluated_tokens": 38}}
```

- `result` is `hit`, `partial` or `miss`. #133 records it and does not branch on it.
- `prefix_state` is optional. Without it the server still reuses the longest matching state.
- A state is read-only: generation continues from a copy, so several utterances can use the same state.
- If the matching prefill is still running, the chat request waits for it. If a different prefill is running, the chat
  request cancels it. Chat always has priority.

### Release and errors

- `DELETE /v1/prefix_states/{state_id}` returns `204`, also for an unknown ID. #133 calls it when a recording is cancelled.
- Errors use the OpenAI shape `{"error": {"message", "type", "code"}}`:

| HTTP | `code` | Client action |
|---|---|---|
| 400 | `prefix_invalid` | Fix the request; chat still works |
| 413 | `prefix_too_long` | Drop screen terms, or skip the prefill |
| 503 | `busy` | Skip the prefill; do not retry |
| 404 on the endpoint | none | The server has no extension; send plain chat requests |

### Thinking control

- Dictate, Translate and Edit send `enable_thinking: false`. Ask may send `true`.
- The template suffix for `false` differs by runtime:
  - edama-petit (`strata-nemotron`): the template closes an empty `<think></think>` block in the prompt.
  - Gemma 4 (`strata-gemma4`): the template appends an empty thought block `<|channel>thought\n<channel|>`.
  - Both yield 0 thought tokens on 36/36 cases.
- Acceptance: with `false`, the raw generated tokens contain no thought tags and `reasoning_content` is empty in all
  36 cases. The check reads server output before the application's own `<think>` filter.

## Acceptance checks

Sources: `docs/eval_set/results/moe-correction-llm-comparison.md` and
`C:/Users/Koshi/sync-strata-engine/docs/gemma4/RESULTS.md`. Co-resident runs use Haas-ja-v1.5 (`speech.cpp v0.20.0`,
`Vulkan0`) on the RTX 3060 12 GB (12,288 MiB).

| Criterion | Check | Result |
|---|---|---|
| Fits beside Haas-ja | Sample VRAM, free RAM, commit and model-file hard faults during a run with Haas loaded | **PASS.** `strata-gemma4` `--vram-budget 8.0` (recommended): process VRAM 7.384 GiB, device peak VRAM 10,265 MiB (E2E) / 10,340 MiB (load peak) of 12,288 MiB, host tier 8.838 GiB (100.00% resident, `host_refaults = 0`), system commit +68.3 MiB. `--vram-budget 7.5`: process VRAM 6.884 GiB, device peak VRAM 9,968 MiB (E2E), host tier 9.337 GiB (100.00% resident, `host_refaults = 0`), system commit +56.1 MiB |
| Thinking off | Raw-token check above, 36/36 | **PASS.** `strata-gemma4` 0/36 thought tokens even with `think_ban: false` (`reasoning_tokens: 0` across all 36 cases and in the live hotkey E2E) |
| Snapshot correct | Greedy output with a state equals output without it; A, B, A prefix order gives the same text for A | **PASS.** Cut + restore at N in {700, 1024, 2048} (past the 1024 SWA ring wrap) is bitwise identical (cold == full == fast); A->B->A order holds; live `POST /v1/prefix_states` -> `hit` -> second utterance `hit` -> `DELETE` `204` verified under Haas-ja-v1.5 co-residency |
| Latency gain | TTFT p50/p95 cold, after prefill, and for a second utterance with the same state | **PASS.** `strata-nemotron` warm p50 457.29 ms / TTFT p50 230.09 ms (cold 2,251.05 ms / 1,877.55 ms). `strata-gemma4` standalone warm p50 513.78 ms / TTFT p50 138.43 ms / 41.87 tok/s (4.20x wall, 7.18x TTFT vs `llama-server`). Haas-ja-v1.5 co-resident: `--vram-budget 8.0` warm p50 515.36 ms / TTFT p50 148.22 ms / 41.80 tok/s; `7.5` 555.88 ms / 163.82 ms / 39.04 tok/s |
| Quality | `scripts/eval_correction.py run --provider app` on 36 cases, against a small model fully in VRAM | **PASS.** `strata-nemotron` 31/36 (86.1%), fallback 13/36. `strata-gemma4` **36/36 (100.0%)**, fallback **0/36 (0.0%)**, Guard rejections 0, both standalone and Haas-ja-v1.5 co-resident |
| Independent audit | Clean read-only cross-model audit | **PASS.** Cross-model independent audits completed on `sync-strata-engine` (`feat/gemma4` commit `20e64f190`: Gemini Neon audited the Claude slices, Claude Opus 5.5 audited the Antigravity slices) and on the `asr` integration PRs |

## Decisions

- 2026-12-22, user: option B. Port `nemotron_h_moe` into the Strata CUDA core in the local fork
  `C:/Users/Koshi/sync-strata-engine`. The llama.cpp b13598 binary in `C:/Users/Koshi/tools/llama-b13598` serves
  only as a reference oracle for parity tests.
- 2026-12-31: `strata-gemma4` (`Gemma-4-26B-A4B-it (UD-Q4_K_M)`, `--vram-budget 8.0`, fallback `7.5` when extra VRAM
  headroom is needed) is the recommended local correction runtime alongside resident Haas-ja-v1.5.

## Open questions (2026-12-22, resolved)

- Decided in implementation: MoE layer split, K/V types (`k8`), thread count (`6`), batch sizes, state count (`--prefix-state-max 4`), and TTL limits (`120_000 ms` in `asr`) are now fixed in the verified profiles and `docs/gemma4/strata-gemma4-26b.example.json`.
