# RTX 3060 (12 GB VRAM / 32 GB RAM) MoE Correction LLM 実機ベンチマーク比較

`edama-petit-0.1-31b-a3b (Q4_0)` vs `Qwen4-35B-A3B (UD-IQ4_XS)` vs `Gemma-4-26B-A4B-it (UD-Q4_K_M)`

## 測定条件

- **日時**: 2026-12-26 / 2026-12-27（ローカル実機実行）
- **ハードウェア**: Windows 11 x64 / NVIDIA GeForce RTX 3060（12,288 MiB VRAM, Driver 621.40）/ 32 GB RAM
- **推論ランタイム**: `C:\Users\Koshi\tools\llama-b13598\bin\llama-server.exe`（`v1.2.0-dev` build 13598, commit `a1798caa4`, CUDA 13.5）
  - 共通フラグ: `-c 4096 -fa on -ctk q8_0 -ctv q8_0 --reasoning off`
  - 思考モード無効化: サーバー側 `--reasoning off` ＋ アプリ側リクエスト `chat_template_kwargs: {"enable_thinking": false}`、`temperature: 0`、`stream: true`
  - モデルごとの OOM 回避・オフロード設定は下表の通り（1 モデル終了ごとにサーバーを停止し、VRAM 競合なしで計測）。
- **`sync-strata` ランタイム確認結果**:
  - `C:\Users\Koshi\sync-strata` および `C:\Users\Koshi\sync-strata-engine` を確認したところ、`C:\Users\Koshi\sync-strata-engine\engine\build\nh-sm86\strata.exe` は存在するが、コマンド体系は `strata generate --pack DIR --tokens "..."` のみであり、OpenAI 互換 HTTP サーバー（`serve` サブコマンド）は実装・ビルドされていない（`strata.exe serve --help` は `unknown argument: serve`）。
  - そのため本比較では、全 3 モデルを同一ランタイム（`llama-server.exe` build 13598）上で公平に計測した。
- **評価データセット・採点経路**:
  - データセット: [correction-offline-v1.json](../correction/correction-offline-v1.json)（36 ケース: `ja` 26 件 / `en` 6 件 / `mixed` 4 件、SHA-256: `e3528279248a89f0c205218a9190025a3497461d7ad323f3dc211b7e02607119`）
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
   - 単一 GGUF（16.95 GB）で取り回しが良く、Peak RSS も 3 モデル中最小（16.4 GiB）。レイテンシは warm p50 2.16 秒・p95 6.79 秒（14.85 tok/s）であり、リアルタイム入力後の後処理としては実用域だが、長文ではやや待ち時間が出る。
2. **`Qwen4-35B-A3B (UD-IQ4_XS)` — 高品質・低編集率だが初回プレフィルとディスク容量が課題**
   - **31 / 36（86.1%）**、フォールバック 3 件（8.3%）、Guard 却下 0 件。出力の日本語品質は非常に自然で、平均編集率も最小（0.0571）。
   - 5 件の失敗のうち 3 件（`ja-filler-numbers-01`、`ja-self-correction-time-01`、`ja-self-correction-place-01`）は、`conservative` / `intent_aware` それぞれの初回プロンプト（約 570 トークン）のプレフィルがアプリ締切を超過したことによる `ai_invalid_response`。プロンプトキャッシュが温まった後の 33 件は全件採用され、warm p50 は 1.82 秒と Gemma-4 より高速だった。残り 2 件の失敗（`ja-negation-unrelated-repair-02`、`mixed-self-correction-01`）は自己訂正を保守的に残したケース。
   - 2 分割 GGUF（計 32.04 GB: 本体 20.52 GB + Engram 11.52 GB）と `-lzm on` が必要で、Peak RSS も 19.0 GiB と最も大きい。
3. **`edama-petit-0.1-31b-a3b (Q4_0)` — 最速・最小 VRAM だが指示追従が不安定**
   - 速度は圧倒的に最速（**warm p50 768 ms、p95 2.36 秒、43.59 tok/s**）、Peak VRAM も最小（9,705 MiB）。
   - しかし初期チェックポイント（0.1）ゆえに日本語補正の指示追従が不安定で、フォールバック率 **41.7%（15/36）**。具体的には日本語文の英語翻訳（`ja-filler-numbers-01`、`ja-url-01`、`ja-long-memo-01`）、英単語混入（`participantsは6人です`、`budgetは3,000万円で`）、先頭への不要な数字付与（`1本番には送らないで...`）、`mixed-email-tone-01` での `<tool_call>` 生出力が発生した。アプリの meaning guard が 7 件の不良候補を誤却下ゼロで捕捉したため事実欠落・否定反転は 0 件に抑えられたが、実運用には信頼性が不足する。

## 根拠ファイル

- リポジトリ内集計 JSON: [moe-correction-llm-comparison-v1.json](moe-correction-llm-comparison-v1.json)
- ベンチマークハーネス: [scripts/bench_moe_correction.py](../../../scripts/bench_moe_correction.py)
- ローカル生データ（Git 管理外、`bench_data/results/moe-correction/`）:
  - `identity-baseline.json`
  - `edama-petit-0.1-31b-a3b-Q4_0/{benchmark.json,score.json,outputs.jsonl,llama-server.log}`
  - `qwen4-35b-a3b-ud-iq4-xs/{benchmark.json,score.json,outputs.jsonl,llama-server.log}`
  - `gemma-4-26b-a4b-it-ud-q4-k-m/{benchmark.json,score.json,outputs.jsonl,llama-server.log}`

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
```
