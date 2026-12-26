# Haas-ja-v1.0 vs Haas-ja-v1.5 実機ベンチマーク比較（Issue #130）

## 測定条件

- **日時**: 2026-12-26（ローカル実行）
- **ハードウェア**: Windows 11 x64 / NVIDIA GeForce RTX 3060（12 GB, Driver 621.40）/ 13th Gen Intel Core i5-13400
- **ランタイム**: `speech.cpp v0.20.0`（`Vulkan0`、`Q8_0`、オフライン固定 `ASR_OFFLINE_ONLY=1`）
- **評価セット**: `practical-ja-holdout-v1`（200 発話: FLEURS `ja_jp` 100 件 + JVNV `regular` 100 件、16 kHz mono PCM WAV、`ja-JP`、辞書・補正なし）
  - manifest SHA256: `019651227d41bf2746740f2f3f78209c130c9c83e4e38d0a14b41eeb7d63d515`
  - lock: [practical-ja-holdout-v1.lock.json](../public/practical-ja-holdout-v1.lock.json)（SHA256: `5cb5b37badcd736206105b014cf59b3219b46543b1daf0df2eb2f6480728f271`）
- **反復条件**: 各モデル 1 周の cold パス（200 要求）＋ warm 2 反復（400 要求、計 600 要求、失敗 0、空出力 0）。CER は各音声の先頭 warm 出力のみを採点（独立 200 件）。
- **計測範囲**:
  - レイテンシは `bench_asr.py` による JSONL 要求→応答の wall 時間（`speech.cpp` への localhost HTTP を含む。アプリの停止→貼り付け E2E ではない）。
  - GPU VRAM は `nvidia-smi` 500 ms 間隔ポーリングによるデバイス全体使用量（他アプリ・起動処理を含む。baseline は初回サンプル）。

## 比較結果

| 指標 | Haas-ja-v1.0 (Q8_0) | Haas-ja-v1.5 (Q8_0) | 差分 (v1.5 - v1.0) |
|---|---:|---:|---:|
| モデル revision (GGUF) | `6b965d50...` | `ddee7137...` | — |
| **Normalized CER（全体 200 件）** | **4.324%** (368 / 8,511) | **4.394%** (374 / 8,511) | **+0.070 pp** (+6 文字) |
| ↳ FLEURS (100 件) | 4.033% (203 / 5,034) | 4.271% (215 / 5,034) | +0.238 pp |
| ↳ JVNV (100 件) | 4.745% (165 / 3,477) | 4.573% (159 / 3,477) | -0.173 pp |
| **Raw CER（全体 200 件）** | **8.164%** (750 / 9,187) | **7.151%** (657 / 9,187) | **-1.012 pp** (-93 文字) |
| ↳ FLEURS (100 件) | 6.762% (364 / 5,383) | 6.000% (323 / 5,383) | -0.762 pp |
| ↳ JVNV (100 件) | 10.147% (386 / 3,804) | 8.780% (334 / 3,804) | -1.367 pp |
| **Warm wall p50 (n=400)** | **83.62 ms** | **84.84 ms** | **+1.23 ms** |
| **Warm wall p95 (n=400)** | **128.37 ms** | **135.37 ms** | **+7.00 ms** |
| Warm wall min / max | 30.46 / 207.43 ms | 33.78 / 242.33 ms | +3.31 / +34.90 ms |
| Warm RTF p50 | 0.00797 | 0.00804 | +0.00007 |
| Cold load（1 回） | 3,005.49 ms | 2,279.41 ms | -726.08 ms |
| 再起動後 1 発目 wall | 156.35 ms | 147.84 ms | -8.51 ms |
| **Peak GPU VRAM（デバイス全体）** | **3,010 MiB** (baseline 1,686, Δ+1,324) | **3,158 MiB** (baseline 1,743, Δ+1,415) | **+148 MiB** (Δ+91 MiB) |
| Worker ツリー Peak RSS (psutil) | 281.4 MiB | 228.3 MiB | -53.1 MiB |
| 数字保持 (53 出現 / 35 発話) | 41 / 53 | 38 / 53 | -3 |
| 否定保持 (52 出現 / 42 発話) | 52 / 52 | 52 / 52 | 0 |

### 対比較（Paired Bootstrap, 2,000 resamples, seed=20261214）

- 200 発話の対比較（Normalized CER）: **改善 46 件 / 悪化 42 件 / 変化なし 112 件**。
- 全体 Normalized CER 差は `+0.070 pp`、95% ブートストラップ信頼区間は **`[-0.414 pp, +0.559 pp]`** であり、`practical-ja-holdout-v1` 上での正規化後精度差は統計的に有意ではない。
- 一方で **Raw CER は -1.012 pp（750→657 誤り）と大きく改善**しており、句読点・表記面の出力が参照文に近づいている。
- Warm レイテンシ（p50 約 84–85 ms、p95 約 128–135 ms）および Peak VRAM（Δ 約 1.3–1.4 GiB）は両者ほぼ同等であり、ASR 単体予算（warm p50 < 800 ms）を十分に満たす。
- `Haas-ja-v1.0` の `speech.cpp v0.20.0` 上での CER（Raw 8.164% / Normalized 4.324%）は、Issue #88/#89 の `speech.cpp v0.10.1` 計測値と完全一致した。

## Haas-ja-v1.5 固有オプションと評価フックの確認

`speech.exe info`（`speech.cpp v0.20.0`）で確認したところ、`Haas-ja-v1.5`（629M, fastconformer layout 8）は `Haas-ja-v1.0`（616M, layout 4）にはない以下のステアリングオプションをサポートしている：

- `transcript_mode`: `verbatim`（既定） / `intended`
- `chunk_size_ms`: 整数 `80`〜`160`
- `right_context_ms`: 整数 `0`〜`1040`（既定 `640`）
- Focus Mode（`voice` + `speech serve --add-voice NAME=FILE`）: 話者ネットワーク `07edcabd...` の voiceprint または参照 WAV を用いた対象話者追従認識

**現状のコードベース確認**:
- 本ベンチマークは既定オプション（`transcript_mode=verbatim`、`right_context_ms=640`、Focus Mode オフ）で実施した。
- 同ブランチ（Issue #130）の `asr_worker/speech_cpp.py` には `transcript_mode`・`chunk_size_ms`・Focus Mode（`--add-voice`/`voice`）・カスタム語彙ブースト（`keywords`/`keywords_guard`）の環境変数フック（`ASR_SPEECH_CPP_TRANSCRIPT_MODE`、`ASR_SPEECH_CPP_CHUNK_SIZE_MS`、`ASR_SPEECH_CPP_FOCUS_VOICE`、`ASR_SPEECH_CPP_CUSTOM_VOCAB_BOOST`）が追加済みであり、未接続のまま残るのは `right_context_ms` と `scripts/bench_asr.py` 側の専用 CLI フラグ（`--worker-env` 経由での環境変数指定自体は可能）。
- また `practical-ja-holdout-v1`（FLEURS + JVNV）は単一話者の朗読・感情発話であり、フィラー除去（`intended`）や重畳発話での話者追従（Focus Mode）を評価するには、別途フィラー付き自由発話や複数話者混合テストセットの整備が必要。

## 根拠ファイル

- リポジトリ内集計 JSON（本文・ローカルパスなし）:
  - 詳細: [issue-130-haas-v1.0-vs-v1.5-holdout-v1.json](issue-130-haas-v1.0-vs-v1.5-holdout-v1.json)
  - 要約: [issue-130-haas-v1.0-vs-v1.5-context-v1.json](issue-130-haas-v1.0-vs-v1.5-context-v1.json)
- ローカル生データ（Git 管理外、`C:\Users\Koshi\asr\bench_data\results\issue-130\`）:
  - `issue-130-haas-v1.0-holdout-v1.{json,gpu.csv,score.json,score.csv,score.md}`
    - bench SHA256: `e2a9de05e1fec09af56e30a347f91b4dea6fe572c8153602965f8d2aec81774f`
  - `issue-130-haas-v1.5-holdout-v1.{json,gpu.csv,score.json,score.csv,score.md}`
    - bench SHA256: `0717625473061248fdf7266d22135bae8ad942d90201f5e8ea972971a634efb3`

## 再実行コマンド

```powershell
# Haas-ja-v1.0
uv run python scripts/bench_asr.py --backend speech-cpp --quantization Q8_0 `
  --manifest bench_data/manifests/practical-ja-holdout-v1.json `
  --repeat 2 --cold-runs 1 --record-device --record-resources `
  --runtime speech.cpp-0.20.0 `
  --worker-env ASR_MODEL_ID=haas-ja-v1.0 --worker-env ASR_OFFLINE_ONLY=1 `
  --model-revision 6b965d5007ba780585de51549d57a8c1c0d67c7e `
  --json --output bench_data/results/issue-130/issue-130-haas-v1.0-holdout-v2.json

# Haas-ja-v1.5
uv run python scripts/bench_asr.py --backend speech-cpp --quantization Q8_0 `
  --manifest bench_data/manifests/practical-ja-holdout-v1.json `
  --repeat 2 --cold-runs 1 --record-device --record-resources `
  --runtime speech.cpp-0.20.0 `
  --worker-env ASR_MODEL_ID=haas-ja-v1.5 --worker-env ASR_OFFLINE_ONLY=1 `
  --model-revision ddee7137f2df76c246607664c136d2a29aba30a2 `
  --json --output bench_data/results/issue-130/issue-130-haas-v1.5-holdout-v2.json

# 採点・対比較
uv run python scripts/score_asr.py `
  --bench bench_data/results/issue-130/issue-130-haas-v1.0-holdout-v2.json `
  --manifest bench_data/manifests/practical-ja-holdout-v1.json `
  --json --output bench_data/results/issue-130/issue-130-haas-v1.0-holdout-v2.score.json

uv run python scripts/score_asr.py `
  --bench bench_data/results/issue-130/issue-130-haas-v1.5-holdout-v2.json `
  --manifest bench_data/manifests/practical-ja-holdout-v1.json `
  --baseline bench_data/results/issue-130/issue-130-haas-v1.0-holdout-v2.score.json `
  --json --output bench_data/results/issue-130/issue-130-haas-v1.5-holdout-v2.score.json
```
