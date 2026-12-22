# 小声・囁き声に強いローカル日本語ASR：学習なしDSP/VAD/デコード介入の研究ノート（#113 Phase 4）

対象Issue: [Issue #113](https://github.com/CS-Kmkm/asr/issues/113)／作業契約: [docs/tasks/issue-113-phase4-whisper-asr.md](tasks/issue-113-phase4-whisper-asr.md)

> **更新（#131）**: 製品の `QuietWhisper` は v2 に置き換わり、既定の前処理になった。1〜8章は v1 と Haas-ja-v1.0 の記録で、v2 の結果は[9章](#9-quietwhisper-v2-と-haas-ja-v15-重み空間介入131)にある。

## 1. 目的と範囲

本ノートは、ASRモデルの重みを更新せずに、前処理（DSP）・発話検出（VAD）・デコード設定だけで
**小声（低振幅の有声音）** と **実囁き声（声帯振動を伴わない無声発話）** のローカル日本語認識を改善できるかを検証した記録である。
対象は `faster-whisper` と `speech.cpp`（Haas-ja-v1.0／Parakeet Japanese／Qwen3-ASR）で、
採用ゲートを通過した構成だけを Rust 製品の `AudioProcessingProfile::QuietWhisper` と
明示的 opt-in 設定 `quietMode`（Settings → Input →「小声・囁きモード」）として実装した。

- 既定の通常モード（`quietMode = false`）の処理・VAD・既定モデルは変更していない。
- モデルのファインチューニング、有料クラウドAPIの利用は行っていない。
- 研究用音声・正解文・認識文はリポジトリ外（`bench_data/`）に隔離し、本ノートには集計値だけを記載する。

集計結果は [docs/eval_set/results/issue-113-whisper-research-v1.json](eval_set/results/issue-113-whisper-research-v1.json)
（132 run、Windows 11、NVIDIA GeForce RTX 3060 12 GB。公開可能な集計のみで音声・文字列は含まない）に保存している。

## 2. 背景と現行実装のボトルネック

### 2.1 小声と実囁き声の音響的な違い

- **Itoh, Takeda, & Itakura（ASRU 2001 / Speech Communication 2005, "Analysis and recognition of whispered speech"）**:
  実囁き声は声門乱流雑音を音源とするため、基本周波数 $F_0$ と低域（100–400 Hz）の高調波が消失する。
  スペクトル傾斜は通常有声音より平坦〜高域寄りで、低次フォルマント（$F_1, F_2$）も高域側へシフトする。
- **Chang et al.（arXiv:2005.01972 / IEEE SLT 2021）**: 囁き声の識別情報が中〜高域に残ることを利用した
  周波数重み付け学習手法。本研究は学習なしのため効果をそのまま仮定せず、高域エネルギー併用VADと
  スペクトル傾斜補正（仮説検証のみ）の設計根拠として用いた。

したがって「通常発話を減衰させた小声」と「実囁き声」は別の現象として分けて評価した。

### 2.2 通常モードの4つのボトルネック（`src-tauri/src/audio/dsp.rs`・`vad.rs`）

1. **AGC上限 4.0x**: ゲイン `0.1 / measured_rms` を `[0.5, 4.0]` にクランプするため、入力RMSが `0.0025` 未満の発話は増幅後も `0.01` に届かない。
2. **ノイズフロア推定の誤認**: `silent_noise_floor` が RMS `< 0.01` のフレームの中央値をノイズフロアとするため、小声・囁き声のフレーム自体をノイズとみなし、定常ノイズ抑制が弱音をさらに削る。
3. **単一フルバンドRMSの `EnergyVad`**: 20 ms フレームのフルバンドRMS `>= 0.01` が累積 `100 ms` 以上あることだけを条件とし、高域（摩擦音）経路や hangover を持たないため、$F_0$ を欠く囁き声が棄却される。
4. **ゲインと幻覚のトレードオフ**: ゲインを単純に上げると定常ハム等の雑音も増幅され、無音区間でのASR幻覚（特にWhisper系）のリスクが上がる。

## 3. データセット・分割・リーク管理

### 3.1 JVS アーカイブの検証

`jvs_ver1.zip`（SHA-256 `37180e2f87bd1a3e668d7c020378f77cebf61dd57d4d74c71eb0114f386a3999`、3,536,595,425 bytes）を検証した。

- 同梱 `README.txt` の条件: 学術・非商用研究と個人利用は可、**音声の再配布は禁止**、テキストは JSUT 由来、タグは CC BY-SA 4.0（Takamichi et al., arXiv:1908.06248）。
- 実アーカイブの内容: `whisper10` は 1,000 WAV（100話者 × 10）、`parallel100` は 9,997 WAV（上流で3件欠落）。
- `whisper10` のユニーク発話IDは 505 件で、`parallel100` と重なるのは 5 件、`nonpara30`（`BASIC5000`）と重なるのが 500 件。
  よって **`whisper10` と `parallel100` は「同一話者・別文」** であり、`parallel100` から生成した `quiet-clean`／`quiet-noisy` だけが「同一話者・同一文」の対になる。
  囁き声の絶対CERを通常発話のCERと直接比べず、同一音声上の `normal` 対 介入の paired 差で評価する。

### 3.2 話者分離分割と評価層

- 分割規則: `int(sha256("jvs:<speaker>").hexdigest(), 16) % 100 < 50` を `holdout`、それ以外を `dev`。`dev` 45話者／`holdout` 55話者で、`whisper10` と `parallel100` で同一。
- `dev` の生RMS中央値（`N=100`）: `jvs-parallel-dev-v1` `0.04029` に対し `jvs-whisper-dev-v1` `0.00347`（11.6倍、−21.3 dB）。スタジオ収録でも囁き声はこれだけ小さい。
- `nonspeech-*-v1`（各 `N=30`）: デジタル無音10件、定常 60/120 Hz ハム＋ピンク室温雑音10件、高振幅の無声呼気バースト10件（正解は空文字列）。
- `jvs-whisper-dist-*-v1`（各 `N=100`）: `jvs:whisper10` を減衰させ、マイクが遠い条件を模擬した層。`normal` の VAD 通過は `dev` で 55/100、`holdout` で 41/100 まで落ちる。
- 既存の `practical-ja-smoke-v1`（`N=60`）を通常音声の回帰確認に用いた。

### 3.3 学習データ重複とデータ保護

JSUT 台本は公開日本語データで広く使われ、各モデルの事前学習に JVS 音声や JSUT 文が含まれるかは検証できない。
そのため絶対CERの順位ではなく、同一モデル・同一音声での前処理有無の paired 差を主な根拠とした。
音声・正解文・認識文は `bench_data/`（Git管理外）に置き、リポジトリにはIDとハッシュだけの lock（`docs/eval_set/public/*.lock.json`）、
合成波形の Golden Vector、集計統計だけを保存している。

### 3.4 指標

- **VAD通過／FRR**: 発話のうちVADを通過した割合と、誤って棄却した割合（False Rejection Rate）。
- **E2E 正規化CER**: VADで棄却された発話も含む全発話のマイクロ平均正規化CER。棄却は全文脱落として効く。
- **条件付きCER（Cond）**: VADを通過した発話だけのCER。
- **Raw CER**: 正規化前のCER。
- **幻覚率**: 非音声の項目で何らかの認識文字列が出力された割合。
- 信頼区間は発話単位（utt）と話者単位（spk）の paired bootstrap 95% CI（`B=2000`、`seed=20261214`）。

## 4. ゼロショット5モデル比較（`dev`、`front_end = normal`）

| 層 | モデル | VAD通過 | FRR | Raw CER | E2E 正規化CER | Cond CER | warm p50 / p95 (ms) |
|---|---|---|---|---|---|---|---|
| `jvs-parallel-dev-v1` | Haas-ja-v1.0 Q8_0 | 100/100 | 0.00% | 10.60% | 3.73% (136/3651) | 3.73% | 77.5 / 156.1 |
| | Parakeet Japanese Q8_0 | 100/100 | 0.00% | 11.79% | 5.67% (207/3651) | 5.67% | 78.0 / 163.8 |
| | Qwen3-ASR 0.6B Q8_0 | 100/100 | 0.00% | 16.26% | 10.98% (401/3651) | 10.98% | 131.5 / 197.1 |
| | Qwen3-ASR 1.7B Q8_0 | 100/100 | 0.00% | 12.54% | 7.12% (260/3651) | 7.12% | 284.5 / 472.5 |
| | faster-whisper large-v3-turbo | 100/100 | 0.00% | 14.52% | 6.38% (233/3651) | 6.38% | 407.5 / 484.4 |
| `jvs-quiet-clean-dev-v1` | Haas-ja-v1.0 Q8_0 | 94/100 | 6.00% | 15.59% | 8.35% (305/3651) | 3.57% | 78.5 / 145.5 |
| | Parakeet Japanese Q8_0 | 94/100 | 6.00% | 16.51% | 10.87% (397/3651) | 6.22% | 71.0 / 145.8 |
| | Qwen3-ASR 0.6B Q8_0 | 94/100 | 6.00% | 20.98% | 16.16% (590/3651) | 11.79% | 126.0 / 188.4 |
| | Qwen3-ASR 1.7B Q8_0 | 94/100 | 6.00% | 17.13% | 12.08% (441/3651) | 7.49% | 234.0 / 368.6 |
| | faster-whisper large-v3-turbo | 94/100 | 6.00% | 17.25% | 10.38% (379/3651) | 5.71% | 372.5 / 436.0 |
| `jvs-whisper-dev-v1` | Haas-ja-v1.0 Q8_0 | 95/100 | 5.00% | 14.80% | 7.98% (267/3346) | 4.08% | 67.0 / 191.9 |
| | Parakeet Japanese Q8_0 | 95/100 | 5.00% | 14.58% | 9.00% (301/3346) | 5.14% | 76.0 / 168.8 |
| | Qwen3-ASR 0.6B Q8_0 | 95/100 | 5.00% | 18.45% | 14.73% (493/3346) | 11.12% | 131.0 / 256.4 |
| | Qwen3-ASR 1.7B Q8_0 | 95/100 | 5.00% | 15.45% | 11.95% (400/3346) | 8.22% | 226.0 / 399.1 |
| | faster-whisper large-v3-turbo | 95/100 | 5.00% | 17.39% | 10.46% (350/3346) | 6.67% | 405.0 / 488.1 |
| `jvs-whisper-dist-dev-v1` | Haas-ja-v1.0 Q8_0 | 55/100 | 45.00% | 47.20% | 42.77% (1431/3346) | 4.58% | 75.0 / 206.4 |
| | Parakeet Japanese Q8_0 | 55/100 | 45.00% | 46.98% | 43.45% (1454/3346) | 5.73% | 77.0 / 218.4 |
| | Qwen3-ASR 0.6B Q8_0 | 55/100 | 45.00% | 49.44% | 47.01% (1573/3346) | 11.66% | 119.0 / 271.6 |
| | Qwen3-ASR 1.7B Q8_0 | 55/100 | 45.00% | 47.26% | 44.86% (1501/3346) | 8.07% | 224.0 / 444.4 |
| | faster-whisper large-v3-turbo | 55/100 | 45.00% | 48.73% | 44.59% (1492/3346) | 7.62% | 375.0 / 463.6 |

| `nonspeech-dev-v1`（`N=30`） | VAD通過 | 幻覚 | warm p50 / p95 (ms) |
|---|---|---|---|
| Haas-ja-v1.0 Q8_0 | 10/30 (33.33%) | 9/30 (30.00%) | 40.0 / 109.0 |
| Parakeet Japanese Q8_0 | 10/30 (33.33%) | 10/30 (33.33%) | 43.5 / 100.6 |
| Qwen3-ASR 0.6B Q8_0 | 10/30 (33.33%) | 10/30 (33.33%) | 62.5 / 121.0 |
| Qwen3-ASR 1.7B Q8_0 | 10/30 (33.33%) | 10/30 (33.33%) | 97.0 / 129.8 |
| faster-whisper large-v3-turbo | 10/30 (33.33%) | 10/30 (33.33%) | 352.5 / 358.0 |

モデル識別子は `speech.cpp:haas-ja-v1.0:Q8_0`、`speech.cpp:parakeet-tdt_ctc-0.6b-ja:Q8_0`、`speech.cpp:qwen3-asr-0.6b:Q8_0`、
`speech.cpp:qwen3-asr-1.7b:Q8_0`（いずれも Vulkan Q8_0）、faster-whisper `large-v3-turbo`（`cuda/float16`）。

読み取れること:

- VAD は全モデル共通の前段なので、VAD通過数とFRRはモデルによらず同じである。`jvs-whisper-dist-dev-v1` では E2E CER の大半がVAD棄却に由来し、条件付きCER（4.58–11.66%）との差が大きい。
- VADを通過した囁き声の条件付きCERは、どのモデルも E2E CER よりはるかに低い（別文のため通常発話との絶対比較はしない）。主なボトルネックはASRモデルより前段のゲインとVADにある。
- 作業契約 3.1 節で候補に挙げた `sherpa-onnx ReazonSpeech k2-v2` は、`issue-113-whisper-research-v1.json` の5モデル run 集合に**含めていない**。

## 5. `dev` での較正・アブレーション・棄却した候補

`dev` のアブレーションは Haas-ja-v1.0 と faster-whisper `large-v3-turbo` で行った。構成は次のとおり。

| 構成 | 内容 |
|---|---|
| `normal` | 現行の通常モード |
| `ablation_a_agc` | Module A のみ（下位15パーセンタイルのノイズフロア推定、最大16.0xの拡張AGC、ノイズフロア増幅上限、弱音保護NS） |
| `ablation_b_vad` | Module B のみ（フルバンドRMSと高域エネルギーを併用するデュアル特徴VAD＋hangover） |
| `quiet_whisper` | Module A + B（採用構成） |
| `quiet_whisper_tilt_lowboost` | A + B に 500 Hz の leaky-integrator low-shelf による低域補強を追加（Module C） |
| `quiet_whisper_preemph` | A + B にプリエンファシス `y[n] = x[n] - 0.35 x[n-1]` を追加（Module C） |
| `quiet_whisper_decode` | A + B に Whisper のデコード閾値緩和を追加（Module D、Whisper のみ） |

### 5.1 ノイズフロア増幅上限の較正

当初、ノイズフロア増幅上限 `MODULE_A_MAX_BOOSTED_NOISE_RMS` を `0.0045` とし、デュアル特徴VADのフルバンド閾値
`DualFeatureVad::FULLBAND_RMS = 0.0045` と同じ値にしていた。このため AGC が定常ハムをちょうどVAD閾値まで持ち上げ、
`nonspeech-dev-v1` の定常ハム10件すべて（`10/10`）がVADを誤通過した。

上限を `0.0028`（`0.0045` より +4.1 dB の余裕）に下げ、実効上限ゲインを
`effective_max_gain = min(16.0, max(1.0, 0.0028 / noise_floor))` とした。上限ゲインが `1.0` 未満に落ちるのを防ぐため（大音量の通常発話に対する減衰下限は `clamp(0.5, effective_max_gain)` により Normal と同じく `0.5` のまま）、
ノイズフロアの高い連続発話でもノイズ上限によって過剰に抑圧されない。
この較正で定常ハムの誤通過は `10/10` から `0/10`（0%）になり、`jvs-whisper-dev-v1` は `100/100`、
`jvs-whisper-dist-dev-v1` は `99/100`（`normal` は `55/100`）のVAD通過を保った。

### 5.2 2x2 アブレーション（Haas-ja-v1.0）

各セルは「VAD通過 / E2E 正規化CER」。Δは `normal` からの差。

| 層 | `normal` | `ablation_a_agc` | `ablation_b_vad` | `quiet_whisper` |
|---|---|---|---|---|
| `jvs-parallel-dev-v1` | 100/100 / 3.73% | 100/100 / 3.40% | 100/100 / 3.73% | 100/100 / 3.40% |
| `jvs-quiet-clean-dev-v1` | 94/100 / 8.35% | 100/100 / 3.42% | 100/100 / 3.40% | 100/100 / 3.42% |
| `jvs-quiet-noisy-dev-v1` | 100/100 / 5.67% | 100/100 / 5.34% | 100/100 / 5.67% | 100/100 / 5.34% |
| `jvs-whisper-dev-v1` | 95/100 / 7.98% | 100/100 / 3.68% | 99/100 / 4.63% | 100/100 / 3.68% |
| `jvs-whisper-dist-dev-v1` | 55/100 / 42.77% | 93/100 / 9.38% | 92/100 / 10.64% | 99/100 / 4.63% |
| `nonspeech-dev-v1`（VAD通過 / 幻覚） | 10/30 / 9/30 | 10/30 / 10/30 | 13/30 / 12/30 | 10/30 / 10/30 |

`quiet_whisper` の Haas での paired 差:

| 層 | ΔE2E（相対） | 発話 95% CI | 話者 95% CI | ΔFRR |
|---|---|---|---|---|
| `jvs-parallel-dev-v1` | −0.33 pt (−8.82%) | [−0.96, +0.19] | [−0.97, +0.19] | — |
| `jvs-quiet-clean-dev-v1` | −4.93 pt (−59.02%) | [−9.71, −1.15] | [−10.13, −0.81] | −6.00 pt [−11.00, −2.00] |
| `jvs-quiet-noisy-dev-v1` | −0.33 pt (−5.80%) | [−0.78, +0.08] | — | — |
| `jvs-whisper-dev-v1` | −4.30 pt (−53.93%) | [−8.52, −1.14] | [−8.86, −0.90] | −5.00 pt [−10.00, −1.00] |
| `jvs-whisper-dist-dev-v1` | −38.14 pt (−89.17%) | [−48.18, −28.99] | [−50.92, −25.74] | −44.00 pt [−54.00, −34.00] |

### 5.3 2x2 アブレーション（faster-whisper `large-v3-turbo`）

| 層 | `normal` | `ablation_a_agc` | `ablation_b_vad` | `quiet_whisper` |
|---|---|---|---|---|
| `jvs-parallel-dev-v1` | 100/100 / 6.38% | 100/100 / 5.86% | 100/100 / 6.38% | 100/100 / 5.86% |
| `jvs-quiet-clean-dev-v1` | 94/100 / 10.38% | 100/100 / 6.05% | 100/100 / 5.67% | 100/100 / 6.05% |
| `jvs-quiet-noisy-dev-v1` | 100/100 / 9.31% | 100/100 / 8.82% | 100/100 / 9.31% | 100/100 / 8.82% |
| `jvs-whisper-dev-v1` | 95/100 / 10.46% | 100/100 / 6.13% | 99/100 / 7.23% | 100/100 / 6.13% |
| `jvs-whisper-dist-dev-v1` | 55/100 / 44.59% | 93/100 / 11.45% | 92/100 / 12.97% | 99/100 / 6.87% |
| `nonspeech-dev-v1`（VAD通過 / 幻覚） | 10/30 / 10/30 | 10/30 / 10/30 | 13/30 / 13/30 | 10/30 / 10/30 |

`quiet_whisper` の Whisper での paired 差:

| 層 | ΔE2E（相対） | 発話 95% CI | 話者 95% CI | ΔFRR |
|---|---|---|---|---|
| `jvs-parallel-dev-v1` | −0.52 pt (−8.15%) | [−1.12, +0.03] | — | — |
| `jvs-quiet-clean-dev-v1` | −4.33 pt (−41.69%) | [−8.71, −0.80] | — | — |
| `jvs-quiet-noisy-dev-v1` | −0.49 pt (−5.29%) | [−1.13, +0.09] | — | — |
| `jvs-whisper-dev-v1` | −4.33 pt (−41.43%) | [−8.49, −1.09] | [−8.90, −0.99] | −5.00 pt [−10.00, −1.00] |
| `jvs-whisper-dist-dev-v1` | −37.72 pt (−84.58%) | [−47.71, −28.82] | [−50.06, −25.50] | −44.00 pt [−54.00, −34.00] |

### 5.4 Module A と B の両方が必要な理由

- **B 単独**（VADだけ緩める）は、`nonspeech-dev-v1` の VAD 通過を `33.33%`（10/30）から `43.33%`（13/30）に上げ、
  幻覚も Haas で 9/30 → 12/30、Whisper で 10/30 → 13/30 に増やした。さらに `jvs-whisper-dist-dev-v1` で `8/100` を取りこぼす。
- **A 単独**（ゲインだけ上げる）は非音声を悪化させないが、`jvs-whisper-dist-dev-v1` で `7/100` を取りこぼす。
- **A + B** は非音声の VAD 通過を `normal` と同じ 10/30 に保ちつつ、`jvs-whisper-dist-dev-v1` の取りこぼしを `1/100` まで減らした。
  A がノイズフロアを上限以下に保ったまま発話を持ち上げるため、B の緩いVAD閾値でも定常雑音が通過しない。

### 5.5 棄却した候補（Rust には移植していない）

1. **`quiet_whisper_tilt_lowboost`（500 Hz leaky-integrator low-shelf による低域補強）**:
   `nonspeech-dev-v1` の VAD 通過を `33.33% → 40.00%`（12/30）に上げ、幻覚も Haas で `33.33% → 36.67%`、Whisper で `33.33% → 40.00%` に増えて非音声ゲートを満たさない。
   さらに `jvs-whisper-dev-v1` の E2E CER が Haas で `3.68% → 3.71%`、Whisper で `6.13% → 6.25%`（209/3346）とわずかに悪化した。
2. **`quiet_whisper_preemph`（`y[n] = x[n] - 0.35 x[n-1]`）**: 実囁き声の CER が悪化した。
   Haas は `jvs-whisper-dev-v1` `3.68% → 3.86%`、`jvs-whisper-dist-dev-v1` `4.63% → 5.29%`（VAD 98/100）、
   Whisper は `jvs-whisper-dev-v1` `6.13% → 6.16%`（206/3346）、`jvs-whisper-dist-dev-v1` `6.87% → 7.47%`（250/3346）。
   原因は検証していないが、凍結ASRの特徴抽出が想定するスペクトル形状とずれる可能性がある（Module C の仮説を棄却）。
3. **Whisper デコード閾値の緩和（`quiet_whisper_decode`）**:
   `ASR_WHISPER_NO_SPEECH_THRESHOLD=0.8`、`ASR_WHISPER_LOG_PROB_THRESHOLD=-1.5`、`ASR_WHISPER_CONDITION_ON_PREVIOUS_TEXT=0`。
   CER は `jvs-whisper-dev-v1`（`6.13%`、205/3346）、`jvs-whisper-dist-dev-v1`（`6.87%`、230/3346）とも `quiet_whisper` から `0.00 pt` で変化せず、
   warm p50 も `jvs-whisper-dev-v1` では `446.5 ms → 494.0 ms` に増えた一方、`jvs-whisper-dist-dev-v1`（`477.0 → 449.0 ms`）や `nonspeech-dev-v1`（`342.5 → 335.5 ms`）では短縮し一貫した改善がない。非音声の VAD 通過・幻覚も 10/30 のまま。CER 改善がないため採用しない。

## 6. 凍結 `holdout` 評価と事前登録ゲートの判定

`dev` で構成を凍結した後、`holdout`（55話者、各JVS層 `N=100`、`nonspeech-holdout-v1` `N=30`、`practical-ja-smoke-v1` `N=60`）を1回だけ評価した。
比較は `normal` 対 `quiet_whisper`。セルは「VAD通過 / E2E 正規化CER」、改善/悪化/不変は発話単位のCER比較件数。

### 6.1 Haas-ja-v1.0（`speech.cpp:haas-ja-v1.0:Q8_0`）

| 層 | `normal` | `quiet_whisper` | ΔE2E（相対） | 発話 95% CI | 話者 95% CI | 改善/悪化/不変 | ΔFRR |
|---|---|---|---|---|---|---|---|
| `jvs-parallel-holdout-v1` | 100/100 / 3.34% (123/3678) | 100/100 / 3.34% (123/3678) | +0.00 pt (+0.00%) | [−0.14, +0.17] | [−0.14, +0.16] | 3/2/95 | — |
| `jvs-quiet-clean-holdout-v1` | 95/100 / 7.99% (Cond 3.48%) | 100/100 / 3.18% (117/3678) | −4.81 pt (−60.20%) | [−9.16, −1.46] | [−9.93, −0.84] | 14/6/80 | −5.00 pt [−10.00, −1.00] |
| `jvs-quiet-noisy-holdout-v1` | 100/100 / 5.82% | 100/100 / 5.95% | +0.14 pt (+2.34%) | [−0.33, +0.62] | [−0.28, +0.55] | 10/12/78 | — |
| `jvs-whisper-holdout-v1` | 96/100 / 7.39% (Cond 4.70%) | 100/100 / 4.18% (141/3371) | −3.20 pt (−43.37%) | [−6.37, −0.85] | [−6.02, −0.83] | 17/5/78 | −4.00 pt（utt [−8.00, −1.00]、spk [−7.92, −0.97]） |
| `jvs-whisper-dist-holdout-v1` | 41/100 / 57.40% (Cond 5.53%) | 100/100 / 4.51% (152/3371) | −52.89 pt (−92.14%) | [−63.38, −43.02] | [−65.05, −41.13] | 64/4/32 | −59.00 pt（utt [−69.00, −49.00]、spk [−70.71, −47.46]） |
| `practical-ja-smoke-v1` | 59/60 / 6.79% (Cond 5.29%) | 60/60 / 5.13% | −1.66 pt (−24.42%) | [−5.16, +0.08] | — | — | −1.67 pt |
| `nonspeech-holdout-v1`（VAD通過 / 幻覚） | 10/30 / 10/30 | 10/30 / 10/30 | — | — | — | — | — |

`jvs-parallel-holdout-v1` の warm p50 は `69.0 ms → 75.5 ms`。

### 6.2 faster-whisper `large-v3-turbo`（`cuda/float16`）

| 層 | `normal` | `quiet_whisper` | ΔE2E（相対） | 発話 95% CI | 話者 95% CI | 改善/悪化/不変 | ΔFRR |
|---|---|---|---|---|---|---|---|
| `jvs-parallel-holdout-v1` | 100/100 / 5.82% (214/3678) | 100/100 / 5.49% (202/3678) | −0.33 pt (−5.61%) | [−0.71, −0.03] | [−0.71, +0.00] | 6/3/91 | — |
| `jvs-quiet-clean-holdout-v1` | 95/100 / 10.44% (Cond 6.05%) | 100/100 / 5.44% (200/3678) | −5.00 pt (−47.92%) | [−9.36, −1.66] | [−9.92, −1.27] | 18/1/81 | −5.00 pt [−10.00, −1.00] |
| `jvs-quiet-noisy-holdout-v1` | 100/100 / 8.48% | 100/100 / 8.02% | −0.46 pt (−5.45%) | [−0.99, +0.03] | [−1.01, +0.08] | 18/7/75 | — |
| `jvs-whisper-holdout-v1` | 96/100 / 9.26% (Cond 6.62%) | 100/100 / 6.64% (224/3371) | −2.61 pt (−28.21%) | [−5.62, −0.46] | [−5.24, −0.41] | 11/6/83 | −4.00 pt（utt [−8.00, −1.00]、spk [−7.92, −0.97]） |
| `jvs-whisper-dist-holdout-v1` | 41/100 / 58.74% (Cond 8.49%) | 100/100 / 6.64% (224/3371) | −52.09 pt (−88.69%) | [−62.22, −42.41] | [−64.14, −40.85] | 67/2/31 | −59.00 pt（utt [−69.00, −49.00]、spk [−70.71, −47.46]） |
| `practical-ja-smoke-v1` | 59/60 / 7.58% (Cond 6.09%) | 60/60 / 5.96% | −1.62 pt (−21.35%) | [−5.00, +0.12] | — | — | −1.67 pt |
| `nonspeech-holdout-v1`（VAD通過 / 幻覚） | 10/30 / 10/30 | 10/30 / 10/30 | — | — | — | — | — |

`jvs-parallel-holdout-v1` の warm p50 は `387.5 ms → 397.0 ms`。

### 6.3 Qwen3-ASR 1.7B（`speech.cpp:qwen3-asr-1.7b:Q8_0`）

| 層 | `normal` | `quiet_whisper` | ΔE2E（相対） | 発話 95% CI | 話者 95% CI | 改善/悪化/不変 | ΔFRR |
|---|---|---|---|---|---|---|---|
| `jvs-parallel-holdout-v1` | 100/100 / 6.80% (250/3678) | 100/100 / 6.85% (252/3678) | +0.05 pt (+0.80%) | [−0.16, +0.27] | [−0.16, +0.27] | 4/6/90 | — |
| `jvs-quiet-clean-holdout-v1` | 95/100 / 11.45% (Cond 7.10%) | 100/100 / 6.96% (256/3678) | −4.49 pt (−39.19%) | [−8.61, −1.30] | [−9.32, −0.86] | 15/3/82 | −5.00 pt [−10.00, −1.00] |
| `jvs-quiet-noisy-holdout-v1` | 100/100 / 9.68% | 100/100 / 9.43% | −0.24 pt (−2.53%) | [−0.82, +0.33] | [−0.84, +0.35] | 16/10/74 | — |
| `jvs-whisper-holdout-v1` | 96/100 / 9.91% (Cond 7.30%) | 100/100 / 8.01% (270/3371) | −1.90 pt (−19.16%) | [−4.87, +0.28] | [−4.58, +0.18] | 8/15/77 | −4.00 pt（utt [−8.00, −1.00]、spk [−7.92, −0.97]） |
| `jvs-whisper-dist-holdout-v1` | 41/100 / 59.15% (Cond 9.41%) | 100/100 / 8.10% (273/3371) | −51.05 pt (−86.31%) | [−61.24, −41.38] | [−62.87, −39.86] | 63/4/33 | −59.00 pt（utt [−69.00, −49.00]、spk [−70.71, −47.46]） |
| `practical-ja-smoke-v1` | 59/60 / 8.13% (Cond 6.66%) | 60/60 / 6.71% | −1.42 pt (−17.48%) | [−4.74, +0.18] | — | — | −1.67 pt |
| `nonspeech-holdout-v1`（VAD通過 / 幻覚） | 10/30 / 10/30 | 10/30 / 10/30 | — | — | — | — | — |

`jvs-parallel-holdout-v1` の warm p50 は `233.0 ms → 234.5 ms`。

### 6.4 事前登録ゲート（作業契約 3.2 節）との対応

| ゲート | 条件 | 結果 | 判定 |
|---|---|---|---|
| 1. 囁き声・小声の有意な改善 | E2E 正規化CER 相対10.0%以上改善、かつ paired bootstrap 95% CI 上限 `< 0`（または条件付きCERを悪化させずFRR 15.0 pt以上改善） | Haas・Whisper は `jvs-whisper-holdout-v1`・`jvs-whisper-dist-holdout-v1`・`jvs-quiet-clean-holdout-v1` のすべてで相対改善10%以上、発話・話者CIとも上限 `< 0`。Qwen3-ASR 1.7B は `jvs-quiet-clean-holdout-v1` と `jvs-whisper-dist-holdout-v1` で満たすが、`jvs-whisper-holdout-v1` は下記のとおり混在 | Haas・Whisper: 通過／Qwen 1.7B: 実囁き層で未達 |
| 2. 通常発話の非劣化 | `jvs-parallel-holdout` で ΔE2E `<= +0.50 pt`。通常モードは既存実装と完全一致 | Haas +0.00 pt、Whisper −0.33 pt、Qwen 1.7B +0.05 pt。`Normal` プロファイルは変更せず、Golden Vector の `normal` も Python 参照と一致（7.2 節） | 通過 |
| 3. 無音・雑音幻覚の非悪化 | デジタル無音で幻覚0%、定常微弱雑音で幻覚増加 `<= +5.0 pt` | `nonspeech-holdout-v1` の VAD 通過・幻覚は全モデルで `normal` と同じ 10/30。通過する10件は無声呼気バースト（8章の項目2）で、デジタル無音と定常ハムはVADで棄却され幻覚は出ない。増加は +0.00 pt | 通過 |
| 4. 性能・リソース予算 | 10秒音声あたり DSP/VAD `< 5.0 ms`、Golden Vector 誤差 `<= 1e-5`、VAD判定 100%一致 | 1.467 ms、`max_abs_sample_error_f32 = 0.000e0`、VAD/指標 100% 一致（7.2・7.3 節） | 通過 |

**Qwen3-ASR 1.7B の `jvs-whisper-holdout-v1` について**: FRR は `−4.00 pt [−8.00, −1.00]` と有意に改善し、E2E CER の点推定も `−1.90 pt`（`−19.16%`）だが、
発話単位 95% CI は `[−4.87 pt, +0.28 pt]`、話者単位も `[−4.58, +0.18]` とゼロをまたぐ。発話単位の比較でも悪化15件が改善8件を上回る。
FRR の改善幅は代替条件の 15.0 pt に届かないため、この層では Gate 1 を満たさない。
採用判断の主対象は Haas と Whisper で、Qwen 1.7B の実囁き層は「VADの取りこぼしは有意に減るが、CER改善は有意でない」と扱う。

**`jvs-quiet-noisy-holdout-v1` の差が小さい理由**: 定常雑音を重畳した層では `percentile_noise_floor` が高く保たれるため、
ノイズフロア増幅上限 `0.0028` によって AGC ゲインが小さく制限される。これは雑音を幻覚につながる水準まで持ち上げないための意図した挙動で、
3モデルとも CI はゼロをまたぐ（Haas +0.14 pt、Whisper −0.46 pt、Qwen 1.7B −0.24 pt）。`normal` でもこの層は全件VADを通過しており、救済すべき取りこぼしがない。

`practical-ja-smoke-v1` では3モデルとも点推定で改善（−1.42〜−1.66 pt）、取りこぼし 1/60 を解消したが、発話 CI はゼロをまたぐ。非劣化の確認として扱い、改善は主張しない。

## 7. Rust 実装・Python との一致・速度・CI

### 7.1 実装

- `AudioProcessingProfile::Normal` は既存の `enhance_audio_with_vad`／`EnergyVad` の経路をそのまま使う。
- `AudioProcessingProfile::QuietWhisper`（`src-tauri/src/audio/dsp.rs`・`src-tauri/src/audio/vad.rs`・`src-tauri/src/audio.rs`、`src-tauri/src/types.rs`・`commands.rs`・`live_dictation/segmentation.rs`）:
  - Module A（`dsp.rs`）: 20 ms フレームRMSの下位15パーセンタイルをノイズフロアとし、目標RMS `0.08`、最大ゲイン `16.0`、
    ノイズフロア増幅上限 `0.0028`。弱音保護のノイズ抑制は開放倍率 `1.6`、減衰下限 `0.70`。
  - Module B（`vad.rs` の `DualFeatureVad`）: フルバンドRMS `0.0045`、プリエンファシス係数 `0.97` の高域RMS `0.0032` と高域比 `0.55`、
    最小RMS `0.0018`、ノイズ倍率 `2.2`、最小連続フレーム数 `2`、hangover 6フレーム。
- UI: `Settings → Input → Quiet / whisper mode`（`小声・囁きモード`、`src/pages/SettingsPage.tsx`・`src/i18n.tsx`）。既定はオフで、録音中は切り替えられない。
  設定修復時の項目名表示は `src/components/SettingsRepairBanner.tsx` に追加した。

### 7.2 Python 参照実装との一致（Golden Vector）

`docs/eval_set/whisper_dsp_golden_v1.json` の合成波形に対し、Rust テスト `matches_python_whisper_dsp_golden_vectors` で
6ベクトル × 2プロファイル（`normal`／`quiet_whisper`）の12 run すべてが一致した。
`max_abs_sample_error_f32 = 0.000e0`（ビット一致）、VAD判定と指標も 100% 一致。

### 7.3 CPU 処理時間（`--release`）

`quiet_profile_processes_ten_seconds_of_16_khz_audio` で、16 kHz・10秒の音声に対する QuietWhisper の DSP + VAD は
小声発話 **1.467 ms**、60 Hz ハム **1.456 ms**、デジタル無音 **1.458 ms**。予算 `< 5.0 ms` を満たす（RTF 約 0.00015）。

### 7.4 統合 CI（`feat/issue-113-whisper-asr`）

| 区分 | コマンド | 結果 |
|---|---|---|
| Rust | `cargo clippy --all-targets -- -D warnings` | PASS（警告0） |
| Rust | `cargo test --lib` | PASS（1094 passed、0 failed、13 ignored） |
| Frontend | `pnpm exec tsc --noEmit` | PASS |
| Frontend | `pnpm test`（Vitest） | PASS（21 files / 256 tests） |
| Frontend | `pnpm build` | PASS |
| Frontend | `node --test scripts/test-settings-repair.mjs scripts/test-backend-messages.mjs` | PASS（12/12） |
| Python | `unittest`（`test_bench_data`、`test_whisper_research`、`test_bench_script`、`test_score_manifest`、`test_faster_whisper`） | PASS（203 tests） |
| Python | `score_asr.py --self-test` | PASS |

## 8. 限界・未検証事項・今後の追加学習の判断基準

1. **JVS はプロ話者のスタジオ収録**: 実環境の雑音下マイク・遠距離収音への汎化は JVS の結果だけでは主張できず、実環境での評価が必要。
2. **高振幅の無声呼気バースト**: `nonspeech` の 10/30 は `Normal` と `QuietWhisper` の両方でVADを通過する（幻覚率 `33.33%` は不変）。
   無声の囁き声を落とさずに呼気バーストだけを弾くには、軽量なニューラル発話判定（Silero 等の VAD）が必要と考えられ、今後の課題とする。
3. **インクリメンタル確定との併用**: `quietMode: true` と `incrementalFinalAsr: true` を同時に有効にすると、
   `src-tauri/src/live_dictation/incremental.rs` の区間境界判定は従来の `0.01` エネルギー閾値のまま動作する。
   `incrementalFinalAsr` は既定 `false` のため、通常の一括認識とライブプレビューの経路には影響しない。
4. **実機での確認**: Windows デスクトップでの実マイク録音による E2E 確認と WebView2 の表示確認は、このブランチではまだ実施していない。
5. **追加学習（ファインチューニング）の判断基準**: 本Issueでは学習を開始していない。別Issueとして提案するのは、
   実環境の雑音下で録音した囁き声で、VAD通過後の**条件付きCER**が高いまま残り、前処理では救えないと確認できた場合に限る。提案時には次を明記する。
   - **データ**: 実環境の囁き声データの入手経路と同意。JVS は非商用・音声再配布禁止のため、配布する重みの学習に使えるかを規約で確認する。
   - **ライセンス**: 学習元データとベースモデルのライセンスが、製品で配布する重みと両立すること。
   - **コスト**: 学習・評価に必要なGPU時間と、追加の評価用データ作成の工数。
   - **価値**: 本研究の `quiet_whisper` 前処理と比べた、`holdout` 上の条件付きCERの改善見込みと、通常発話の非劣化。

## 9. QuietWhisper v2 と Haas-ja-v1.5 重み空間介入（#131）

仕様・凍結した定数・判定基準は[作業契約](tasks/issue-131-quiet-whisper-v2.md)にある。本章の認識はすべて `speech.cpp` 0.20.0 と Haas-ja-v1.5 Q8_0 で、
6章（Haas-ja-v1.0）の数値とは直接比べられない。7.1節の定数は v1 のもので、製品の `QuietWhisper` は v2 に置き換わった。

### 9.1 結論

- **v2 前段は、無音が短く室内雑音が大きい録音で有効**だった。−51 dBFS では VAD 通過が 86 から 96 件に増え、条件付きCERも E2E CER も有意に改善した。
- **Issue が指定した4つの標準 `holdout` では、v1 からの有意な改善はない**。v1 比では通常発話の悪化もない。Issue の「条件付きCERと雑音下CERの有意な改善」は未達である。
- **通常モードと比べると、v2 は囁き声・雑音下の小声・`practical-ja` で有意に良い**（事後確認、9.5節）。通常発話は `+0.19 pt` で、基準の `<= 0.00 pt` は未達（有意差なし）。v2 を標準の前処理にした。
- **重み介入は不採用**。`dev` の雑音層では有意だった改善が `holdout` では有意にならず、囁き声では点推定が悪化した。既定モデルは変えない。

### 9.2 v1 前段と v2 前段の比較（`holdout`、元の重み）

| 層 | v1 → v2（VAD通過・条件付きCER） | Δ条件付きCER | 発話 95% CI | 話者 95% CI | 改善/悪化 | ΔE2E（発話 95% CI） |
|---|---|---|---|---|---|---|
| `jvs-whisper-holdout-v1` | 100/100・3.41% → 100/100・3.59% | +0.18 pt | [+0.00, +0.41] | [+0.00, +0.41] | 0/3 | 同左 |
| `jvs-quiet-noisy-holdout-v1` | 100/100・4.49% → 100/100・4.16% | −0.33 pt | [−0.76, +0.10] | [−0.77, +0.11] | 9/4 | 同左 |
| `jvs-parallel-holdout-v1` | 100/100・3.37% → 100/100・3.32% | −0.05 pt | [−0.17, +0.00] | [−0.17, +0.00] | 1/0 | 同左 |
| `practical-ja-holdout-v1` | 200/200・4.19% → 200/200・4.19% | +0.00 pt | [−0.12, +0.12] | [−0.10, +0.18] | 6/5 | 同左 |
| `jvs-whisper-dist-holdout-v1` | 100/100・3.41% → 100/100・3.44% | +0.03 pt | [−0.15, +0.23] | [−0.14, +0.18] | 2/3 | 同左 |
| `jvs-quiet-clean-holdout-v1` | 100/100・2.91% → 100/100・2.88% | −0.03 pt | [−0.18, +0.11] | [−0.18, +0.11] | 2/2 | 同左 |
| `jvs-whisper-holdout-v1`（タイト、白色雑音 −58 dBFS） | 100/100・6.91% → 100/100・5.84% | −1.07 pt | [−2.60, +0.03] | [−2.60, +0.09] | 14/10 | 同左 |
| `jvs-quiet-clean-holdout-v1`（タイト、白色雑音 −51 dBFS） | 86/100・20.04% → 96/100・17.77% | −2.55 pt | [−4.01, −1.15] | [−3.95, −1.28] | 46/16 | −9.24 pt [−13.74, −5.26] |

タイト条件は、発話区間の前後に区間長の3.5%ずつだけを残し、白色雑音を加えたもの。複数の層を比べており、信頼区間は多重比較を補正していない。
Δ は両方の前段がVADを通した発話だけの対応差で、列の条件付きCERどうしの差とは母数が異なる場合がある。
雑音のない `jvs-whisper-holdout-v1` は改善0件・悪化3件で、点推定はわずかに悪い。
−58 dBFS は `dev` では有意（−1.02 pt [−1.98, −0.18]）だったが、`holdout` では信頼区間がゼロをまたぐ。

### 9.3 重み空間介入（`holdout`、v2 前段）

クリーン音声のエンコーダ出力を教師として劣化音声の出力を合わせる LoRA（ランク16）を、囁き声用と雑音用に別々に求め、`W0 + 0.5 dW_whisper + 1.0 dW_noisy` として合成した。
KDA 予測ネットワークは変更していない。係数は `dev` で決め、`holdout` を開く前に判定基準とともに固定した。

| 層 | 元の重み → 介入後（VAD通過・条件付きCER） | Δ条件付きCER | 発話 95% CI | 話者 95% CI | 改善/悪化 | ΔE2E（発話 95% CI） |
|---|---|---|---|---|---|---|
| `jvs-whisper-holdout-v1` | 100/100・3.59% → 100/100・3.80% | +0.21 pt | [−0.12, +0.54] | [−0.17, +0.60] | 5/10 | 同左 |
| `jvs-quiet-noisy-holdout-v1` | 100/100・4.16% → 100/100・3.89% | −0.27 pt | [−0.90, +0.25] | [−0.91, +0.24] | 10/10 | 同左 |
| `jvs-parallel-holdout-v1` | 100/100・3.32% → 100/100・3.07% | −0.24 pt | [−1.04, +0.22] | [−1.08, +0.23] | 2/4 | 同左 |
| `practical-ja-holdout-v1` | 200/200・4.19% → 200/200・4.32% | +0.13 pt | [−0.06, +0.36] | [−0.12, +0.40] | 6/10 | 同左 |
| `jvs-whisper-dist-holdout-v1` | 100/100・3.44% → 100/100・3.83% | +0.39 pt | [+0.00, +0.77] | [+0.00, +0.78] | 4/12 | 同左 |
| `jvs-quiet-clean-holdout-v1` | 100/100・2.88% → 100/100・2.96% | +0.08 pt | [−0.05, +0.22] | [−0.03, +0.23] | 1/3 | 同左 |
| `jvs-whisper-holdout-v1`（タイト、白色雑音 −58 dBFS） | 100/100・5.84% → 100/100・6.05% | +0.21 pt | [−0.33, +0.79] | [−0.33, +0.75] | 11/13 | 同左 |
| `jvs-quiet-clean-holdout-v1`（タイト、白色雑音 −51 dBFS） | 96/100・17.77% → 96/100・17.49% | −0.28 pt | [−2.10, +1.50] | [−2.13, +1.32] | 35/32 | −0.27 pt [−1.98, +1.44] |

- 採用条件（`jvs-quiet-noisy-holdout-v1` の信頼区間の上限が0未満）を満たさない。
- `dev` の雑音層では −0.90 pt [−1.69, −0.24] だった。`dev` は学習データと話者（一部は文も）を共有し、複数の係数から最良を選んだため、楽観側に偏っていた。
- 囁き声用の `dW` は `dev` でも有意な改善がなかった。元の重みの条件付きCERがすでに 3.6% 前後で、擬似囁き声から得た差分では縮まらなかった。
- Haas は入力特徴を発話ごと・周波数帯ごとに正規化するため、メル特徴の平均・分散を合わせるアフィン補正は正規化で打ち消される。そこで、正規化の後段で対応関係を使う補正だけを評価した（9.6節）。

### 9.4 呼気バーストの複合ゲート

短い認識結果だけを、ピン留めした Silero v6.2（閾値 0.15）で再判定する。較正は `dev` で行い、`holdout` は確認に使った。

| 対象 | ゲートが取り消した件数 |
|---|---|
| 呼気バースト由来の文字列（`dev`） | 3/5 |
| 呼気バースト由来の文字列（`holdout`） | 4/6 |
| 0.5〜1秒に切った小声・囁き声（`dev`、誤却下） | 1/383 |
| 文単位の実音声（`holdout` 7条件、誤却下） | 0/696 |

呼気バーストは合成音で件数も少ないため、実際の息での効果は確認が必要である。

### 9.5 通常モードと v2 の比較（事後確認）

v2 を標準の前処理にできるかを調べるため、9.2節の結果を見た後に追加した比較である。**`holdout` はすでに開封済みなので事後確認（post-hoc）であり、未見データでの検証ではない。**

| 層 | 通常モード → v2（VAD通過・E2E CER） | ΔE2E | 発話 95% CI | 話者 95% CI | 改善/悪化 | Δ条件付きCER |
|---|---|---|---|---|---|---|
| `jvs-parallel-holdout-v1` | 100/100・3.13% → 100/100・3.32% | +0.19 pt | [−0.32, +1.02] | [−0.32, +1.03] | 4/2 | +0.19 pt [−0.32, +1.02] |
| `jvs-quiet-noisy-holdout-v1` | 100/100・4.84% → 100/100・4.16% | −0.68 pt | [−1.27, −0.13] | [−1.29, −0.17] | 16/8 | −0.68 pt [−1.27, −0.13] |
| `jvs-whisper-holdout-v1` | 96/100・6.29% → 100/100・3.59% | −2.70 pt | [−5.83, −0.35] | [−5.83, −0.39] | 8/5 | +0.06 pt [−0.18, +0.32] |
| `practical-ja-holdout-v1` | 190/200・10.12% → 200/200・4.19% | −5.92 pt | [−9.64, −2.62] | [−15.13, −2.17] | 21/2 | −0.21 pt [−0.47, −0.01] |

- 雑音下の小声、囁き声、`practical-ja` では E2E CER が有意に下がった。後の2層の主因は、通常モードが発話を取りこぼさなくなったこと。
- 通常発話（`jvs-parallel-holdout-v1`）は点推定が悪化し、**基準の `<= 0.00 pt` は未達**である。改善4件・悪化2件で、有意差はない。
- 構造的な欠陥がないかを `dev` で1回だけ確認した。見つからなかったので、`holdout` に合わせた調整はしていない。

| 層 | 通常モード → v2（VAD通過・E2E CER） | ΔE2E | 発話 95% CI | 話者 95% CI | 改善/悪化 | Δ条件付きCER |
|---|---|---|---|---|---|---|
| `jvs-parallel-dev-v1` | 100/100・3.20% → 100/100・3.20% | +0.00 pt | [−0.08, +0.08] | [−0.08, +0.08] | 1/1 | +0.00 pt [−0.08, +0.08] |
| `practical-ja-dev-v1` | 190/200・9.73% → 200/200・4.92% | −4.81 pt | [−8.00, −1.99] | [−9.79, −1.86] | 14/2 | +0.05 pt [−0.07, +0.24] |

以上から v2 を既定とし、`quietMode` をオフにすると通常モードに戻れるようにした。

### 9.6 低域メルの閉形式整合（`dev`、1回限り）

`per_feature` 正規化の後段で、低域メルビン 0〜24 に対応する `sub.out` の入力列だけを、クリーン音声の出力に合わせて閉形式リッジで解いた。
畳み込みはメル軸で重みを共有するため、ビンごとに補正できる最初の層は `sub.out` になる。

| 層 | 元の重み → 整合後（VAD通過・E2E CER） | ΔE2E | 発話 95% CI | 話者 95% CI | 改善/悪化 | Δ条件付きCER |
|---|---|---|---|---|---|---|
| `jvs-parallel-dev-v1` | 100/100・3.20% → 100/100・3.31% | +0.11 pt | [+0.00, +0.33] | [+0.00, +0.33] | 0/1 | +0.11 pt [+0.00, +0.33] |
| `jvs-quiet-noisy-dev-v1` | 100/100・4.38% → 100/100・4.57% | +0.19 pt | [−0.39, +0.72] | [−0.40, +0.77] | 6/13 | +0.19 pt [−0.39, +0.72] |
| `jvs-whisper-dev-v1` | 100/100・3.65% → 100/100・3.71% | +0.06 pt | [−0.56, +0.71] | [−0.52, +0.69] | 16/12 | +0.06 pt [−0.56, +0.71] |

事前に決めた条件（雑音層か囁き層で信頼区間の上限が0未満、かつ通常発話が `<= 0.00 pt`）を満たさない。追加の探索と `holdout` 評価は行わず、**重み介入は不要と確定**した。
BatchNorm・LayerNorm の整合は試していない。

### 9.7 限界

- 雑音は合成の定常雑音で、実マイク・実環境での録音は評価していない。
- 録音の途中から雑音が大きくなり、そのまま続く場合は追従しない（床は録音全体の最小値から求める）。
- ポーズのない 300 ms の大きな発話断片は、v2 の VAD を 3/7 しか通過しない（v1 は 7/7）。500 ms 以上は全件通過する。既定のプリロール 300 ms が無音を補うため、実際の影響は小さいと見込むが、実機では未確認。
- 音量がほぼ一定の短い発声（切り詰めた「あー」など）は、定常雑音と区別できず棄却されることがある（合成音で確認）。
- 途中に短いデジタル無音（欠落）があると床が崩れる問題を、`holdout` 評価後の監査で見つけて直した。
  評価に使った全音声で前段の出力は修正前と一致したため、本章の数値は変わらない。
- デジタル無音が録音の1/5以上を占め、その後に室内雑音が続く場合や、ゼロに近い微小な値が約100 ms続く場合は、
  床が下がって雑音を発話とみなし、終端が成立しないことがある（監査で合成音により確認、実機での頻度は不明）。
- 標準化により、12文字以下の短い認識結果では毎回 Silero を起動する。この環境で検出1回は約0.24秒で、短い発話の確定がその分遅れる。
- Silero のゲートは、既定設定での初回 `speech.cpp` 録音時にモデルを取得する間は働かない。誤って取り消した録音は履歴に残らない。破損したモデルファイルは自動修復されない。
- Gemini Neon (High) による独立監査（本番 Rust/UI・研究/文書/データ保護の2名）を完了（`BLOCKING` 0 件・`MAJOR` 0 件、`MINOR` 指摘のうち結果 JSON 重複・`@torch.no_grad()`・文書表記・`stop.rs` 計測/クリーンアップを修正）。

### 9.8 再現

集計は `docs/eval_set/results/issue-131-holdout-{frozen,secondary,tight-white-58,tight-white-51}-v1.json`と、`issue-131-posthoc-normal-vs-v2-v1.json`、`issue-131-dev-followup-v1.json`（いずれも認識文は含まない）。重みと音声は `bench_data/` にあり、Git には含めない。

```powershell
python scripts/eval_haas_weights.py --output bench_data/results/issue-131/<新しいフォルダ> `
  --manifest jvs-quiet-clean-holdout-v1 --tight --noise-dbfs -51 `
  --front-end quiet_whisper --front-end quiet_whisper_v2 --model base=<Haas-629M-ja-v1.5-Q8_0.gguf> `
  --compare quiet_whisper/base:quiet_whisper_v2/base
```

重みの学習・合成は `scripts/build_weight_space_pool.py` と `scripts/haas_weight_space.py`（`train`、`export`）で行う。

## 参考文献

- T. Itoh, K. Takeda, and F. Itakura, "Analysis and recognition of whispered speech," ASRU 2001 / Speech Communication, 2005.
- Chang et al., "End-to-end Whispered Speech Recognition with Frequency-weighted Approaches and Pseudo Whisper Pre-training," IEEE SLT 2021, arXiv:2005.01972.
- Takamichi et al., JVS corpus, arXiv:1908.06248.
