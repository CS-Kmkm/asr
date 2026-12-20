# Phase 4 の作業契約（#113）：囁き声・小声に強いローカル日本語ASRの研究開発とRust製品への還元

対象Issue: [Issue #113](https://github.com/CS-Kmkm/asr/issues/113)（先行Phase: #110 評価基盤・#111 入力安全性・#112 UX/文章補正ガードは完了済み）

## 1. 問題設定・目的・非スコープ

既存の無料音声入力への機能追従にとどまらず、日本語を中心に **既存ASRモデルの重みを更新しない信号処理・VAD・推論制御の工夫** によって、深夜・図書館・共有オフィス等で求められる **小声（低振幅の有声音）および実囁き声（声帯振動を欠く無声発話）** に対するローカル音声入力の実用性を科学的に検証し、有効性が実証された手法のみを明示的 opt-in 機能として Rust 製品へ還元する。

### 厳守する境界条件（非スコープ・安全性）
- **既定経路の非変更**: 通常モード（`quietMode = false`、既定）の音声処理・VAD・既定モデル・クリップボード保護・マイク切断優先順位（`StreamFailure` / `MicrophoneDisconnected`）・同意境界は一切変更しない。
- **学習・課金の非実施**: モデル重みのファインチューニングや有料クラウドAPI課金は本Issueでは実施しない。学習なし手法の上限を定量化したうえで、追加学習が必要な領域のみ根拠・コスト・ライセンスを別提案として切り分ける。
- **データ保護**: 研究用音声（JVS等）・変換WAV・正解文字列・認識文字列は Git 管理外（`bench_data/`, `.ai/`）に厳格隔離し、リポジトリには本文を含まないハッシュ lock（`docs/eval_set/public/*.lock.json`）、合成数学波形の Golden Vector、および公開可能な集計統計のみを保存する。

---

## 2. 一次情報レビュー（音響理論・現行ボトルネック・データセット・学習重複）

### 2.1 音響特性の一次文献レビュー（小声 vs 実囁き声）
1. **Itoh, Takeda, & Itakura (ASRU 2001 / Speech Communication 2005, *"Analysis and recognition of whispered speech"*)**:
   - 実囁き声（true whispered speech）は声帯振動を伴わない声門乱流雑音を音源とするため、基本周波数 $F_0$ および低域（100–400 Hz）の高エネルギー高調波成分が消失する。
   - 通常有声音（約 $-6$ dB/oct の負のスペクトル傾斜）に比べ、囁き声は **スペクトル傾斜（spectral tilt）が平坦〜高域寄り** であり、かつ声門開大に伴う音響結合により **低次フォルマント（$F_1, F_2$）が高周波側へシフト** する。
   - したがって、通常発話の振幅を単純減衰させた「小声（quiet voiced speech）」と「実囁き声（whispered speech）」は音響的に異なる現象であり、前処理・VAD・ASR音響ミスマッチへの影響を分離して評価しなければならない。
2. **Chang et al. (arXiv:2005.01972 / IEEE SLT 2021, *"End-to-end Whispered Speech Recognition with Frequency-weighted Approaches and Pseudo Whisper Pre-training"*)**:
   - 囁き声の識別情報が中〜高周波帯域に残存することに着目した周波数重み付け SpecAugment / 周波数分割 CNN（学習あり研究）。
   - 本研究は **追加学習なし（frozen ASR weights）** であるため、同論文の効果をそのまま仮定しない。同知見は (a) 低域ハム雑音と無声囁き声を識別する **高域エネルギー併用デュアル特徴VAD**、および (b) **線形スペクトル傾斜補正フィルタ（仮説として `dev` で小規模検証し、凍結ASR特徴抽出器とミスマッチを起こす場合は棄却）** の設計根拠として用いる。

### 2.2 現行 `asr` 実装のボトルネック一次診断（ソースコード確認）
`src-tauri/src/audio/dsp.rs` および `src-tauri/src/audio/vad.rs` の精査により、小声・囁き声が認識前に脱落・劣化する4つの機構を特定した。
1. **AGC 増幅上限（`4.0x` = +12 dB）**: `enhance_audio_with_vad` の `(0.1 / measured_rms).clamp(0.5, 4.0)` により、入力 RMS `< 0.0025` の発話は増幅後も `0.01` に届かず最終ゲートで棄却される（Phase 3 日常評価で低振幅音声 `fleurs-ja_jp-test-10447557607007750141` [30ms RMS p95 = 0.20%] が落ちた事象と一致）。
2. **ノイズフロア推定の誤爆と弱音抑圧**: `silent_noise_floor` が `vad.rms_threshold (0.01)` 未満の全 20ms フレームの中央値をノイズフロアと推定するため、小声・囁き声フレーム自体をノイズフロアと誤認し、`suppress_stationary_noise`（既定 `Medium`: `minimum_gain = 0.20`、`High`: `0.08`）が無声子音や囁き区間をさらに減衰させる。
3. **単一フルバンド RMS ゲートと Hangover 不在**: `EnergyVad` が 20ms フルバンド RMS `>= 0.01`・累積 `>= 100 ms` のみを要求し、ヒステリシス/hangover や高周波摩擦エネルギー経路を持たないため、低域 $F_0$ を欠く囁き声が `NoVoiceDetected` となる。
4. **ASRモデルの音響ミスマッチと無音幻覚のトレードオフ**: ゲインを単純に引き上げると背景ハム雑音が増幅され、特に Whisper 系デコーダ（VADオフ時の無音定型句出力）の幻覚リスクが高まる。

### 2.3 データセット・ライセンス・学習データ重複管理
| データセット / 層 | 用途・構成 | ライセンス・権利条件 | Git / 再配布ポリシー |
|---|---|---|---|
| **JVS Corpus (`jvs_ver1`)** `whisper10` | 100話者 × 各10発話（実囁き声、計1,000発話）。`dev` / `holdout` 話者完全分離 | 非商用研究・個人利用可、**音声再配布禁止**。台本は JSUT 由来、タグは CC BY-SA 4.0（Takamichi et al., arXiv:1908.06248） | 音声・参照文は `bench_data/`（Git除外）のみ。`docs/eval_set/public/jvs-whisper-{dev,holdout}-v1.lock.json`（ID・SHA256のみ）を保存 |
| **JVS Corpus (`jvs_ver1`)** `parallel100` | 同一100話者の通常読み上げ音声（同一話者対照・通常発話非劣化検証） | 同上 | 同上（`jvs-parallel-{dev,holdout}-v1.lock.json`）。`sha256("jvs:<speaker>")` により `whisper10` と同一の話者分割を保証 |
| **低音量通常発話層 (`quiet_clean` / `quiet_noisy`)** | `jvs:parallel100` / `practical-ja` から固定seedで減衰（`-24 dB`, `-30 dB`）および定常環境雑音重畳を生成 | 元コーパスの条件を継承 | `bench_data/` 内で決定的に再生成（Git除外）。小声（有声）と実囁き（無声）の分離評価に使用 |
| **非音声・幻覚層 (`nonspeech`)** | デジタル無音、定常60Hzハム＋ピンク室温雑音、無声呼気/摩擦バースト（正解 `""`） | 自作合成波形（権利制約なし） | 決定論的スクリプトで生成し、VAD誤通過率・ASR無音幻覚率を測定 |
| **既存実用セット (`practical-ja-*-v1`)** | FLEURS `ja_jp` + JVNV `regular`（Phase 1–3 共通回帰ベースライン） | CC BY 4.0 / CC BY-SA 4.0 | 既存 lock をそのまま使用し、通常音声の非劣化を確認 |

- **限界の明記**: JVS はプロ話者・スタジオ収録であるため、JVS での改善をもって実環境マイク一般での性能を主張しない。
- **学習データ重複リスク**: JSUT 台本は日本語公開データで広く使われており、Whisper (`large-v3-turbo`)、Haas-ja-v1.0、Parakeet Japanese、Qwen3-ASR (`0.6B` / `1.7B`)、ReazonSpeech (`k2-v2`) の事前学習における JVS 音声・JSUT 文の重複有無は完全には検証できない（「重複不明・JSUT文重複リスクあり」として扱う）。そのため、絶対CER順位だけでなく **同一モデル・同一音声内の前処理/制御有無による paired 差** を主たる科学的根拠とする。

---

## 3. 候補手法と事前登録採用ゲート（Pre-Registered Adoption Gate）

### 3.1 検証する学習なし候補手法（`dev` アブレーション対象）
- **Module A（下位パーセンタイル真ノイズフロア推定 ＋ SNR制限付き拡張AGC ＋ 弱音保護NS）**:
  - `< vad.rms_threshold` 中央値の代わりに、全20msフレームRMSの下位パーセンタイル（例: 10–15%点、下限 `0.000_2`）で定常ノイズフロアを推定し、連続弱音発話がノイズと誤認されるのを防ぐ。
  - AGC上限を `4.0x` (+12 dB) から拡張（例: 最大 `16.0x` = +24 dB）しつつ、**ノイズフロア増幅上限（`noise_floor * gain <= max_boosted_noise_rms`）** を設けることで、無音・定常雑音だけの録音を過剰増幅してASR幻覚を誘発することを防ぐ。
  - 小声/囁きモードでは定常ノイズ抑制の減衰下限を緩和（またはオフ切替）し、無声子音の削り取りを防ぐ。
- **Module B（高域エネルギー併用デュアル特徴VAD ＋ Hangover）**:
  - フルバンドRMS閾値の緩和に加え、1次差分プリエンファシス（$y[n] = x[n] - 0.97 x[n-1]$）による高域（約 1.5–6.5 kHz）RMS と低域に対する高域エネルギー比（クレスト/非定常性条件付き）を併用し、定常低周波ハムを弾きつつ無声囁き声を検出する。
  - 発話検出後の hangover（例: 120–200 ms）により語尾・無声拍の途切れを防ぐ。
- **Module C（スペクトル傾斜補正 / 帯域強調の仮説検証）**:
  - 囁き声の平坦なスペクトル傾斜に対する穏やかな低域シェルフ/プリエンファシス補正を `dev` で小規模検証する。**改善が一貫しない、または通常声/他モデルを悪化させる場合は棄却し製品へ入れない。**
- **Module D（既存ローカルASRモデルのゼロショット比較とデコード設定/低信頼再デコード）**:
  - ローカル実行可能な `faster-whisper (large-v3-turbo, CUDA)`、`speech.cpp Haas-ja-v1.0 (Vulkan Q8_0)`、`speech.cpp Parakeet Japanese (Vulkan Q8_0)`、`speech.cpp Qwen3-ASR 0.6B / 1.7B (Vulkan Q8_0)`、`sherpa-onnx ReazonSpeech k2-v2` を同一 `dev` 条件でゼロショット比較する。
  - Whisper の `no_speech_threshold` / `log_prob_threshold` 調整や低信頼時の再デコードは、CER改善幅と追加遅延（p50/p95）・VRAMコストのトレードオフを `dev` で測定して採否を決める。

### 3.2 凍結 `holdout` における製品採用ゲート（すべて満たした手法のみ Rust 本番へ統合）
パラメータ探索は `dev` のみで完結させ、凍結後の `holdout` は1回のみ評価する。
1. **囁き声・小声での有意な改善**:
   - `jvs-whisper-holdout`（実囁き）および `quiet-holdout`（低音量通常発話）において、通常モード baseline 比で **E2E 正規化 CER が相対 10.0% 以上改善**（または条件付きCERを悪化させずに **VAD誤拒否率が 15.0 pt 以上改善**）し、発話/話者単位の paired bootstrap（$B=2000$）95% 信頼区間の上限が `< 0`（有意改善）であること。
2. **通常発話での非劣化**:
   - `jvs-parallel-holdout`（通常発話）において、opt-in モード有効時でも E2E 正規化 CER の悪化が **+0.50 pt 以内** であること。
   - 既定の通常モード（`quietMode = false`）では、既存 Rust `enhance_audio_with_vad` / `EnergyVad` と **出力・判定が完全一致（回帰ゼロ）** であること。
3. **無音・雑音幻覚の非悪化**:
   - `nonspeech-holdout` のデジタル無音で幻覚率（非空出力率）**0%**、定常微弱雑音での幻覚率増加が baseline 比 **+5.0 pt 以内** であること。
4. **性能・リソース予算**:
   - DSP/VAD の CPU 処理時間が 10秒音声あたり **5.0 ms 未満**。
   - Python 研究コードと Rust 移植コードの間で、合成 Golden Vector（`docs/eval_set/whisper_dsp_golden_v1.json`）に対する波形最大絶対誤差 `<= 1e-5`（`f32`）および VAD 判定 100% 一致を満たすこと。

---

## 4. タスク分割とマルチエージェント実行計画（Neon Subagent × Worktree × Claude Opus 5.5）

コーディネータ（メインセッション）が全体の設計凍結・実験判断・統合検証を担い、各実装スライスは **Gemini 4 Neon サブエージェント** が専用 `git worktree`（`.ai/worktrees/<slice>`）を構築して **Claude Code (`claude-opus-5-5`, `--effort high`)** を指揮・検証し、さらに **別のクリーンな読み取り専用 Gemini 4 Neon サブエージェント** がクロスモデル独立監査を行う。

| Wave / Slice | 担当・Worktree | 所有ファイル（Disjoint Write Set） | 完了条件・検証 |
|---|---|---|---|
| **Task 0** | Main Coordinator (`feat/issue-113-whisper-asr`) | `docs/tasks/issue-113-phase4-whisper-asr.md` | 一次文献レビュー・仮説・事前登録ゲート・分割計画の凍結とコミット |
| **Wave 1 / Task 1A** | Neon Subagent → Worktree `w1a-jvs-data` → Opus 5.5 | `scripts/bench_data.py`, `scripts/build_whisper_eval_strata.py`, `asr_worker/tests/test_bench_data.py`, `docs/eval_set/public_datasets.md` | `jvs:whisper10` / `jvs:parallel100` 取得・話者完全分離 pool・lock 生成、小声（減衰/雑音）および非音声（無音/ハム/呼気）層別 manifest 生成、単体テスト合格＋独立Neon監査 |
| **Wave 1 / Task 1B** | Neon Subagent → Worktree `w1b-research-dsp-eval` → Opus 5.5 | `scripts/whisper_dsp_research.py`, `scripts/bench_asr.py`, `scripts/score_asr.py`, `asr_worker/backends.py`, `asr_worker/tests/test_whisper_research.py`, `asr_worker/tests/test_bench_script.py`, `asr_worker/tests/test_score_manifest.py`, `asr_worker/tests/test_faster_whisper.py` | 現行Rust DSP/VADの精密Python参照実装＋候補Module A/B/C、`bench_asr.py --front-end` 連携、Whisper閾値/信頼度観測、`score_asr.py` のVAD通過率/誤拒否率/幻覚率/条件付きCER/paired bootstrap 95% CI 実装、単体テスト合格＋独立Neon監査 |
| **Wave 2** | Main Coordinator + Sandboxed/Local GPU Benchmark | `docs/eval_set/public/jvs-*.lock.json`, `docs/eval_set/results/issue-113-*.json`（実音声・生出力は `bench_data/` に隔離） | JVS実アーカイブ検証・lock凍結、5モデルゼロショット比較、`dev` アブレーション完走、採用構成の凍結、`holdout` 1回評価と採用ゲート判定 |
| **Wave 3 / Task 3A** | Neon Subagent → Worktree `w3a-rust-dsp-asr` → Opus 5.5 | `src-tauri/src/audio.rs`, `src-tauri/src/audio/dsp.rs`, `src-tauri/src/audio/vad.rs`, `src-tauri/src/types.rs`, `src-tauri/src/settings.rs`, `src-tauri/src/commands.rs`, `src-tauri/src/asr.rs`, `src-tauri/src/live_dictation/segmentation.rs`, `docs/eval_set/whisper_dsp_golden_v1.json` | 採用ゲート通過手法の Rust `AudioProcessingProfile::QuietWhisper` 移植、Golden Vector 同等性テスト、通常モード完全非変更・切断優先順位維持、`cargo test` / `clippy` 合格＋独立Neon監査 |
| **Wave 3 / Task 3B** | Neon Subagent → Worktree `w3b-frontend-ux` → Opus 5.5 | `src/types.ts`, `src/api.ts`, `src/i18n.tsx`, `src/pages/SettingsPage.tsx`, `src/components/SettingsRepairBanner.tsx`, `src/__tests__/*` (settings関連), `scripts/test-settings-repair.mjs` | 明示的 opt-in「小声・囁きモード（Quiet / Whisper mode）」設定UI・i18n（日英）・設定修復ラベル・録音中ガード、Vitest & `node --test` 合格＋独立Neon監査 |
| **Wave 4 / Task 4** | Neon Subagent → Worktree `w4-docs` → Opus 5.5 + Final Audit | `docs/whisper_speech_research.md`, `README.md`, `docs/tasks/issue-113-phase4-whisper-asr.md` | Python vs Rust 同一入力出力/精度/速度比較、全CI回帰チェック、研究ノート（仮説・アブレーション・失敗分析・棄却理由・追加学習要否提案）・README更新、最終独立監査 |

---

## 5. 進捗と検証記録

- 2026-12-14: Phase 4 作業契約・一次文献レビュー・事前登録採用ゲート・Wave 1〜4 分割計画を作成。
- **Wave 1（データ・研究基盤）**: `jvs:whisper10`／`jvs:parallel100` の取得と話者分離分割、小声・非音声層の manifest 生成、現行 Rust DSP/VAD の Python 参照実装と Module A/B/C 候補、`bench_asr.py --front-end` 連携、`score_asr.py` の VAD通過率／誤拒否率／幻覚率／条件付きCER／paired bootstrap 95% CI を実装。
- **Wave 2（実データ評価）**: `jvs_ver1.zip`（SHA-256 `37180e2f87bd1a3e668d7c020378f77cebf61dd57d4d74c71eb0114f386a3999`、3,536,595,425 bytes）を検証。`whisper10` 1,000 WAV、`parallel100` 9,997 WAV（上流で3件欠落）、`whisper10` のユニーク発話ID 505件（`parallel100` と5件・`nonpara30` と500件が重複）のため、`whisper10` と `parallel100` は同一話者・別文として扱う。`int(sha256("jvs:<speaker>").hexdigest(), 16) % 100 < 50` で `holdout` 55話者／それ以外で `dev` 45話者。
  - 5モデルのゼロショット `dev` 比較（Haas-ja-v1.0、Parakeet Japanese、Qwen3-ASR 0.6B／1.7B、faster-whisper `large-v3-turbo`）を実施。3.1 節の `sherpa-onnx ReazonSpeech k2-v2` は run 集合に含めていない。
  - `dev` 較正: ノイズフロア増幅上限 `0.0045` が `DualFeatureVad::FULLBAND_RMS` と一致して定常ハム `10/10` を誤通過させたため `0.0028` に変更し、誤通過 `0/10`。
  - `dev` アブレーションで Module A + B（`quiet_whisper`）を採用。Module C（`quiet_whisper_tilt_lowboost`・`quiet_whisper_preemph`）と Module D の Whisper デコード閾値緩和は、非音声の悪化・実囁き声CERの悪化・CER効果なし（遅延も層により増減し一貫性なし）のため棄却し、Rust へ移植しない。
  - 凍結 `holdout` を1回評価（Haas、faster-whisper `large-v3-turbo`、Qwen3-ASR 1.7B）。集計は `docs/eval_set/results/issue-113-whisper-research-v1.json`。
- **Wave 3A（Rust）**: `AudioProcessingProfile::QuietWhisper`（Module A + `DualFeatureVad`）を移植。`Normal` は変更なし。Golden Vector（`docs/eval_set/whisper_dsp_golden_v1.json`）6ベクトル × 2プロファイルの12 run がビット一致（`max_abs_sample_error_f32 = 0.000e0`、VAD/指標 100% 一致）。`--release` の 10秒・16 kHz 音声の DSP + VAD は 1.467 ms（小声）／1.456 ms（60 Hz ハム）／1.458 ms（デジタル無音）。
- **Wave 3B（UI）**: 明示的 opt-in の `quietMode`（Settings → Input →「小声・囁きモード」、既定オフ、録音中は変更不可）と日英 i18n、設定修復ラベルを追加。
- **Wave 4（文書・統合確認）**: 研究ノート [docs/whisper_speech_research.md](../whisper_speech_research.md) と README を更新。`feat/issue-113-whisper-asr` の統合 CI はすべて PASS（`cargo clippy --all-targets -- -D warnings` 警告0、`cargo test --lib` 1094 passed／0 failed／13 ignored、`pnpm exec tsc --noEmit`、Vitest 21 files／256 tests、`pnpm build`、`node --test` 12/12、Python `unittest` 203 tests、`score_asr.py --self-test`）。

### 5.1 採用ゲート判定（凍結 `holdout`、`normal` → `quiet_whisper`、paired bootstrap `B=2000`、`seed=20261214`）

| ゲート | Haas-ja-v1.0 | faster-whisper `large-v3-turbo` | Qwen3-ASR 1.7B |
|---|---|---|---|
| 1. 実囁き `jvs-whisper-holdout-v1` | −3.20 pt（−43.37%、utt [−6.37, −0.85]、spk [−6.02, −0.83]）通過 | −2.61 pt（−28.21%、utt [−5.62, −0.46]、spk [−5.24, −0.41]）通過 | −1.90 pt（−19.16%）だが utt [−4.87, +0.28]・spk [−4.58, +0.18] がゼロをまたぎ、FRR改善 −4.00 pt も 15.0 pt 未満のため**未達** |
| 1. 遠距離囁き `jvs-whisper-dist-holdout-v1` | −52.89 pt（−92.14%、utt [−63.38, −43.02]）通過 | −52.09 pt（−88.69%、utt [−62.22, −42.41]）通過 | −51.05 pt（−86.31%、utt [−61.24, −41.38]）通過 |
| 1. 小声 `jvs-quiet-clean-holdout-v1` | −4.81 pt（−60.20%、utt [−9.16, −1.46]、spk [−9.93, −0.84]）通過 | −5.00 pt（−47.92%、utt [−9.36, −1.66]、spk [−9.92, −1.27]）通過 | −4.49 pt（−39.19%、utt [−8.61, −1.30]、spk [−9.32, −0.86]）通過 |
| 2. 通常発話 `jvs-parallel-holdout-v1`（`<= +0.50 pt`） | +0.00 pt 通過 | −0.33 pt 通過 | +0.05 pt 通過 |
| 3. `nonspeech-holdout-v1`（VAD通過 / 幻覚） | 10/30 / 10/30 → 10/30 / 10/30（+0.00 pt）通過 | 同左 通過 | 同左 通過 |
| 4. DSP/VAD `< 5.0 ms`・Golden Vector | 1.467 ms、誤差 `0.000e0`、VAD 100% 一致（モデル非依存）通過 | 同左 | 同左 |

- `nonspeech-holdout-v1` でVADを通過する10件は無声呼気バーストで、デジタル無音と定常ハムはVADで棄却され幻覚は出ない。
- `jvs-quiet-noisy-holdout-v1` は3モデルとも CI がゼロをまたぐ（Haas +0.14 pt、Whisper −0.46 pt、Qwen 1.7B −0.24 pt）。定常雑音で `percentile_noise_floor` が高く、`0.0028` の増幅上限がゲインを制限するため（幻覚防止のための意図した挙動）。
- `practical-ja-smoke-v1` は3モデルとも点推定で改善（−1.42〜−1.66 pt、VAD 59/60 → 60/60）だが CI はゼロをまたぎ、非劣化の確認として扱う。
- 結論: Haas と Whisper では Gate 1〜4 をすべて満たしたため、Module A + B を `QuietWhisper` として opt-in 統合した。Qwen3-ASR 1.7B は実囁き層の CER 改善が有意でない点を研究ノートに明記する。

### 5.2 未完了事項と既知の制限

- JVS はプロ話者のスタジオ収録であり、実環境マイク・遠距離収音への汎化は主張しない。
- 高振幅の無声呼気バースト（`nonspeech` の 10/30）は `Normal`・`QuietWhisper` の両方でVADを通過する。囁き声を落とさずに弾くには軽量なニューラルVAD（Silero 等）が必要と考えられ、今後の課題とする。
- `quietMode: true` と `incrementalFinalAsr: true` を同時に有効にした場合、`src-tauri/src/live_dictation/incremental.rs` の区間境界判定は従来の `0.01` エネルギー閾値のまま（`incrementalFinalAsr` の既定は `false`）。
- Windows デスクトップでの実マイク録音による E2E 確認と WebView2 の表示確認は、このブランチでは未実施。
- 追加学習は開始していない。実環境の囁き声で VAD 通過後の条件付きCERが高いまま残ると確認できた場合に限り、データ・ライセンス・コスト・価値の基準（研究ノート 8 章）を満たす別Issueとして提案する。
