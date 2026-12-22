# QuietWhisper v2 と Haas-ja-v1.5 重み空間介入の作業契約（#131）

対象: [Issue #131](https://github.com/CS-Kmkm/asr/issues/131)。前提となる結果は [研究ノート](../whisper_speech_research.md)。

**Goal**: 実環境の小声・囁き声でゲイン崩壊とエンドポイントロックを起こさない `QuietWhisper` に置き換え、
Haas-ja-v1.5 の重みへの直接介入が条件付きCERを改善するかを、凍結 `holdout` で判定する。

**Scope**: `src-tauri/src/audio*`、`live_dictation/{segmentation,incremental}.rs`、`commands.rs::capture_config`、
`scripts/whisper_dsp_research.py` と評価連携、重み介入スクリプト（新規）、関連テスト・文書。

**Non-scope**: `Normal` プロファイルの挙動、既定モデル、UI。配布用の重みは作らない。

**Constraints**

- 定数の探索は `dev` だけで行い、凍結後に `holdout` を1回評価する。
- 既存の重み・結果は上書きしない。JVS 由来の重みは `bench_data/`（Git 管理外）に隔離し、個人利用に限る。
- `Normal` の出力は Golden Vector とビット一致を保つ。

## Part A の仕様（凍結）

記号: `f32` 演算は Rust と同じ丸め、`f64` は累積にのみ使う。フレームは 20 ms。

### A1. ノイズフロア `minimum_statistics_floor(samples, rate) -> f32`

1. 完全な 20 ms フレームごとの `meter().rms` を求める。完全なフレームがなければ全体を1フレームとする。
2. 先頭から続くデジタル無音フレーム（RMS `< 1e-5`）を除く（デバイス起動直後のゼロ埋め対策）。残りがなければ `1e-5`。
   残りの途中・末尾にあるデジタル無音は、全体の1/5未満なら欠落とみなし、両隣のフレームとともに除く。1/5以上なら本当の背景とみなし、`1e-5` とする
   （監査後の修正。短いゼロ列で床が崩れ、室内雑音を発話と誤る問題への対策）。
3. 連続5フレーム（不足時は全フレーム）の平均パワー（RMS を `f64` 化して二乗、窓ごとに先頭から加算して個数で割る）の最小値の平方根を
   `f32` に丸め、`1e-5` で下限を取る。

### A2. 増幅

1. 既存の `sanitize_and_high_pass`。
2. 特徴量をモデル側で正規化するモデル（`speech-cpp` の Haas / Parakeet）では波形ノイズゲートを**使わない**。
   それ以外のモデルは、設定が Off でなければ従来の `apply_noise_gate(floor * 1.6, 0.70)` を A1 の床で使う。
   `CaptureConfig` に `feature_normalized_model: bool`（既定 `false`）を追加し、`capture_config` が設定し、`prepares_like` が比較する。
3. 自動ゲイン有効かつ RMS `> 1e-4` のとき `auto = clamp(0.08 / rms, 0.5, 16.0)`。
   さらに `manual * peak * auto > 0.9` なら `auto = 0.9 / (manual * peak)`（`peak` はゲート後の有限値絶対値の最大、`f32`）。
   ノイズ増幅上限と手動ゲインの割り戻しは廃止する。出力ピークは `0.9` 以下で、`soft_limit` の非線形域に入らない。
4. 自動ゲイン無効時は手動ゲインだけを掛ける。

### A3. `DualFeatureVad`

`floor` と `hf_floor` を、増幅後の波形と係数 `0.97` のプリエンファシス波形のフレームRMSから A1 の規則で求める。

- 発話: `rms >= max(0.0045, 1.5 * floor)`、または
  `hf_rms >= max(0.0032, 1.5 * hf_floor)` かつ `hf_rms / max(rms, 1e-6) >= 0.55` かつ `rms >= 1.2 * floor`。
- 継続（エンドポイント用）: 発話、または `rms >= max(0.0009, 1.5 * floor)`。
- 開始2フレーム・hangover 6フレーム・最小発話 80 ms は変更しない。

較正の根拠（`dev`、白色・ピンク雑音 −62〜−51 dBFS、発話後1秒の室内雑音）: 継続倍率 1.3 はピンク雑音で終端成立 58〜86%、1.5 は 98〜100%。
発話倍率 2.2 は −51 dBFS 白色雑音下の小声を 24% しか通さず、1.5 は 94%。定常ハムの誤通過はどちらも 0/10。

### A4. ライブ経路

- `segmentation::VoiceGate` を `incremental.rs` と共有し、`find_boundary` と無音区間の再確認がプロファイルの判定を使う。
  区間の再確認では、床を録音全体から求めたうえで該当区間のフレームを調べる。`Normal` の挙動は変えない。
- `AudioProbe::quiet_after_voice` は、quiet プロファイルで尾部の最小フレームRMSの2倍未満のフレームを「確実な発話」とみなさない。
  定常雑音を発話と誤認して終端解析を省略しないため。

### A5. 呼気バーストの複合ゲート（最終認識のみ）

`dev` での根拠（アプリと同じく増幅後の音声を、ピン留めした GGUF で判定）:

| 閾値 | 止めた呼気バースト由来の文字列 | 0.5〜1秒に切った小声・囁き声の誤却下 |
|---|---|---|
| 0.1 | 1/5 | 0/383 |
| **0.15** | 3/5 | 1/383 |
| 0.2 | 5/5 | 6/383（すべて囁き声） |

誤却下すると録音が失われるため、`0.15` を採る。文単位の実音声では、`0.15` の誤却下は `dev` で0件。
speech.cpp 0.20.0 の worker は認識の信頼度を返さないため、短い出力で代用する。

次をすべて満たすときだけ、最終認識の結果を「音声なし」として扱う。

1. quiet プロファイルで、ネイティブ `speech-cpp` を使っている。
2. 音声が 8 秒以下で、認識結果が1文字以上、空白・句読点を除いて12文字以下。
3. `speech vad`（ピン留めした Silero v6.2、CPU、閾値 `0.15`、最小発話長 0 ms）が発話区間を1つも返さない。

Silero のファイルがない、検証に失敗した、起動に失敗した、または時間切れの場合は、認識結果をそのまま使う（失敗時開放）。
ファイルがなければ、次回以降のために裏で取得する（約1.2 MB、Hugging Face の固定リビジョン）。`offline_only` では取得しない。
破損したファイルは自動修復せず、ゲートは働かないままになる。
通常プロファイルと、長い出力の経路では子プロセスを起動しない。

## Part B の仕様（`holdout` を開く前に凍結）

1. 方法: 同じ発話のクリーン音声を教師、劣化音声を生徒として、エンコーダ出力（`joint.enc` 後）を蒸留する。書き起こしは使わない。
   更新は LoRA ランク16（エンコーダ層0〜11、`sub.out`、`joint.enc`）だけで、KDA 予測ネットワークは変更しない。
2. 学習データは `bench_data/weights/issue-131-train-pool-v1`。`holdout` とは話者も文も重ならない。
   `dev` とは話者を共有し、JVS の一部と `practical-ja` の FLEURS 項目の多くは文も同じなので、`dev` の改善幅は楽観側に偏る。
3. 合成は `W = W0 + alpha * dW_whisper + beta * dW_noisy`。`dev` の比較から `alpha = 0.5`、`beta = 1.0` に固定する。
4. 判定: v2 前段のもとで重みを `W0` と比べる。`jvs-quiet-noisy-holdout-v1` の条件付きCERの発話単位95%信頼区間の上限が0未満で、
   かつ `jvs-whisper`・`jvs-parallel`・`practical-ja` の `holdout` の悪化が点推定で `+0.50 pt` 以内のときだけ「有効」とする。
   満たさなければ不採用とし、`holdout` の結果から係数を選び直さない。
5. 有効と判定しても既定モデルは変えない。JVS 由来の重みは個人のローカル利用に限る。

## Acceptance criteria

1. タイト録音（無音5〜10%）・−58〜−51 dBFS 雑音・ライブ区間分割の回帰テストが Rust にある（`cargo test --lib`）。
2. Python 参照実装と Rust が `docs/eval_set/whisper_dsp_golden_v2.json` で誤差 `1e-5` 以内、VAD 判定が一致する。
3. 凍結 `holdout` で現行 `QuietWhisper` に対する条件付きCERと雑音下CERの差を paired bootstrap 95% CI で報告し、有意かどうかを判定する。
   通常発話の悪化は `+0.50 pt` 以内。
4. `cargo clippy --all-targets -- -D warnings` と Python テストが通る。
5. Issue が求める Gemini Neon による独立監査。

## Status

- Part A: 実装済み（A5 を含む）。受け入れ条件1・2・4は達成。
- 受け入れ条件3: 報告済み。標準 `holdout` 4層では有意な改善がなく、通常発話の悪化もない。タイト録音＋−51 dBFS では有意に改善した。
- Part B: 判定基準4を満たさず不採用。既定の重みは変えない。
- 結果と限界は[研究ノート9章](../whisper_speech_research.md#9-quietwhisper-v2-と-haas-ja-v15-重み空間介入131)。
- 未完了: Gemini Neon による独立監査（受け入れ条件5）、Windows 実機での実マイク確認。
