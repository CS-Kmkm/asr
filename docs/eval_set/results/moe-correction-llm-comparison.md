# RTX 3060 (12 GB VRAM / 32 GB RAM) MoE Correction LLM 実機ベンチマーク比較

`edama-petit-0.1-31b-a3b (Q4_0)` vs `Qwen4-35B-A3B (UD-IQ4_XS)` vs `Gemma-4-26B-A4B-it (UD-Q4_K_M)`

## 測定条件

- **日時**: 2026-12-26 / 2026-12-27 / 2026-12-31（ローカル実機実行。`strata-gemma4` と Haas-ja-v1.5 同時稼働は 2026-12-31）
- **ハードウェア**: Windows 11 x64 / NVIDIA GeForce RTX 3060（12,288 MiB VRAM, Driver 621.40）/ 32 GB RAM
- **推論ランタイム**: `C:\Users\Koshi\tools\llama-b13598\bin\llama-server.exe`（`v1.2.0-dev` build 13598, commit `a1798caa4`, CUDA 13.5）
  - 共通フラグ: `-c 4096 -fa on -ctk q8_0 -ctv q8_0 --reasoning off`
  - 思考モード無効化: サーバー側 `--reasoning off` ＋ アプリ側リクエスト `chat_template_kwargs: {"enable_thinking": false}`、`temperature: 0`、`stream: true`
  - モデルごとの OOM 回避・オフロード設定は下表の通り（1 モデル終了ごとにサーバーを停止し、VRAM 競合なしで計測）。
- **`sync-strata` ランタイム確認結果（更新: 2026-12-31）**:
  - `C:\Users\Koshi\sync-strata-engine`（commit `cf2031c92`。PR #1 `strata-nemotron`（`8505d2add`）と PR #2 `strata-gemma4`（`cf2031c92`）をマージ済み）において、OpenAI 互換 HTTP サーバーは `terminal/serve/server.py`（`--engine strata --config <json>`）として提供されており、バックエンドのエンジンバイナリを stdin/stdout の `--serve` プロトコルで常駐駆動する構成である。両エンジンとも Issue #132 の JSON 契約 v1（`POST /v1/prefix_states`、`/v1/chat/completions` の `prefix_state`、`DELETE /v1/prefix_states/{state_id}`）を実装している。
  - **`edama-petit-0.1-31b-a3b (Q4_0)`**（2026-12-27 計測時は commit `09bec4023`）: `engine\build\nh-sm86\strata-nemotron.exe --serve`（`arch: "nemotron_h_moe"`、日本語補正用ルートプロファイル `docs/nemotron-h/profiles/edama-petit-ja-correction.nhprof`、`think_ban: true`、`--vram-budget 8.0 --host-cap 9.5 --cpu-threads 6 --prefix-state-max 4`）でライブ実測を実施した。現行アプリ（`/v1/prefix_states` 未登録・コールドプレフィル）と、`/v1/prefix_states` 事前登録（`conservative` 561 tok / `intent_aware` 695 tok、`server.py` の `longest()` 自動マッチで 36/36 ヒット）の 2 条件で計測。
  - **`Qwen4-35B-A3B (UD-IQ4_XS)`**: 以下の 2 つのエンジン制約によりローカルビルド済み `strata.exe` では実行不可（詳細・実測 stderr は後述）：
    1. **コンパイル済みジオメトリ不一致**: ローカルの `engine\build\nh-sm86\strata.exe`（`strata 0.1.70`）は `STRATA_GEOMETRY=flash_next`（`CMakeCache.txt:797`）でビルドされており、`Qwen4-35B-A3B` 用の専用 shape エンジン（`-DSTRATA_GEOMETRY=q4_lite` / `strata-q4-lite`、`include/strata/core/geometries/q4_lite.hpp`）が未ビルド。
    2. **`--pack` ディレクトリ要件**: `strata.exe` は未加工の Unsloth 2 分割 GGUF シャード単体では起動できず、Strata のセットアップ／パッカーが生成する各層マニフェスト `native_experts.txt` を含む `--pack` ディレクトリが必須。
  - **`Gemma-4-26B-A4B-it (UD-Q4_K_M)`**: `engine\build\nh-sm86\strata-gemma4.exe --serve`（`arch: "gemma4"`、日本語補正用ルートプロファイル `docs/gemma4/profiles/gemma4-26b-ja-correction.g4prof`、`think_ban: false`、`--vram-budget 8.0 --host-cap 9.5 --cpu-threads 6 --prefix-state-max 4`、トークナイザーは恒久配置 `C:\Users\Koshi\models\gemma-4-26b-a4b-it-gguf\tokenizer`）で、`/v1/prefix_states` 事前登録（`conservative` 532 tok / `intent_aware` 652 tok、36/36 ヒット）条件のライブ実測を実施した。さらに Haas-ja-v1.5 常駐 ASR との同時稼働 E2E を `--vram-budget 8.0` / `7.5` の 2 条件で実測した（後述）。
  - したがって、3 モデル横断比較は `llama-server.exe`（build 13598）上で実施し、さらに `edama-petit-0.1-31b-a3b (Q4_0)` と `Gemma-4-26B-A4B-it (UD-Q4_K_M)` については `sync-strata` vs `llama-server` のランタイム比較を併記する。
- **評価データセット・採点経路**:
  - データセット: [correction-offline-v1.json](../correction/correction-offline-v1.json)（36 ケース: `ja` 26 件 / `en` 6 件 / `mixed` 4 件、SHA-256: `6d2150146b12378af905fefbcaa26ff91b1cc7f3422c26b9c469821c38e31366`）
  - 実行経路: アプリ本体の補正パス（`src-tauri/examples/correction_eval.rs` — 実装と同一のプロンプト・SSE トランスポート・タイムアウト・meaning guard）を [scripts/bench_moe_correction.py](../../../scripts/bench_moe_correction.py) の透過プロキシ経由で駆動し、[scripts/eval_correction.py](../../../scripts/eval_correction.py) の決定論的ルールで採点。
  - ウォームアップ後に全 36 ケースを計測。VRAM は `nvidia-smi`（250 ms 間隔）、サーバー RSS は Win32 `GetProcessMemoryInfo`（PeakWorkingSetSize）で記録。

## モデル・量子化・SHA-256 一覧

| モデル | HF リポジトリ / Revision | ファイル名・サイズ | SHA-256 | `llama-server` 追加フラグ |
|---|---|---|---|---|
| **edama-petit-0.1-31b-a3b** (`Q4_0`, 31B/A3B) | 既存ローカル（`edama-petit-0.1-gguf`） | `edama-petit-0.1-31b-a3b-Q4_0.gguf`（17.77 GB） | `58b9f4eb629ccf1f6d0548f41bb003fb8441bf347e43c719f26804011232c257` | `-cmoe --moe-cache-mib 6144 -b 512 -ub 512` |
| **Qwen4-35B-A3B** (`UD-IQ4_XS`, 35B/A3B + 20B Engram) | `unsloth/Qwen4-35B-A3B-GGUF` (`3260a77d...`) | `UD-IQ4_XS/Qwen4-35B-A3B-UD-IQ4_XS-00001-of-00002.gguf`（20.52 GB）<br>`UD-IQ4_XS/Qwen4-35B-A3B-UD-IQ4_XS-00002-of-00002.gguf`（11.52 GB, Engram） | `9ac1d6d207656af457571f7acd06896f0af1a71c40cd14ea1c99d2c1d2bd1832`<br>`419b93856e79a6f2338160d98d3b6b75042c57786af92c3010405b7b808dc4b4` | `-lzm on -np 1 -ncmoe 28 -b 512 -ub 512 --no-reasoning-preserve` |
| **Gemma-4-26B-A4B-it** (`UD-Q4_K_M`, 25.2B/A4B) | `unsloth/gemma-4-26B-A4B-it-GGUF` (`c099eb48...`) | `gemma-4-26B-A4B-it-UD-Q4_K_M.gguf`（16.95 GB） | `f2c28b3dc4776931ac6f879e11f203dec637ea0f14267a86ec8f6165f63f293f` | `-np 1 -ncmoe 20 -b 512 -ub 512` |

> **RTX 3060 12 GB + 32 GB RAM でのオフロード設定メモ**:
> - `--moe-cache-fit`（既定 `-b 4096 -ub 4096`）や `--moe-cache-mib 6144` を Qwen4 / Gemma-4 にそのまま適用すると、Windows 上で `cudaHostRegister` のピン留め上限または VRAM 12 GB 超過による `CUDA error: out of memory` / `bad allocation` が発生した。
> - Qwen4 は `-lzm on`（Engram のオンデマンド読み込み）＋ `-np 1 -ncmoe 28`、Gemma-4 は `-np 1 -ncmoe 20`（30 層中 10 層の MoE を GPU 常駐）とすることで、OOM ゼロ・安定動作を確認した。

## 総合比較結果

| 指標 | `identity`（無補正） | `edama-petit-0.1-31b-a3b (Q4_0)` | `Qwen4-35B-A3B (UD-IQ4_XS)` | `Gemma-4-26B-A4B-it (UD-Q4_K_M)` |
|---|---:|---:|---:|---:|
| **総合パス率** | 21 / 36 (58.3%) | 29 / 36 (80.6%) | 31 / 36 (86.1%) | **36 / 36 (100.0%)** |
| ↳ 日本語 (`ja`, 26 件) | 15 / 26 | 20 / 26 | 22 / 26 | **26 / 26** |
| ↳ 英語 (`en`, 6 件) | 4 / 6 | 6 / 6 | 6 / 6 | **6 / 6** |
| ↳ 混在 (`mixed`, 4 件) | 2 / 4 | 3 / 4 | 3 / 4 | **4 / 4** |
| **フォールバック率（非採用）** | — | 15 / 36 (41.7%) | 3 / 36 (8.3%) | **2 / 36 (5.6%)** |
| ↳ Guard 却下 / 捕捉 / 誤却下 | — | 7 / 7 / 0 | 0 / 0 / 0 | 0 / 0 / 0 |
| ↳ 採用候補のルール失敗 (`accepted_failing`) | — | 2 | 2 | **0** |
| **失敗内訳: `dropped:*` / `added:*`** | 2 / 0 | 0 / 0 | 0 / 0 | **0 / 0** |
| **失敗内訳: `forbidden:filler`** | 6 | 3 | 1 | **0** |
| **失敗内訳: `forbidden:self_correction`** | 8 | 2 | 4 | **0** |
| **失敗内訳: `edit_ratio`** | 0 | 2 | 0 | **0** |
| 自己訂正解消 (`self_correction_resolved`) | 0 / 8 | 6 / 8 | 4 / 8 | **8 / 8** |
| フィラー除去 (`fillers_removed`) | 0 / 6 | 3 / 6 | 5 / 6 | **6 / 6** |
| 否定保持 (`negation_preserved`) | 11 / 11 | 11 / 11 | 11 / 11 | **11 / 11** |
| 固有名詞・数値一致 (`names_numbers_match`) | 35 / 36 | 36 / 36 | 36 / 36 | **36 / 36** |
| 平均編集率 (`mean_edit_ratio`) | 0.0000 | 0.1394 | 0.0571 | 0.0908 |
| **Warm wall p50** | — | **767.88 ms** | 1,817.34 ms | 2,159.36 ms |
| **Warm wall p95** | — | **2,360.01 ms** | 9,957.01 ms | 6,790.71 ms |
| **Warm wall mean** | — | **1,034.67 ms** | 3,251.98 ms | 2,897.26 ms |
| **TTFT p50** | — | **594.41 ms** | 652.08 ms | 994.43 ms |
| **生成スループット（加重平均）** | — | **43.59 tok/s** | 16.69 tok/s | 14.85 tok/s |
| **Peak GPU VRAM（デバイス全体 / Δ）** | — | **9,705 MiB** (+8,314) | 10,715 MiB (+7,572) | 11,260 MiB (+8,243) |
| **Peak サーバー RSS** | — | 18,036 MiB | 19,047 MiB | **16,411 MiB** |
| サーバー起動→`/health` 時間 | — | **6,173 ms** | 10,633 ms | 8,765 ms |

## `sync-strata` vs `llama-server` 比較（`edama-petit-0.1-31b-a3b (Q4_0)` 実機）

`edama-petit-0.1-31b-a3b (Q4_0)` を同一データセット（36 ケース）・同一アプリ経路（`correction_eval.exe`）で `llama-server` と `sync-strata`（`strata-nemotron.exe --serve` + `terminal/serve/server.py`）の 2 条件で計測した結果は以下の通り。

| 指標 | `llama-server`（build 13598, KV cache 温） | `sync-strata`（コールドプレフィル、現行アプリ） | `sync-strata`（`/v1/prefix_states` 温） |
|---|---:|---:|---:|
| **総合パス率** | 29 / 36 (80.6%) | **31 / 36 (86.1%)** | **31 / 36 (86.1%)** |
| ↳ 日本語 / 英語 / 混在 | 20/26, 6/6, 3/4 | **21/26, 6/6, 4/4** | **21/26, 6/6, 4/4** |
| **フォールバック率（非採用）** | 15 / 36 (41.7%) | **13 / 36 (36.1%)** | **13 / 36 (36.1%)** |
| ↳ Guard 却下 / 捕捉 / 誤却下 | 7 / 7 / 0 | 7 / 7 / 0 | 7 / 7 / 0 |
| **自己訂正解消 (`self_correction_resolved`)** | 6 / 8 | **8 / 8** | **8 / 8** |
| **Prefix State ヒット率** | — (KV cache 自動再利用) | 0 / 36 (未登録) | **36 / 36 (100%)** |
| 評価プロンプトトークン総数 | — | 23,308 tok | **1,236 tok (-94.7%)** |
| **Warm wall p50** | 767.88 ms | 2,251.05 ms | **457.29 ms**（`llama-server` 比 **1.68× 高速**） |
| **Warm wall p95** | 2,360.01 ms | 3,758.28 ms | **1,318.91 ms**（**1.79× 高速**） |
| **Warm wall mean** | 1,034.67 ms | 2,490.62 ms | **577.31 ms**（**1.79× 高速**） |
| **TTFT p50** | 594.41 ms | 1,877.55 ms | **230.09 ms**（**2.58× 高速** / コールド比 **8.16×**） |
| **生成スループット（加重平均）** | 43.59 tok/s | **48.28 tok/s** | **48.46 tok/s**（**+11.2%**） |
| **36 ケース総実行時間** | 37.35 s | 89.78 s | **20.87 s**（**1.79× 短縮**） |
| **Peak GPU VRAM（デバイス全体 / Δ）** | 9,705 MiB (+8,314) | **9,349 MiB (+7,847)** | **9,393 MiB (+7,892)** |
| **Peak サーバー RSS（server + engine 合算）** | 18,036 MiB | **10,356 MiB** | **10,406 MiB**（**-42.3% / -7.45 GiB**） |
| サーバー起動→Ready 時間 | **6,173 ms** | 16,975 ms | 11,815 ms |

## `strata-gemma4` vs `llama-server` vs `strata-nemotron` 比較（`Gemma-4-26B-A4B-it (UD-Q4_K_M)` 実機）

`Gemma-4-26B-A4B-it (UD-Q4_K_M)` を同一データセット（36 ケース）・同一アプリ経路（`correction_eval.exe`）で `sync-strata`（`strata-gemma4.exe --serve` + `terminal/serve/server.py`、`/v1/prefix_states` 温）として計測し、同じ GGUF の `llama-server` 結果、および `strata-nemotron`（`edama-petit`、`/v1/prefix_states` 温）と並べた。倍率はすべて `llama-server`（`Gemma-4-26B-A4B-it`）比。

| 指標 | `llama-server`（build 13598, `Gemma-4-26B-A4B-it`） | `strata-nemotron`（`edama-petit-0.1-31b-a3b`, `/v1/prefix_states` 温） | **`strata-gemma4`（`Gemma-4-26B-A4B-it (UD-Q4_K_M)`, `/v1/prefix_states` 温）** |
|---|---:|---:|---:|
| **総合パス率** | 36 / 36 (100.0%) | 31 / 36 (86.1%) | **36 / 36 (100.0%)** |
| ↳ 日本語 / 英語 / 混在 | 26/26, 6/6, 4/4 | 21/26, 6/6, 4/4 | **26/26, 6/6, 4/4** |
| **フォールバック率（非採用）** | 2 / 36 (5.6%) | 13 / 36 (36.1%) | **0 / 36 (0.0%)** |
| ↳ Guard 却下 / 捕捉 / 誤却下 / `accepted_failing` | 0 / 0 / 0 / 0 | 7 / 7 / 0 / 2 | **0 / 0 / 0 / 0** |
| 自己訂正解消 / フィラー除去 / 否定保持 | 8/8, 6/6, 11/11 | 8/8, 3/6, 11/11 | **8/8, 6/6, 11/11** |
| 平均編集率 (`mean_edit_ratio`) | 0.0908 | 0.1326 | 0.0908 |
| **Prefix State ヒット率** | — (KV cache 自動再利用) | 36 / 36 (100%) | **36 / 36 (100%)**（`conservative` 532 tok / `intent_aware` 652 tok） |
| 評価プロンプトトークン総数 | 1,877 tok | 1,236 tok | **1,231 tok** |
| **Warm wall p50** | 2,159.36 ms | 457.29 ms | **513.78 ms**（**4.20× 高速**） |
| **Warm wall p95** | 6,790.71 ms | 1,318.91 ms | **1,422.72 ms**（**4.77× 高速**） |
| **Warm wall mean** | 2,897.26 ms | 577.31 ms | **640.73 ms**（**4.52× 高速**） |
| **TTFT p50** | 994.43 ms | 230.09 ms | **138.43 ms**（**7.18× 高速**） |
| **TTFT p95 / mean** | 3,748.98 ms / 1,360.52 ms | 548.52 ms / 264.88 ms | **319.15 ms / 168.10 ms** |
| **生成スループット（加重平均）** | 14.85 tok/s | 48.46 tok/s | **41.87 tok/s**（**2.82×**） |
| **36 ケース総実行時間** | 101.94 s | 20.87 s | **23.20 s**（**4.39× 短縮**） |
| **Peak GPU VRAM（デバイス全体）** | 11,260 MiB | 9,393 MiB | **9,519 MiB**（**-1,741 MiB**） |
| 思考トークン（`reasoning_tokens > 0` のケース） | — (`--reasoning off`) | — (`think_ban: true`) | **0 / 36**（`think_ban: false`） |

> - `strata-gemma4` の数値は `bench_data/results/moe-correction/sync-strata-gemma-4-26b-a4b-it-pstate/{benchmark.json,score.json}`（外部起動サーバーに `--external-url` で接続、`--prewarm-prefix-states`）。`llama-server` と `strata-nemotron` の列は [moe-correction-llm-comparison-v1.json](moe-correction-llm-comparison-v1.json) の `models` / `sync_strata_runs` に記録された既存値。
> - 外部起動サーバーのため、`strata-gemma4` 単体計測ではサーバー起動時間とエンジン RSS はハーネスで計測していない（ホスト層の常駐量は次節の engine stats を参照）。

## Haas-ja-v1.5 常駐＋`strata-gemma4` 同時稼働 E2E 実機検証（2026-12-31）

実運用構成（常駐 ASR + 常駐補正 LLM）を想定し、`speech.cpp v0.20.0`（`Vulkan0`）で `Haas-629M-ja-v1.5-Q8_0.gguf` を常駐させたまま、`C:\Users\Koshi\sync-strata-engine\tools\gemma4\serve_gemma4.ps1` で `strata-gemma4.exe --serve` を起動し、`--vram-budget 8.0` と `7.5` の 2 条件で計測した（いずれも `--host-cap 9.5`、ルートプロファイル `gemma4-26b-ja-correction.g4prof`）。

- **常駐 ASR**: アイドル時 VRAM `1,938 MiB` → Haas 常駐後 `2,684 MiB`（7.5 試行の LLM ロード直前は `2,411 MiB`）。Haas 起動→Ready `5,231.86 ms`、ウォームアップ ASR wall `136.43 ms` / `60.78 ms`。
- **LLM 計測後の同時 ASR**: wall `50.7–76.8 ms`（8.0）/ `51.3–82.7 ms`（7.5）、全 6 件 `complete`。計測全体で OOM・HTTP エラーは 0 件。

| 指標 | **`--vram-budget 8.0`（推奨既定）** | `--vram-budget 7.5`（VRAM 余裕重視） |
|---|---:|---:|
| **`strata-gemma4` プロセス VRAM** | **7.384 GiB**（`<= 8.0 GiB`） | **6.884 GiB**（`<= 7.5 GiB`） |
| ↳ GPU expert slots / host experts | 1,304 / 2,536 | 1,160 / 2,680 |
| **デバイス Peak VRAM（Haas + デスクトップ + `strata-gemma4`）** | **10,265 MiB**（36 ケース E2E）/ 10,340 MiB（ロード直後）/ 10,290 MiB（200 tok stats 実行中） | **9,968 MiB**（36 ケース E2E）/ 9,699 MiB（ロード直後）/ 9,766 MiB（200 tok stats 実行中） |
| ↳ 12,288 MiB に対する残り | 約 2.0 GiB（E2E ピーク時 2,023 MiB） | 約 2.3 GiB（E2E ピーク時 2,320 MiB） |
| **ホスト層（RAM）** | **8.838 GiB**（`9,050.0 MiB`）、**100.00% 常駐** | **9.337 GiB**（`9,561.2 MiB`）、**100.00% 常駐** |
| ↳ `host_refaults`（ハードフォールト） | **0** | **0** |
| ↳ システム commit 増分 | **+68.3 MiB**（process private +0.0 MiB、`VirtualLock` なし） | **+56.1 MiB**（process private +0.0 MiB、`VirtualLock` なし） |
| サーバー起動→Ready | 22,664 ms | 10,038 ms |
| **36 ケース総合パス率** | **36 / 36 (100.0%)** | **36 / 36 (100.0%)** |
| フォールバック / Guard 却下・捕捉・誤却下・`accepted_failing` | 0 / 36、0 / 0 / 0 / 0 | 0 / 36、0 / 0 / 0 / 0 |
| Prefix State ヒット率 | 36 / 36 | 36 / 36 |
| **Warm wall p50 / p95 / mean** | **515.36 / 1,420.42 / 647.66 ms** | 555.88 / 1,527.39 / 698.15 ms |
| **TTFT p50 / p95** | **148.22 / 317.05 ms** | 163.82 / 339.40 ms |
| **生成スループット（加重平均）** | **41.80 tok/s** | 39.04 tok/s |
| 36 ケース総実行時間 | **23.42 s** | 25.24 s |

**ホットキー押下 E2E フロー**（Issue #133 のプレフィル→再利用→取消の順を HTTP で再現。応答本文は記録のみで本書には転記しない）:

| ステップ | `--vram-budget 8.0` | `--vram-budget 7.5` |
|---|---|---|
| 1. 押下時 `POST /v1/prefix_states`（Haas ASR と並行） | `200 OK`、`ready`、106 tok、`prefill_ms` 1,078 ms（client 1,085.28 ms）／並行 Haas ASR `92.36 ms` | `200 OK`、`ready`、106 tok、`prefill_ms` 1,045 ms（client 1,052.67 ms）／並行 Haas ASR `223.72 ms` |
| 2. `POST /v1/chat/completions`（Haas 書き起こし） | `result: "hit"`、`cached_tokens: 106`、`evaluated_tokens: 28`、TTFT `145.94 ms`、`38.6 tok/s`、`reasoning_tokens: 0` | `result: "hit"`、`cached_tokens: 106`、`evaluated_tokens: 28`、TTFT `154.41 ms`、`38.0 tok/s`、`reasoning_tokens: 0` |
| 3. 2 発話目（自己訂正）で同一 state 再利用 | `result: "hit"`、`evaluated_tokens: 34`、TTFT `165.76 ms`、`41.9 tok/s`、`reasoning_tokens: 0` | `result: "hit"`、`evaluated_tokens: 34`、TTFT `157.54 ms`、`39.5 tok/s`、`reasoning_tokens: 0` |
| 4. 取消 `DELETE /v1/prefix_states/{state_id}` | `204` | `204` |

> **所見**: `--vram-budget 8.0` では Haas 常駐下でも単体計測（warm p50 513.78 ms、TTFT p50 138.43 ms、41.87 tok/s）とほぼ同等（p50 +0.3%、TTFT p50 +9.8 ms、41.80 tok/s）で、パス率・フォールバック・ヒット率は同一だった。`7.5` は VRAM を約 0.3 GiB 余分に空ける代わりに、ホスト側 expert が 144 個増え p50 が約 8% 遅くなる。デスクトップ側の VRAM 使用が増えやすい環境では `7.5` を選ぶ。

> **`sync-strata` における `Qwen4-35B-A3B` の実行可否**:
> - **`Qwen4-35B-A3B (UD-IQ4_XS)`**: 実行不可（未実測）。ローカルの `strata.exe`（`STRATA_GEOMETRY=flash_next`）に対して Unsloth 2 分割 GGUF を直接渡すと、`--pack` 未指定時は `strata generate: pack/full has no native_experts.txt, so it is read as the canonical Q2_0 pack, whose CPU kernel needs AVX-512` / `missing AVX512F AVX512BW AVX512VL AVX512-VNNI AVX512-VBMI`（exit code `1`）、空の `native_experts.txt` を置いた仮 `--pack` 指定時は `strata generate: native_experts.txt: layer 0 is missing or not contiguous`（exit code `1`）で終了する。実稼働させるには `STRATA_GEOMETRY=q4_lite` 向け `strata-q4-lite` バイナリおよびパッカー生成の `--pack` が必要。

## カテゴリ別パス率

| カテゴリ | 件数 | `identity` | `edama-petit-0.1` | `Qwen4-35B-A3B` | `Gemma-4-26B-A4B-it` |
|---|---:|---:|---:|---:|---:|
| `filler` | 4 | 0 / 4 | 3 / 4 | 3 / 4 | **4 / 4** |
| `self_correction` | 8 | 0 / 8 | 5 / 8 | 4 / 8 | **8 / 8** |
| `slip` | 2 | 2 / 2 | 2 / 2 | 2 / 2 | **2 / 2** |
| `technical_terms` | 9 | 7 / 9 | 7 / 9 | 8 / 9 | **9 / 9** |
| `negation` | 10 | 6 / 10 | 7 / 10 | 9 / 10 | **10 / 10** |
| `numbers_units` | 12 | 6 / 12 | 9 / 12 | 9 / 12 | **12 / 12** |
| `url_code` | 4 | 3 / 4 | 3 / 4 | 4 / 4 | **4 / 4** |
| `long_memo` | 3 | 1 / 3 | 2 / 3 | 2 / 3 | **3 / 3** |
| `ambiguous_instruction` | 5 | 5 / 5 | 5 / 5 | 5 / 5 | **5 / 5** |
| `proposition` | 4 | 4 / 4 | 3 / 4 | 4 / 4 | **4 / 4** |

## トレードオフ分析と所見

1. **`Gemma-4-26B-A4B-it (UD-Q4_K_M)` — 品質・安定性ともに最優秀（推奨候補）**
   - 決定論的ルール **36 / 36（100.0%）**、Guard 却下 0 件、採用候補のルール失敗 0 件。日本語 26/26・混在 4/4 をすべて 1 発採用し、自己訂正（8/8）・フィラー除去（6/6）・否定保持（11/11）のすべてを完璧に満たした。
   - 唯一のフォールバック 2 件（`en-numbers-units-01`、`en-url-code-01`）はアプリ側のローカル締切による `ai_invalid_response` であり、出力内容の破綻ではない。
   - 単一 GGUF（16.95 GB）で取り回しが良く、`llama-server` での Peak RSS も 3 モデル中最小（16.4 GiB）。`llama-server` でのレイテンシは warm p50 2.16 秒・p95 6.79 秒（14.85 tok/s）で、長文ではやや待ち時間が出る。
   - **`sync-strata`（`strata-gemma4.exe`）＋ `/v1/prefix_states` 温**では、品質を落とさず（36/36、フォールバック **0/36**、思考トークン 0/36）**warm p50 514 ms（4.20×）、p95 1.42 秒（4.77×）、TTFT p50 138 ms（7.18×）、41.87 tok/s（2.82×）、Peak VRAM 9,519 MiB（-1,741 MiB）** となり、`llama-server` で残っていた待ち時間の課題が解消した。TTFT p50 は `strata-nemotron`（230 ms）より短く、warm p50 は `strata-nemotron`（457 ms）に約 56 ms 及ばない程度。
   - Haas-ja-v1.5 常駐下でも `--vram-budget 8.0` でデバイス Peak VRAM 10,265–10,340 MiB（残り約 2.0 GiB）、ホスト層 8.838 GiB 100% 常駐・`host_refaults = 0`・システム commit +68.3 MiB に収まり、36/36・warm p50 515 ms・TTFT p50 148 ms と単体計測とほぼ同じ性能を維持した。**補正 LLM の推奨構成は `strata-gemma4`（`--vram-budget 8.0`、VRAM に余裕が要る環境では `7.5`）** とする。
2. **`Qwen4-35B-A3B (UD-IQ4_XS)` — 高品質・低編集率だが初回プレフィルとディスク容量が課題**
   - **31 / 36（86.1%）**、フォールバック 3 件（8.3%）、Guard 却下 0 件。出力の日本語品質は非常に自然で、平均編集率も最小（0.0571）。
   - 5 件の失敗のうち 3 件（`ja-filler-numbers-01`、`ja-self-correction-time-01`、`ja-self-correction-place-01`）は、`conservative` / `intent_aware` それぞれの初回プロンプト（約 570 トークン）のプレフィルがアプリ締切を超過したことによる `ai_invalid_response`。プロンプトキャッシュが温まった後の 33 件は全件採用され、warm p50 は 1.82 秒と Gemma-4 より高速だった。残り 2 件の失敗（`ja-negation-unrelated-repair-02`、`mixed-self-correction-01`）は自己訂正を保守的に残したケース。
   - 2 分割 GGUF（計 32.04 GB: 本体 20.52 GB + Engram 11.52 GB）と `-lzm on` が必要で、Peak RSS も 19.0 GiB と最も大きい。
3. **`edama-petit-0.1-31b-a3b (Q4_0)` — 最速・最小メモリだが指示追従が不安定（`sync-strata` でランタイム性能は大幅向上）**
   - **`sync-strata`（`strata-nemotron.exe`）＋ `/v1/prefix_states` 温**では **warm p50 457 ms、p95 1.32 秒、TTFT p50 230 ms、48.46 tok/s、Peak VRAM 9,393 MiB、Peak RSS 10.2 GiB** と、同じ GGUF を動かす `llama-server` 比で **p50 1.68× 高速・TTFT 2.58× 高速・RSS -7.45 GiB（-42.3%）** を達成した。さらにパス率も `llama-server` の 29/36 (80.6%) から **31/36 (86.1%)**（自己訂正 8/8、混在 4/4）へ改善した（`think_ban: true` ＋ StarCoder 前処理・ルートプロファイル構成）。
   - 一方で `/v1/prefix_states` を事前登録しないコールド状態では、毎リクエスト約 585–778 トークンのシステムプロンプトを再プレフィルするため warm p50 が 2.25 秒まで悪化する。実運用で `sync-strata` の速度優位を引き出すには、アプリ側からの `/v1/prefix_states` 連携（Issue #132）が必須であることが実測で確認できた。この連携は Issue #133（`PrefixStateClient` と押下時プレフィル／再利用／取消）で実装済み。
   - ただしモデル自体は初期チェックポイント（0.1）ゆえに日本語補正の指示追従が不安定で、フォールバック率は `sync-strata` でも **36.1%（13/36）**（`llama-server` は 41.7%、15/36）と高い。アプリの meaning guard が 7 件の不良候補を誤却下ゼロで捕捉したため事実欠落・否定反転は 0 件に抑えられたが、現時点のモデル品質としては Gemma-4 に大きく譲る。

## 根拠ファイル

- リポジトリ内集計 JSON: [moe-correction-llm-comparison-v1.json](moe-correction-llm-comparison-v1.json)
- ベンチマークハーネス: [scripts/bench_moe_correction.py](../../../scripts/bench_moe_correction.py)
- ローカル生データ（Git 管理外、`bench_data/results/moe-correction/`）:
  - `identity-baseline.json`
  - `edama-petit-0.1-31b-a3b-Q4_0/{benchmark.json,score.json,outputs.jsonl,llama-server.log}`
  - `qwen4-35b-a3b-ud-iq4-xs/{benchmark.json,score.json,outputs.jsonl,llama-server.log}`
  - `gemma-4-26b-a4b-it-ud-q4-k-m/{benchmark.json,score.json,outputs.jsonl,llama-server.log}`
  - `sync-strata-edama-petit-0.1-31b-a3b-Q4_0/{benchmark.json,score.json,outputs.jsonl,sync-strata-server.log,strata-edama-petit.json}`
  - `sync-strata-edama-petit-0.1-31b-a3b-Q4_0-pstate/{benchmark.json,score.json,outputs.jsonl,sync-strata-server.log,strata-edama-petit.json}`
  - `sync-strata-gemma-4-26b-a4b-it-pstate/{benchmark.json,score.json,outputs.jsonl,settings.json,warmup.jsonl}`
  - `coresidency-haas15-strata-gemma4/{coresidency_e2e_report.json,engine_stats_coresident.json,stats-coresident-8p0.json,stats-coresident-7p5.json}`
  - `coresidency-haas15-strata-gemma4/vram-{8p0,7p5}/{serve_gemma4.log,bench36/{benchmark.json,score.json,outputs.jsonl}}`
- `sync-strata-engine` 側の検証記録: `C:\Users\Koshi\sync-strata-engine\docs\gemma4\RESULTS.md`（単体テスト、llama.cpp オラクルとの KL / top-1 パリティ、決定性、prefix state の cut/restore）

## 再実行コマンド（PowerShell 5.1）

```powershell
# 0. アプリ評価バイナリをビルド
cargo build --manifest-path src-tauri/Cargo.toml --example correction_eval

# 1. identity ベースライン
uv run --no-project python scripts/eval_correction.py run --provider identity --out bench_data/results/moe-correction/identity-baseline.json

# 2. edama-petit-0.1-31b-a3b (Q4_0)
uv run --no-project python scripts/bench_moe_correction.py `
  --name edama-petit-0.1-31b-a3b-Q4_0 `
  --model C:\Users\Koshi\models\edama-petit-0.1-gguf\edama-petit-0.1-31b-a3b-Q4_0.gguf `
  --out-dir bench_data/results/moe-correction/edama-petit-0.1-31b-a3b-Q4_0 `
  --extra-arg=-cmoe --extra-arg=--moe-cache-mib --extra-arg=6144 --extra-arg=-b --extra-arg=512 --extra-arg=-ub --extra-arg=512

# 3. Qwen4-35B-A3B (UD-IQ4_XS)
uv run --no-project python scripts/bench_moe_correction.py `
  --name qwen4-35b-a3b-ud-iq4-xs `
  --model C:\Users\Koshi\models\qwen4-35b-a3b-gguf\UD-IQ4_XS\Qwen4-35B-A3B-UD-IQ4_XS-00001-of-00002.gguf `
  --out-dir bench_data/results/moe-correction/qwen4-35b-a3b-ud-iq4-xs `
  --extra-arg=-lzm --extra-arg=on --extra-arg=-np --extra-arg=1 --extra-arg=-ncmoe --extra-arg=28 --extra-arg=-b --extra-arg=512 --extra-arg=-ub --extra-arg=512 --extra-arg=--no-reasoning-preserve

# 4. Gemma-4-26B-A4B-it (UD-Q4_K_M)
uv run --no-project python scripts/bench_moe_correction.py `
  --name gemma-4-26b-a4b-it-ud-q4-k-m `
  --model C:\Users\Koshi\models\gemma-4-26b-a4b-it-gguf\gemma-4-26B-A4B-it-UD-Q4_K_M.gguf `
  --out-dir bench_data/results/moe-correction/gemma-4-26b-a4b-it-ud-q4-k-m `
  --extra-arg=-np --extra-arg=1 --extra-arg=-ncmoe --extra-arg=20 --extra-arg=-b --extra-arg=512 --extra-arg=-ub --extra-arg=512

# 5. sync-strata (strata-nemotron.exe) + edama-petit-0.1-31b-a3b (Q4_0)
# 5a. 別ウィンドウまたはバックグラウンドで sync-strata HTTP サーバーを起動
$env:PYTHONPATH = "C:\Users\Koshi\sync-strata-engine\terminal"
C:\Users\Koshi\nh-build\p8a\venv\Scripts\python.exe C:\Users\Koshi\sync-strata-engine\terminal\serve\server.py `
  --engine strata --config bench_data/results/moe-correction/sync-strata-edama-petit-0.1-31b-a3b-Q4_0-pstate/strata-edama-petit.json --port 18086

# 5b. コールドプレフィル（現行アプリ相当）計測
uv run --no-project python scripts/bench_moe_correction.py `
  --name edama-petit `
  --model C:\Users\Koshi\models\edama-petit-0.1-gguf\edama-petit-0.1-31b-a3b-Q4_0.gguf `
  --external-url http://127.0.0.1:18086 `
  --out-dir bench_data/results/moe-correction/sync-strata-edama-petit-0.1-31b-a3b-Q4_0

# 5c. /v1/prefix_states 事前登録（温キャッシュ）計測
uv run --no-project python scripts/bench_moe_correction.py `
  --name edama-petit `
  --model C:\Users\Koshi\models\edama-petit-0.1-gguf\edama-petit-0.1-31b-a3b-Q4_0.gguf `
  --external-url http://127.0.0.1:18086 `
  --prewarm-prefix-states `
  --out-dir bench_data/results/moe-correction/sync-strata-edama-petit-0.1-31b-a3b-Q4_0-pstate

# 6. sync-strata (strata-gemma4.exe) + Gemma-4-26B-A4B-it (UD-Q4_K_M)
# 6a. 別ウィンドウで常駐起動（docs/gemma4/strata-gemma4-26b.example.json、既定 http://127.0.0.1:8087/v1、--vram-budget 8.0）
powershell -ExecutionPolicy Bypass -File C:\Users\Koshi\sync-strata-engine\tools\gemma4\serve_gemma4.ps1
#     VRAM 余裕重視: ... serve_gemma4.ps1 -VramBudget 7.5 -Port 8087

# 6b. /v1/prefix_states 事前登録（温キャッシュ）計測
uv run --no-project python scripts/bench_moe_correction.py `
  --name strata-gemma4-26b-warm `
  --model gemma-4-26b-a4b-it `
  --external-url http://127.0.0.1:8087 `
  --prewarm-prefix-states `
  --out-dir bench_data/results/moe-correction/sync-strata-gemma-4-26b-a4b-it-pstate-rerun
```

> 2026-12-31 の記録済み計測は、`strata-gemma4` 単体を `--external-url http://127.0.0.1:18084`、Haas-ja-v1.5 同時稼働を `serve_gemma4.ps1 -VramBudget 8.0 -Port 18087` / `-VramBudget 7.5 -Port 18088` で実施した。再実行時は既存の結果を上書きしないよう新しい `--out-dir` を指定する。
