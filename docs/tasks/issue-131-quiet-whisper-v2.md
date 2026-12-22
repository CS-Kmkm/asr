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

### A5. 呼気バーストの複合ゲート

「短尺 × ニューラルVAD非音声 × 短出力」で抑制する案。speech.cpp 0.20.0 の worker は認識の信頼度を返さない。
Silero が実囁き声を十分に残すと `dev` で確認できた場合だけ実装する。

## Acceptance criteria

1. タイト録音（無音5〜10%）・−58〜−51 dBFS 雑音・ライブ区間分割の回帰テストが Rust にある（`cargo test --lib`）。
2. Python 参照実装と Rust が `docs/eval_set/whisper_dsp_golden_v2.json` で誤差 `1e-5` 以内、VAD 判定が一致する。
3. 凍結 `holdout` で現行 `QuietWhisper` に対する条件付きCERと雑音下CERの差を paired bootstrap 95% CI で報告し、有意かどうかを判定する。
   通常発話の悪化は `+0.50 pt` 以内。
4. `cargo clippy --all-targets -- -D warnings` と Python テストが通る。
5. Issue が求める Gemini Neon による独立監査。

## Status

Part A: 仕様凍結、実装中。Part B: F16 重みの取得と可否確認中。
