# ASRワーカー JSONLプロトコル仕様

本ドキュメントは、Rust側クライアント (`src-tauri/src/asr.rs` の `JsonlTranscriber`) と
Pythonサイドカーワーカー (`asr_worker/worker.py`) が交わすJSON Linesプロトコルを規定する。
v1(現行)仕様は実装と1対1で対応し、v2拡張提案は未実装である旨を明記して隔離する。

関連文書:

- 実装計画書 `docs/local_ai_voice_input_implementation_plan.md` §7.2(主要インターフェース)
- ADR-0002 `docs/adr/0002-batch-asr-v1.md`(録音停止後の一括認識)
- 要件 R-006(フローティングUI、Escキャンセル要件)

---

## 1. 概要

### 1.1 トランスポート

- 通信路はワーカープロセスの **stdin / stdout** である。stderrは診断ログ専用であり、
  プロトコルメッセージを含まない。
- JSONL用に元のstdoutのfdを複製し、通常のPython出力とネイティブのfd 1はstderrへ向ける。
  応答・進捗・キャンセル応答は同じロック付きwriterから出力する。
- **1行に1メッセージ**(JSON Lines)。リクエスト・レスポンスはいずれも単一のJSONオブジェクトで、
  末尾に改行 (`\n`) を付与して送出する。
- 文字エンコーディングは **UTF-8** である。ワーカーは `ensure_ascii=False` で応答を直列化するため、
  非ASCII文字はエスケープせずそのまま出力される。
- Windows の ANSI コードページに依存しないよう、デスクトップ側は Python 起動時に
  `PYTHONUTF8=1` と `PYTHONIOENCODING=utf-8` を設定し、ワーカー側も標準入出力を UTF-8 に再設定する。
- ワーカーの応答はコンパクト形式(区切りに余分な空白を含まない)で出力される。
- 1リクエストにつき必ず1レスポンスが返る、同期的な request/response 往復モデルである
  (ADR-0002 のbatch方式に対応)。ただし `load` に限り、レスポンスの前に同一 `id` の
  **進捗通知行**(`event: "progress"`、`ok` を持たない)が0行以上先行しうる(§2.2.1)。
- 例外として `cancel`(§2.5)だけは、別のリクエストの処理中に送ってよい。ワーカーは
  stdin を専用スレッドで読み続け、`cancel` には即座に応答する。それ以外のリクエストは
  受信順に1件ずつ処理し、受信順に応答する。`cancel` の応答と対象リクエストの応答の
  順序は不定である。
- Rust側はレスポンス1行のサイズに上限 (`MAX_RESPONSE_BYTES` = 8 MiB) を設けており、
  これを超える行はプロトコルエラーとして扱う。

### 1.2 プロセスライフサイクル

- Rust側がワーカーを **spawn** する。起動コマンドは既定で `python -m asr_worker` であり、
  `--backend` 引数または環境変数 `ASR_WORKER_BACKEND` でバックエンド
  (`vibevoice` / `faster-whisper` / `openai-compatible` / `speech-cpp` / `sherpa-onnx` / `transformers-asr` / `mock`、既定 `faster-whisper`)を選択する。
- ワーカーはstdinがEOFに達するか `shutdown` を受信するまでメッセージを処理し続ける。
- ワーカープロセスは **ステートフル**である。`load` 後に内部状態 `loaded = True` を保持し、
  `transcribe` はロード済みを前提とする。
- **ロード状態の復元はRust側の責務である。** ワーカーがクラッシュ・タイムアウト・
  プロトコル違反等で再spawnされた場合、ワーカー自身は前回のロード状態を記憶しない。
  Rust側 (`JsonlTranscriber`) が最後に成功した `load` の量子化設定 (`loaded_quantization`) を
  保持しており、再spawn時 (`ensure_running`) に自動的に `load` を再送してモデルロード状態を
  再現する。この再ロードも、それを必要とした `transcribe` のキャンセル信号で中断できる。
  ワーカー起動時には `hello`（§2.6）でバージョンを確認する。`health`（§2.7）で環境とモデル常駐状態を確認できる。
- `load` が失敗した場合、ワーカーは以前のモデルを解放済みである(ロード前に `unload` する)
  ため、Rust側は `loaded_quantization` を消去する。同じ量子化のモデルがすでに常駐している
  ワーカーへの `load` は送らずに成功とする(再spawn時の自動再ロード後に、UIの読み込み操作が
  二重にロードしないため)。

---

## 2. プロトコル v1(現行)

### 状態保持型Streaming（#82、v1への追加）

`sherpa-onnx` の `nemotron-3.5-streaming-560ms` は、固定revision・SHA256の
Nemotron 3.5多言語モデルを使います。録音ごとに推論状態を保持し、通常の
`transcribe` では約25秒を超える音声を無音部分で分割し、区間ごとに独立したstreamで処理します。

- `stream_start`: `session_id`（1〜128文字）、`sample_rate: 16000`、任意の `language`。
  BCP-47 localeの基本言語（ja-JP→jaなど）をstreamのlanguage optionへ設定し、nullは自動判定。
  同時に1セッションだけ。
- `stream_push`: 同じ `session_id`、先頭からの `offset`（サンプル数）、
  `samples`（1〜32000個の有限なfloat、範囲[-1,1]、16kHz mono）。順序違反・重複は拒否。
- `stream_flush`: 同じ `session_id`、送信済み全サンプル数の `offset`。
  末尾paddingと `input_finished()` 後に残りをdecodeし、セッションを解放。
- `stream_cancel` / `stream_close`: 同じIDのセッションを解放。旧IDは新セッションを解放しない。
- 応答は通常の `id`, `ok` に加え `session_id`, `offset`, `model`, `text`, `final`。
  `text` は毎回の全文置換で、追記用deltaではありません。flushだけ `final: true`。
  close/cancel応答は `session_id`, `closed: true`。
- load、batch transcribe、shutdown、streamの変更処理失敗・キャンセルで状態を破棄。
  worker再起動後は復元せず、デスクトップ側が録音全体のbatch認識へ戻ります。
- デスクトップのStreaming設定は既定OFF。Dictate/Translate/Edit/Askの録音中に使用し、
  Edit/Askの選択範囲・入力監視は各モードが保持します。Retryはbatch経路です。途中結果は表示のみです。
- `ASR_QWEN_DEMO_STREAMING=1` と `ASR_BACKEND=openai-compatible` の組合せは、通常のAudio Transcriptions APIの代わりに
  公式Qwenデモの `/api/start`, `/api/chunk`, `/api/finish` に接続します。`ASR_API_BASE_URL` は数値loopback HTTP originのみで、APIキーは送りません。
  モデル名は `qwen-demo:unverified`、言語は自動のみです。`stream_final_reusable=False` のためデスクトップは確定結果を再利用せず、録音全体の再認識を行います。
  サービスは別途用意したvLLM環境で稼働させます。状態保持型encoderではなく、蓄積音声を再投入するバッファ型です。
- Streamingは固定手動ゲインのraw音声を連続リサンプルします。全録音に基づく
  自動ゲイン・ノイズ抑制はbatch fallbackのみに適用するため、精度は比較評価が必要です。
- `ASR_OFFLINE_ONLY=1` は管理対象モデル・speech.cppの新規取得を拒否します。
  desktopは `HF_HUB_OFFLINE=1`, `TRANSFORMERS_OFFLINE=1` も設定します。

出典: [sherpa-onnx Nemotron](https://k2-fsa.github.io/sherpa/onnx/nemo/nemotron-streaming.html)、
[固定ONNXモデル](https://huggingface.co/csukuangfj2/sherpa-onnx-nemotron-3.5-asr-streaming-0.6b-560ms-int8-2026-06-11/tree/ab43d895f5985b1bbab8b6eac8607fcdc05343f3)、
[元モデル・ライセンス](https://huggingface.co/nvidia/nemotron-3.5-asr-streaming-0.6b)。
元モデルのrevision `ea30d66debe3740a08b573244286791d423d6b3e` のモデルカードで
OpenMDW-1.1を確認しています（[ライセンス本文](https://openmdw.ai/license/1-1/)）。
既存キャッシュの削除はモデルをアンロードしてアプリを終了し、管理対象の
`%LOCALAPPDATA%/LocalVoice/models/sherpa-onnx/nemotron-3.5-streaming-560ms/ab43d895f5985b1bbab8b6eac8607fcdc05343f3`
を利用者が明示的に削除します。更新はpin変更と検証を伴う別変更で行います。

#### 固定音声replayとの接続

`asr_worker.streaming_replay` は #86 の `scripts/bench_streaming.py` のadapter protocolを
実モデルのworker sessionへ接続します。実測は実装後の別工程で、次のコマンド自体は未実行です。
必要な依存・モデルを明示的に準備した後、既存の固定manifestを指定します。

```powershell
uv run scripts/bench_streaming.py --manifest bench_data/manifests/practical-ja-smoke-local-v1.json --output bench_data/results/nemotron-stream-new.json --adapter-cmd uv run --offline --extra sherpa-onnx -m asr_worker.streaming_replay --device cpu
```

CUDAは `--device cuda` に変更します。adapterは既定でモデルの新規取得を禁止します。
明示的なモデル取得を許す場合だけ `--allow-download` を指定します（既存の
`ASR_OFFLINE_ONLY=1` は解除しません）。入力PCM16を連続的に16kHzへ変換し、
partialは全文置換、flush後だけfinalを返します。stable保証は提供しないため
first stableは未計測です。原音に対する固定gain=1で、デスクトップの手動ゲインが1以外の場合と
同一条件とは見なしません。これはASRエンジン計測であり、Windowsの貼り付け成功やIMEは測りません。

`speech-cpp` は Windows x64/Vulkan 用の管理対象ローカルサーバーを起動します。
初回 `load` 時に固定revision・SHA256のランタイムとQ8_0重みを取得し、
`ASR_SPEECH_CPP_HOME`（未指定時 `%LOCALAPPDATA%/LocalVoice/speech.cpp`）に保存します。
`ASR_MODEL_ID` は `haas-ja-v1.0`、`parakeet-tdt_ctc-0.6b-ja`、`qwen3-asr-0.6b`、`qwen3-asr-1.7b` のいずれか。
この経路の量子化はQ8_0固定で、`quantization` は既存設定との互換のため受理します。
`health` のdeviceは `vulkan`、computeTypeは `Q8_0` です。Haas／ParakeetはCPUでTDTをデコードします。
このbackendではサーバーのdevice・weight_typeを検証し、devices一覧に照合したGPU名を
追加の `deviceName` フィールドで返します。未知の追加フィールドは既存クライアントで無視できます。
モデルごとの規則（`asr_worker/speech_cpp.py` の `MODELS`、カタログとテストで照合）:
Haas／Parakeetは日本語専用で、日本語以外の明示localeは `speech_cpp_language` になり、別backendへ自動送信しません。
自由文promptはサーバーが受け付けないため渡さず、アプリの認識後辞書置換を使います。
Qwen3-ASRは多言語で、localeの基本言語コードを `language` に、辞書のpromptを `prompt` にそのまま渡します
（localeなしはモデルの自動判定）。サーバーが報告するweight_typeは固定値（Q8_0）と一致する必要があります。

`sherpa-onnx` と `transformers-asr` はランタイム・アダプター（`asr_worker/runtime_adapter.py`）です。
`ASR_MODEL_ID` はアダプターが固定したモデルだけを受け付け（`sherpa-onnx`: `reazonspeech-k2-v2` / `nemotron-3.5-streaming-560ms`、
`transformers-asr`: `qwen3-asr-0.6b` / `qwen3-asr-1.7b`。それ以外は `invalid_model`）、初回 `load` 時に固定revision・
容量・SHA256のファイルをHugging Faceから取得して
`ASR_MANAGED_MODEL_HOME`（未指定時 `%LOCALAPPDATA%/LocalVoice/models`）`/<backend>/<model>/<revision>/` に保存します。
読み込みのたびに全ファイルを再検証し、不一致は既存ファイルを残して `model_artifact_invalid` で拒否します。
`ASR_DEVICE`（`auto` / `cpu` / `cuda`）でデバイスを選びます。`sherpa-onnx` の `auto` はCUDA実行プロバイダーが
実際に動いたと確認できなければCPUで読み込み直して `cpu_fallback` を通知し、`cuda` はエラー（`cuda_unavailable`）にします。
`transformers-asr` の `auto` / `cuda` はCUDA必須（なければ `gpu_unsupported`）で、CPUは `cpu` 指定時だけです。
`quantization` は互換のため受理しますが使いません（ONNX float32、CUDA時bfloat16 / CPU時float32）。
`health` は読み込み中のモデルについて、実際に動いたdevice・computeTypeに加え、
CUDA時のGPU名を `deviceName`、ランタイムと実行プロバイダー（例
`sherpa-onnx 2.0.1+cuda12.cudnn9 / ONNX Runtime 1.24.4 CUDAExecutionProvider`）を追加の `runtime` フィールドで返します。
ReazonSpeech k2は日本語専用で、日本語以外の明示localeは `language_unsupported` になります。約25秒を超える音声は
無音に近い位置で分割して認識し、キャンセルは分割の間で反映します。Qwen3-ASRは多言語で、promptを文脈として渡し、
キャンセルはトークン生成の間で反映します。入力はPCM WAVのみです（それ以外は `audio_unsupported`）。

この経路のエラーコードも§3の共通一覧に含めます。

### 2.1 共通事項

- すべてのリクエストは `id` フィールドを **必須**とする。`id` を欠くリクエストは
  `invalid_request` エラーになる。
- レスポンスはリクエストと同じ `id` をそのまま反映(エコーバック)する。Rust側は
  レスポンスの `id` がリクエストの `id` と一致することを検証し、不一致はプロトコルエラーとする。
- `id` の値の型はワーカー側では制約されない(数値・文字列いずれも許容され、テストでも双方が使われる)。
  ただしRust側クライアントは単調増加する整数 (`AtomicU64`, 初期値1) を採番する。
- 操作の指定キーは `command` を正とするが、後方互換のため `op` も受理する
  (`request.get("command", request.get("op"))`)。Rust側は常に `command` を送出する。
- 成功レスポンスは `"ok": true` を、失敗レスポンスは `"ok": false` と `error` オブジェクトを含む。
- リクエストやレスポンスに未知のフィールドが含まれても無視される(Rust側の型は必要フィールドのみを参照)。

エラー共通形式:

```json
{"id": 7, "ok": false, "error": {"code": "audio_not_found", "message": "..."}}
```

`id` が判定できない場合(JSON不正、JSONオブジェクトでない、`id` 欠落)、`error` の `id` は
`null` になる。

---

### 2.2 load 操作

モデルを指定の量子化設定でロードする。

**リクエストフィールド:**

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | 任意(数値/文字列) | 必須 | リクエスト識別子。欠落で `invalid_request`。 |
| `command` | `"load"` | 必須 | 操作名(`op` でも可)。 |
| `quantization` | 文字列 | 任意 | 量子化設定。既定値 `"4bit"`。文字列以外は `invalid_request`。 |

`quantization` に許容される値はバックエンドのロード時に検証される。共通の許容集合は
`{"4bit", "8bit", "bf16"}` であり、これ以外は `unsupported_quantization` になる。

**成功レスポンスフィールド:**

| フィールド | 型 | 説明 |
|---|---|---|
| `id` | リクエストと同一 | エコーバック。 |
| `ok` | `true` | 成功。 |
| `model` | 文字列 | バックエンドのモデル名。バックエンドの `model_name`(後述)。 |
| `quantization` | 文字列 | 要求された量子化設定をそのまま返す。 |

`model` の値はバックエンドにより異なる:

- VibeVoice: `"microsoft/VibeVoice-ASR-HF"`
- faster-whisper: `"faster-whisper:<モデルID>"`(既定モデルID `large-v3-turbo`、
  環境変数 `ASR_FASTER_WHISPER_MODEL` で変更可)
- mock: `"microsoft/VibeVoice-ASR-HF:mock"`
- openai-compatible: `openai-compatible:<ASR_MODEL_ID>`（既定は `gpt-4o-mini-transcribe`）。
- speech-cpp: `speech.cpp:<ASR_MODEL_ID>:<weight_type>`（既定は `haas-ja-v1.0`）。量子化引数とは別に、全モデルQ8_0固定。
- sherpa-onnx / transformers-asr: `<backend>:<ASR_MODEL_ID>`（既定は `reazonspeech-k2-v2` / `qwen3-asr-0.6b`）。

ローカルバックエンドでも `ASR_MODEL_ID` が既定モデルより優先される。
faster-whisper は `ASR_MODEL_ID`、`ASR_FASTER_WHISPER_MODEL`、
`large-v3-turbo` の順で選択する。

**JSON例:**

```json
→ {"id": 1, "command": "load", "quantization": "4bit"}
← {"id": 1, "ok": true, "model": "microsoft/VibeVoice-ASR-HF", "quantization": "4bit"}
```

`quantization` 省略時は `"4bit"` が適用される:

```json
→ {"id": 1, "command": "load"}
← {"id": 1, "ok": true, "model": "...", "quantization": "4bit"}
```

ロードが成功すると、以降ワーカーは `transcribe` を受理できる状態になる。

#### 2.2.1 load の進捗通知(実装済み)

`load` のレスポンスの前に、同一 `id` を持つ **進捗通知行**が0行以上出力される。通知行は
`ok` も `error` も持たず、`event: "progress"` で識別する。デスクトップ側は「キャッシュ済み
モデルの読み込み」と「初回のモデルダウンロード」を別のメッセージとして表示するため、
どちらを実行しているかはワーカーだけが判断できる。

**通知はクライアントのオプトインが必須である。** ワーカーは環境変数
`ASR_WORKER_PROGRESS=1` が設定されている場合にのみ通知行を出力し、未設定なら
v1 と完全に同一の「1リクエスト1レスポンス」で応答する。Rust側は `WorkerCommand::python`
でこの環境変数を常に付与する。ワーカーはリポジトリのソースから起動される一方
デスクトップ実行ファイルは別途ビルドされるため(ADR-0003)、通知を知らない旧ビルドが
新しいワーカーを起動する組み合わせが実際に起こりうる。その場合、旧クライアントは通知行を
レスポンスとして検証し `invalid type: null, expected struct WorkerError` で失敗する
(`docs/incidents/2026-09-06-model-preparation-message.md`)。

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | リクエストと同一 | 必須 | 対象リクエストのエコーバック。 |
| `event` | `"progress"` | 必須 | 通知行であることの識別子。 |
| `stage` | `"download"` / `"load"` / `"warmup"` / `"cpu_fallback"` | 必須 | ファイル取得、メモリ読み込み、ダミー音声での初期推論、CUDA失敗後のCPU準備を示す。 |
| `model` | 文字列 | 任意 | モデルの識別子。通常はHugging Faceリポジトリ、speech-cppのload通知では `speech.cpp:<ID>:Q8_0`。 |
| `completed_bytes` | 整数 | 任意 | ダウンロード済みバイト数。faster-whisperは全ファイルの集約、speech-cppは現在の配布物単位。 |
| `total_bytes` | 整数 / `null` | 任意 | 対応する取得単位の総バイト数。メタデータやContent-Lengthが不明なら `null`。 |

```json
→ {"id": 1, "command": "load", "quantization": "4bit"}
← {"id": 1, "event": "progress", "stage": "download", "model": "Systran/faster-whisper-tiny"}
← {"id": 1, "event": "progress", "stage": "download", "model": "Systran/faster-whisper-tiny", "completed_bytes": 2665349, "total_bytes": 75538270}
← {"id": 1, "event": "progress", "stage": "load"}
← {"id": 1, "ok": true, "model": "faster-whisper:tiny", "quantization": "4bit"}
```

バックエンドごとの挙動:

- faster-whisper: モデルIDをHugging Faceリポジトリへ解決し、キャッシュ済みなら `download` を
  通知せず `load` のみを通知する。snapshotフォルダがあっても `config.json`・`model.bin`・
  `vocabulary.*`(faster-whisper組み込みのモデル名に対応するリポジトリではさらに `tokenizer.json`)の
  いずれかが欠けていれば(初回ダウンロードの中断)未キャッシュとみなし、欠けたファイルを取得する。未キャッシュなら `download` を通知し、
  `huggingface_hub.snapshot_download` の集約プログレスバーからバイト進捗を送出する
  (`completed_bytes` は転送方式により総量をわずかに超えうるため、表示側で丸める)。
- VibeVoice: transformers の `from_pretrained` に進捗フックがないため、未キャッシュ時に
  バイト数なしの `download` を1回だけ通知する。
- openai-compatible / mock: ダウンロードを伴わないため通知しない。
- speech-cpp: 未取得のランタイムzipとGGUF重みを順に取得し、各配布物ごとにバイト進捗を通知する。
  次の配布物へ移る際にカウンターはリセットする。取得済みなら検証後に `load` を通知する。
- sherpa-onnx / transformers-asr: 未取得ファイルの合計を `total_bytes` とし、ファイルをまたいで累積した
  `completed_bytes` を通知する。検証後に `load`、ダミー音声での初期推論前に `warmup` を通知する。

---

### 2.3 transcribe 操作

ロード済みモデルで音声ファイルを認識する。

**リクエストフィールド:**

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | 任意 | 必須 | リクエスト識別子。 |
| `command` | `"transcribe"` | 必須 | 操作名(`op` でも可)。 |
| `audio_path` | 文字列(非空) | 必須 | 音声ファイルのパス。非空文字列でなければ `invalid_audio_path`、ファイルが存在しなければ `audio_not_found`。 |
| `prompt` | 文字列 / 文字列リスト / `null` / 省略 | 任意 | 認識ヒント(辞書語など)。詳細は下記。 |
| `language` | 文字列(32文字以下) / `null` / 省略 | 任意 | 音声の言語(例 `ja`、`en-GB`)。それ以外の型や長すぎる値は `invalid_request`。faster-whisper と openai-compatible は地域部分を除いたベース言語として渡す。VibeVoice は transformers の `apply_transcription_request` が言語引数を持たないため無視する。 |
| `decoding` | `"greedy"` / `null` / 省略 | 任意 | ライブプレビューの認識だけが、設定「ライブプレビューを軽量化」がオンのときに `"greedy"` を送る。faster-whisper は `beam_size=1`・`best_of=1` で認識し、VAD などほかの設定は変えない。ほかのバックエンドは無視する。それ以外の値は `invalid_request`。停止後の最終認識のリクエストには含まれない。 |

faster-whisperの起動時プロファイルは`ASR_WHISPER_DECODE_PROFILE`で指定する。
`standard`(既定)はライブラリ既定(beam_size=5、VAD無効)、`fast`は`beam_size=1`と
`vad_filter=True`、`greedy`は`beam_size=1`だけを変更してVAD無効のまま音声全体を処理する。
temperature fallbackなど、ほかの設定はすべてライブラリ既定を維持する。
リクエストの`decoding="greedy"`はどのプロファイルにも追加で適用され、`best_of=1`も指定する。プロセス全体の`greedy`プロファイルは`best_of`を変えないため(既定5)、同じ名前でもfallback時の候補数が異なる。

設定「増分の最終文字起こし」がオンのとき、録音中に確定した区間と停止後の残り(末尾)の認識も、停止後の最終認識と同じ `transcribe` リクエスト(同じ `prompt`・`language`、`decoding` なし)を区間ごとの WAV に対して送る。プロトコルに追加のフィールドはなく、ワーカー側の扱いも通常の最終認識と同じ。前の区間の認識結果を `prompt` に含めることはない。

**`prompt` の扱い:**

- **文字列**: そのままバックエンドに渡される。
- **文字列リスト**: 辞書語の配列とみなす。全要素が文字列であることを検証し
  (非文字列要素があれば `invalid_request`)、各要素を `strip()` した上で空要素を除外し、
  改行 (`\n`) で連結して単一文字列に変換してから渡す。
- **`null` または省略**: ヒントなし。
- 上記以外の型(数値・オブジェクト等)は `invalid_request`。

バックエンドごとの `prompt` の利用:

- VibeVoice: 認識リクエストの `prompt` として処理に渡される。
- faster-whisper: 非空のときのみ `hotwords` として渡される(空文字列は `hotwords=None` 扱い)。
- openai-compatible: 非空のとき `POST /audio/transcriptions` の `prompt` フォーム項目として渡される。

**成功レスポンスフィールド:**

| フィールド | 型 | 説明 |
|---|---|---|
| `id` | リクエストと同一 | エコーバック。 |
| `ok` | `true` | 成功。 |
| `text` | 文字列 | 認識テキスト全文。 |
| `segments` | オブジェクトの配列 | セグメント配列(下記形状)。 |
| `model` | 文字列 | バックエンドのモデル名。 |
| `duration_ms` | 整数 | ワーカー内での認識所要時間(ミリ秒、`round` 済み)。`load` を含まず `transcribe` 呼び出しのみを計測。 |

**`segments` の各要素の形状:**

| フィールド | 型 | 説明 |
|---|---|---|
| `start` | 数値(float) | セグメント開始秒。 |
| `end` | 数値(float) | セグメント終了秒。 |
| `speaker` | 任意 / `null` | 話者識別子。VibeVoiceは話者番号等を返しうる。faster-whisperおよびエラーフォールバックでは `null`。Rust側では `Option<Value>` として保持され、型を限定しない。 |
| `text` | 文字列 | セグメントのテキスト。 |

`text` 全文の組み立て規則はバックエンドにより異なる(VibeVoiceは各セグメントを `strip()` して
連結し、境界の片側が漢字・かな・全角記号などの空白を置かない文字なら区切りなし、それ以外は
半角空白1つを挟む。faster-whisperは空文字で連結し前後を `strip()`)が、いずれもレスポンスでは
確定済みの `text` フィールドとして返る。

**JSON例:**

```json
→ {"id": 2, "command": "transcribe", "audio_path": "/tmp/utt.wav", "prompt": "VibeVoice\nTauri"}
← {"id": 2, "ok": true, "text": "hello world", "segments": [{"start": 0.0, "end": 1.5, "speaker": 0, "text": "hello world"}], "model": "microsoft/VibeVoice-ASR-HF", "duration_ms": 842}
```

`prompt` を辞書語リストで渡す例:

```json
→ {"id": 2, "command": "transcribe", "audio_path": "/tmp/utt.wav", "prompt": ["VibeVoice", "Tauri"]}
← {"id": 2, "ok": true, "text": "...", "segments": [...], "model": "...", "duration_ms": 720}
```

ロード前に呼び出した場合:

```json
→ {"id": 2, "command": "transcribe", "audio_path": "/tmp/utt.wav"}
← {"id": 2, "ok": false, "error": {"code": "model_not_loaded", "message": "Load the model before transcription"}}
```

---

### 2.4 shutdown 操作

ワーカーに正常終了を指示する。

**リクエストフィールド:**

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | 任意 | 必須 | リクエスト識別子。 |
| `command` | `"shutdown"` | 必須 | 操作名(`op` でも可)。 |

**成功レスポンスフィールド:**

| フィールド | 型 | 説明 |
|---|---|---|
| `id` | リクエストと同一 | エコーバック。 |
| `ok` | `true` | 成功。 |

`shutdown` のレスポンスを返した後、ワーカーは `serve` ループを終了し、プロセスは正常終了する。

**JSON例:**

```json
→ {"id": 3, "command": "shutdown"}
← {"id": 3, "ok": true}
```

---

### 2.5 cancel 操作(実装済み)

処理中のリクエストの中断を依頼する。Rust側は `transcribe` の応答待ちを放棄するときにだけ送る
(§4.3)。`cancel` は応答待ちのリクエストがあっても送ってよい唯一の操作である。

**リクエストフィールド:**

| フィールド | 型 | 必須 | 説明 |
|---|---|---|---|
| `id` | 任意 | 必須 | このキャンセル要求自体の識別子。 |
| `command` | `"cancel"` | 必須 | 操作名(`op` でも可)。 |
| `target_id` | 任意 | 必須 | 中断したいリクエストの `id`。欠落で `invalid_request`。 |

**成功レスポンスフィールド:**

| フィールド | 型 | 説明 |
|---|---|---|
| `id` | リクエストと同一 | エコーバック。 |
| `ok` | `true` | 受理。 |
| `cancelled` | 真偽値 | `target_id` が受信済みで未応答だったか。`false` は対象がすでに応答済み(または不明)であることを示す。 |

**対象リクエストの扱い:**

- 対象が `transcribe` なら、ワーカーはバックエンドに中断を通知し、`cancelled` エラーで応答する。
  中断点はバックエンドに依存する:
  - faster-whisper: セグメントの境界(`transcribe` はセグメントを遅延生成する)。
  - VibeVoice: transformers の `StoppingCriteria` により次のトークン生成で `generate` を止める。
    途中までの出力は解析しない。
  - openai-compatible: 送信済みのHTTPリクエストは中断できないため、完了を待ってから結果を
    破棄する(送信前にキャンセル済みなら送信しない)。
  - mock: 保持中(後述のテスト用フック)なら即座に中断する。
- 中断できなかったバックエンドが認識を完了した場合も、結果は返さず `cancelled` エラーで応答する。
- 対象が `transcribe` 以外(`load` など)の場合は中断せず、通常どおり応答する。
- **対象リクエストへの応答は必ず1行返る。** したがってクライアントは `cancel` の応答と
  対象の応答の両方を読み終えるまで、次のリクエストを送ってはならない。

```json
→ {"id": 5, "command": "transcribe", "audio_path": "..."}
→ {"id": 6, "command": "cancel", "target_id": 5}
← {"id": 6, "ok": true, "cancelled": true}
← {"id": 5, "ok": false, "error": {"code": "cancelled", "message": "Transcription was cancelled"}}
```

**後方互換:** `cancel` を知らない旧ワーカーは、処理中の `transcribe` を完了してから `cancel` を
`unsupported_operation` エラー(`id` は `cancel` の `id`)として応答する。Rust側は §4.3 の手順で
両方の応答を同じように読み捨てるため、旧ワーカーとも安全に動作する(猶予期間内に認識が
終わらなければ従来どおりkillする)。

#### 2.5.1 mock バックエンドのテスト用フック

モデルをダウンロードせずにプロセスのライフサイクルを検証するため、mock バックエンドは次の
環境変数を解釈する(`src-tauri/src/asr.rs` のプロセステストと `asr_worker/tests/test_cancel.py`
が使用する)。

| 環境変数 | 挙動 |
|---|---|
| `ASR_WORKER_MOCK_HOLD_FILE` | このファイルが存在する間、`load`・`transcribe`・`unload` が待機する。`transcribe` の待機はキャンセルで中断する。 |
| `ASR_WORKER_MOCK_IGNORE_CANCEL=1` | 待機中の `transcribe` がキャンセルを無視する(中断できないバックエンドや旧ワーカーの再現)。 |
| `ASR_WORKER_MOCK_CRASH_FILE` | `transcribe` がこのファイルを見つけると削除してプロセスを終了する(1回だけクラッシュする)。 |
| `ASR_WORKER_MOCK_EVENT_LOG` | `<pid> <event>` 形式で `load <量子化>`・`transcribe`・`cancelled` を追記する。 |

---

### 2.6 hello 操作（実装済み）

Rust はワーカー起動直後、モデルを読み込む前に次の要求を送る。

```json
→ {"id": 1, "command": "hello"}
← {"id": 1, "ok": true, "protocol_version": 1, "worker_version": "0.1.0"}
```

`hello` はモデルを読み込まない。デスクトップは protocol_version=1 と
アプリの package version に一致する worker_version を要求する。不一致・欠落・
旧ワーカーの unsupported_operation はモデルのロード前にエラーとなる。
応答待ちは10秒に制限し、キャンセル・設定変更・終了時にはワーカーを停止する。

配布版は起動前に uv で環境を準備する。この間 Rust が `stage: "setup"` の
model-progress を発行する。これは Python の JSONL 通知ではない。

### 2.7 health 操作（実装済み）

```json
→ {"id": 2, "command": "health"}
← {"id": 2, "ok": true, "health": {"pythonPath": "C:/runtime/python.exe", "pythonVersion": "3.12.8", "fasterWhisperVersion": "1.2.0", "ctranslate2Version": "4.6.0", "backend": "faster-whisper", "loaded": true, "device": "cpu", "computeType": "int8"}}
```

実行中のPythonのパス・バージョンとインストール済みパッケージのバージョンを返す。
任意パッケージが未インストールならそのバージョンは `null` となる。`health` 自体はモデルを
ロードせず、文字起こしも行わない。未ロード時やリモートAPIなど実行デバイスを報告できない場合、
`device` / `computeType` は `null`。ロード済みのローカルバックエンドでは、成功したロードで
選択したデバイスと計算形式（CPUフォールバックが起きた場合はその値）を返す。
リモートサーバーのGPUを推測しない。

デスクトップからの明示的な検査は、稼働中のワーカーがなければ一時ワーカーを起動する。
起動時のuv環境構築は行われる場合があるが、この検査からモデルのロードや復元は行わない。
一時ワーカーは検査後に終了し、次の通常処理が必要なら以前のモデルを復元する。
検査全体は60秒、要求送信後の応答は10秒を
上限とする。Pythonのパスはローカル画面だけに表示し、コピーする診断結果からは除外する。

### ローカル音声モード判定

`load_decision` は `model` と `quantization` (`4bit` / `8bit` / `bf16`) を受け取り、
固定リビジョンの Clef を既存の常駐ワーカーに読み込む。`quantization` 省略時は `4bit`。
成功応答は `{"id": ..., "ok": true, "model": ...}`。明示的なモデル読み込み操作で実行し、
録音開始時には実行しない。判断モデルの準備中に新たな録音・再処理を要求すると、
準備をキャンセルし、その要求には待機させず案内を返す。復旧後にもう一度操作できる。
通常の音声認識モデルの読み込みにはこの制限を加えない。
通常の判断モデルエラーでは音声認識モデルを維持し、タイムアウト・クラッシュで
ワーカーを再起動した場合は音声認識モデルの復元を試みてから準備状態を解除する。
復元も失敗した場合は音声認識の読み込みエラーを返す。すべての量子化で CUDA が必要。

`classify_decision` の `input` は `model`、`quantization`、`state`、`questions` を含む。
`state` は非空で8192文字以下の `spoken` と真偽値 `has_selection` のみ。
選択した文章自体は判断モデルに送らない。応答の `answers.mode` には `choice`、
`confidence`、4モードの `probabilities` が入り、Rust側で確信度と整合性を検査する。
未読み込みの場合はエラーを返し、自動で重みの取得や読み込みを始めない。
キャンセル時は結果を使わず、既存の中断・ワーカー再起動の規則に従う。

`unload_decision` は判断モデルだけを解放して `{"id": ..., "ok": true}` を返す。
自動判定の無効化や判断モデル・量子化の変更時に実行し、音声認識モデルは維持する。

## 3. エラーコード一覧

`error.code` は実装上の文字列定数であり、以下が全コードである。`message` は人間可読の
英語文字列で、コードに対する補助情報として扱う(Rust側はコードを正とし `message` を解釈しない)。

| コード | 発生箇所 | 発生条件 |
|---|---|---|
| `invalid_decision_model` | decision.py | 許可された固定モデルまたは量子化ではない。 |
| `speech_cpp_unavailable` | speech_cpp.py | ランタイム・モデルの取得/起動/稼働失敗。再読込、またはfaster-whisperへ切替。 |
| `speech_cpp_artifact_invalid` | speech_cpp.py | SHA256不一致。既存ファイルを保持してロードを拒否。 |
| `speech_cpp_language` | speech_cpp.py | 日本語専用モデル（Haas／Parakeet）での日本語以外の明示locale。アプリの設定保存も日本語／自動以外との組合せを拒否する。Qwen3-ASRでは発生しない。 |
| `speech_cpp_unsupported_platform` | speech_cpp.py | Windows x64以外。取得前に拒否する。 |
| `invalid_model` | runtime_adapter.py | アダプターが固定していないモデルID。取得前に拒否する。 |
| `model_artifact_invalid` | runtime_adapter.py | 固定ファイルの容量・SHA256不一致、または通常ファイルでない。既存ファイルを保持してロードを拒否。 |
| `cuda_unavailable` | sherpa_onnx_runtime.py | `ASR_DEVICE=cuda` でCUDA実行プロバイダーの動作を確認できなかった。CPUへは切り替えない。 |
| `language_unsupported` | runtime_adapter.py | 日本語専用モデルに日本語以外の明示locale。音声を読む前に拒否する。 |
| `audio_unsupported` | runtime_adapter.py | PCM WAV以外の音声。 |
| `decision_runtime_conflict` | worker.py / sherpa_onnx_runtime.py | torch（判断モデル）とsherpa-onnxのCUDA 12 / cuDNN 9ライブラリは同じプロセスに共存できない（DLL衝突）。sherpa-onnxがCUDAライブラリを読み込んだ後の `load_decision`、およびtorchが読み込み済みのワーカーでの `ASR_DEVICE` が `auto` / `cuda` のsherpa-onnx `load` を拒否する（`cpu` なら読み込める）。アプリの設定保存もこの組合せを拒否する。 |
| `decision_dependencies_missing` | decision.py | 判断モデルの追加依存がない。`uv sync --extra decision` で準備する。 |
| `decision_cuda_required` | decision.py | 判断モデルに必要な CUDA がない。CPU の自動判定は対象外。 |
| `decision_release_invalid` | decision.py | 固定リビジョンの実装を読み込めない。 |
| `decision_not_loaded` | decision.py | 判断モデルの読み込み前に判定を要求した。 |
| `invalid_decision_input` | decision.py | モデル・量子化の不一致、発話の長さ・型、選択状態の型、許可されない state のフィールド。 |
| `invalid_request` | worker.py | リクエストがJSONオブジェクトでない / `id` が欠落 / `quantization` が文字列でない / 判断モデルの `model` が文字列でない / `prompt` の型が不正(非文字列要素を含むリスト、文字列・リスト・null以外) / `language` が文字列・null 以外、または32文字超 / `decoding` が `"greedy"`・null 以外。 |
| `invalid_json` | worker.py (`serve`) | 受信行がJSONとして解釈できない(`JSONDecodeError`)。`id` は `null`。 |
| `model_not_loaded` | worker.py | `load` 成功前に `transcribe` を要求した。 |
| `model_not_cached` | runtime_adapter.py / speech_cpp.py / backends.py | オフライン専用設定で必要なモデル・ランタイムが未取得。既存ファイルは変更しない。 |
| `stream_unsupported` | streaming.py | 選択モデルは状態保持型Streamingを提供しない。 |
| `stream_busy` | streaming.py | 前のStreamingセッションが開いている。 |
| `stream_missing` | streaming.py | 未開始・終了済み・旧workerのセッションID。 |
| `stream_sequence` | streaming.py | サンプルoffsetが不連続、重複、またはflush時の被覆不足。 |
| `invalid_audio_path` | worker.py | `audio_path` が非空文字列でない。 |
| `audio_not_found` | worker.py | `audio_path` が示すパスが存在しない、またはファイルでない。 |
| `unsupported_operation` | worker.py | `command`/`op` が `hello`/`health`/`load`/`transcribe`/`stream_start`/`stream_push`/`stream_flush`/`stream_close`/`stream_cancel`/`load_decision`/`unload_decision`/`classify_decision`/`cancel`/`shutdown` のいずれでもない。 |
| `cancelled` | worker.py / backends.py | `cancel`(§2.5)で中断された `transcribe` / `load_decision` / `classify_decision`。中断できずに完了した場合も結果を破棄してこのコードを返す。判断モデルの読み込み直後にキャンセルされた場合も、その判断モデルを解放する。 |
| `unsupported_quantization` | backends.py(各バックエンドの `load` / `faster_whisper_compute_type`) | `quantization` が許容集合 `{4bit, 8bit, bf16}` 外。 |
| `unsupported_backend` | backends.py (`create_backend`) | 未知のバックエンド名。プロセス起動時 (`main`) に発生し、終了コード2でワーカーが起動失敗する(この場合プロトコル応答ではなくstderr出力)。 |
| `backend_unavailable` | backends.py | faster-whisper、VibeVoice、HTTP バックエンドの必要パッケージがない。 |
| `gpu_oom` | backends.py(例外マッピング / mock) | CPUロード・CPU推論・CPU再試行以外の文脈で GPU メモリ不足を捕捉した。ホストの割り当て失敗は `cpu_oom`。load/transcribe両方で発生しうる。 |
| `cpu_oom` | backends.py(ホストメモリの例外マッピング) | CPUロード・推論・再試行中のメモリ不足、または CUDA/VibeVoice を含む処理のホスト割り当て失敗を捕捉した。小さいモデルや他アプリの終了で再試行する。推論中なら短い録音も検討する。 |
| `invalid_decode_profile` | backends.py(faster-whisper生成時) | 起動時の設定エラー。stderrへ案内し終了コード2で終了する。JSONL応答はない。ASR_WHISPER_DECODE_PROFILEにはstandard、fast、greedyのいずれかを指定する。 |
| `invalid_decode_option` | backends.py(faster-whisper生成時) | 起動時の設定エラー。`invalid_decode_profile` と同じく終了する。ASR_WHISPER_NO_SPEECH_THRESHOLDは0〜1の数値、ASR_WHISPER_LOG_PROB_THRESHOLDは有限の数値、ASR_WHISPER_CONDITION_ON_PREVIOUS_TEXTは0・1・true・falseのいずれかを指定する。 |
| `gpu_unsupported` | backends.py (`VibeVoiceBackend.load`) | CUDA GPUが利用不可、またはモデルがCUDAに配置されなかった(CPUフォールバック無効)。 |
| `hf_auth_required` | backends.py(例外マッピング) | Hugging Faceのgatedモデル、無効なトークン、または401/403応答によりモデルを取得できない。 |
| `hf_repository_unavailable` | backends.py(例外マッピング) | Hugging FaceのモデルIDが存在しない、またはprivateモデルへの読取権限がない。 |
| `hf_rate_limited` | backends.py(例外マッピング) | Hugging Faceから429またはレート制限エラーが返された。 |
| `hf_download_failed` | backends.py(例外マッピング) | Hugging Faceへの接続、名前解決、またはダウンロードが失敗した。 |
| `model_load_failed` | backends.py(例外マッピング) | `load` 中の予期しない例外(OOM以外)。 |
| `transcription_failed` | backends.py(例外マッピング) | `transcribe` 中の予期しない例外(OOM以外)。 |
| `transcript_truncated` | backends.py (`VibeVoiceBackend.transcribe`) | 生成が `max_new_tokens`(音声長からの推定、上限 `VIBEVOICE_MAX_NEW_TOKENS` = (15分の録音上限 + 60秒) × 40 + 128 = 38528、`ASR_MAX_NEW_TOKENS` で上書き可)に達し、終端トークンなしで打ち切られた。途中までの出力は返さない(長尺録音の分割または `ASR_MAX_NEW_TOKENS` の引き上げが必要)。 |
| `missing_api_key` | backends.py | HTTP バックエンドの API キーが未設定。 |
| `invalid_api_config` | backends.py | API の URL、タイムアウトなどの設定が不正。 |
| `invalid_device` | backends.py | `ASR_DEVICE` が不正。`auto`・`cpu`・`cuda` のいずれかを指定する。 |
| `api_request_failed` | backends.py | HTTP 接続または API のステータスが失敗。 |
| `invalid_api_response` | backends.py | API 応答に有効な text がない。 |
| `serve_dependencies_missing` | api.py | HTTP サーバー用の追加依存が未インストール。 |
| `serve_auth_required` | api.py | 非loopbackへ公開する場合は `ASR_SERVE_API_KEY` が必要。 |
| `internal_error` | worker.py | 上記のいずれにも該当しない予期しない例外を `handle` が捕捉した場合の包括フォールバック。 |

補足:

- `unsupported_backend` は起動時のバックエンド生成失敗としてのみ発生し、ワーカーは
  終了コード2で即時終了する。これはプロトコル上のレスポンスではなく、起動時の失敗である。
- `BackendError` として送出されたコード(`unsupported_quantization`, `backend_unavailable`,
  `gpu_oom`, `cpu_oom`, `gpu_unsupported`, `hf_auth_required`, `hf_repository_unavailable`,
  `hf_rate_limited`, `hf_download_failed`, `model_load_failed`, `transcription_failed`,
  `transcript_truncated`)は
  `handle` 内で捕捉され、そのコードのままレスポンスに反映される。
- それ以外の想定外例外は `internal_error` に丸める。stderrには `ASR_DIAGNOSTIC` で始まる
  構造化された例外チェーンとスタック位置を出力する。任意の例外メッセージ、ソース行、ローカル変数、
  例外に含まれるユーザーのパスは保存せず、cuBLAS不足など既知の原因だけを固定のhintで示す。
  Rustはこの形式を検証・再構成し、任意のライブラリ出力を破棄する。ログはアプリのログディレクトリの
  `asr-worker.log` に保存し、1MiBで1世代ローテーションする。Modelsのエラー表示とDiagnosticsから
  フォルダーを開ける。プロトコルの `message` に内部例外の詳細は含めない。
  同じログには起動時のworkerルート・設定ファイル・データベースのパスも記録するため、
  ログ共有時にはこの起動メタデータが含まれる点を確認する。

### 3.1 デバイス準備とローカルHTTPサーバー

faster-whisperの `ASR_DEVICE=auto|cpu|cuda` は既定で `auto`。
ロード後に0.5秒の無音を実際にデコードし、結果を破棄する。`auto` でCUDAの生成・ウォームアップが
Python例外として失敗した場合はCPU/int8で1回再試行する。`cpu` はCUDAを照会せず、`cuda` は
CPUへ切り替えない。ネイティブライブラリのプロセスabortはPython例外として捕捉できないため、
実機での確認を要する。VibeVoiceにはこのCPU経路はない。通常の文字起こしのデコード設定は維持する。

`auto` の文字起こし中に捕捉したCUDA/DLL・メモリ不足の例外でも、内部のセグメント
イテレーターがまだ1つも返していなければ、同じモデルファイルと音声・辞書・言語で
CPU/int8へ1回だけ切り替える。JSONLの応答は全セグメントを集約してから返す。
CPUでも失敗した場合はエラーを返す。キャンセル済みの要求、CUDAと無関係なエラー、
内部でセグメントを取得した後の失敗では再試行しない。切り替え後のdevice/compute typeはhealthで
確認できる。推論中はload用のprogress eventを発行しない。

`--serve` で非loopbackへbindする場合は `ASR_SERVE_API_KEY` を必須とする。
Hostはloopback名・bind先・`ASR_SERVE_ALLOWED_HOSTS` の明示的な追加名に限り、Originがある場合は
同一オリジンだけを受け付ける。キーがある場合はhealthを含む全HTTP要求を本文の読み取り前に認証する。
音声ファイルは25MiB、要求全体はその上限+64KiBのmultipart用領域までとする。
実際の受信量を数え、上限超過はmultipartの解析や一時ファイル作成より前に413で拒否する。
受信量の確認中は上限内のメモリを使用し、file partは1個、通常フィールドは8個までに制限する。


---

## 4. クライアント側の挙動規約(Rust)

`JsonlTranscriber` の挙動。プロトコル仕様そのものではないが、ワーカー実装者が前提とすべき
クライアント契約である。

### 4.1 タイムアウト

- 通常のリクエスト・レスポンス往復には設定可能なタイムアウトが適用される
  (`request_timeout`、`src-tauri/src/lib.rs` での現行設定値は **300秒**)。
- モデルの初回ダウンロードと読込には独立したタイムアウトを適用する
  (`load_timeout`、現行設定値は **6時間**)。ワーカー再起動後の自動再読込も同じ値を使う。
- レスポンスが時間内に得られない場合 `AsrError::Timeout` となる。
- タイムアウトは **1行の受信ごと**に適用される。したがって進捗通知(§2.2.1)を受信すると
  待機時間はリセットされる。
- `shutdown` ではレスポンス交換と、その後のプロセス終了の待機にそれぞれ `SHUTDOWN_TIMEOUT`
  (5秒)を適用する。レスポンス交換が時間内に終わらなければ終了を待たずにkillし、終了待ちが
  時間切れの場合もkillする。

### 4.1.1 進捗通知の扱い

- `exchange` は `ok` を持たず `event: "progress"` かつ `id` が一致する行を進捗通知として
  取り込み、次の行の読み取りを続ける。それ以外の行は通常のレスポンス検証にかけるため、
  `id` 不一致や不正な通知はプロトコルエラー(=リセット)になる。
- 取り込んだ通知は `tokio::sync::broadcast`(容量32)へ流す。進捗は補助情報であり、
  受信側の遅延でロード本体を待たせない。購読者がいない場合や取りこぼしは無視される。
- `Transcriber::load_progress` は購読用レシーバを返す。Rust側はモデルロード中のみ購読し、
  最初の `download` 通知でステータスメッセージをダウンロード表示へ切り替え、
  各通知を `model-progress` イベントとしてUIへ転送する。

### 4.2 リセット条件(再spawnの引き金)

`requires_reset` が真となるエラーが発生すると、Rust側は実行中ワーカーをkillして破棄する
(`reset_locked`)。次のリクエスト時に `ensure_running` が再spawnし、保持している
`loaded_quantization` があれば `load` を再送してロード状態を復元する。

リセットを引き起こすエラー:

- `AsrError::Io` — stdin/stdout のI/O失敗。
- `AsrError::Protocol` — レスポンスがJSONでない / `id` 不一致 / サイズ超過 /
  成功レスポンスを `Transcript` にデシリアライズできない。
- `AsrError::Crashed` — レスポンス読み取りでEOF(ワーカーが応答なしに終了)。
- `AsrError::Timeout` — 上記タイムアウト。

さらに次の場合もワーカーをkillする:

- キャンセルした `transcribe` の応答が猶予期間内に揃わない(§4.3)。
- キャンセルされた `load`、およびキャンセルされた再spawn時の自動再ロード(§4.5)。
- `shutdown` / `reconfigure` が処理中のリクエストに割り込んだ(§4.5)。

一方、`AsrError::Worker`(`ok:false` のワーカー報告エラー)は **リセットを引き起こさない**。
ワーカープロセスは正常に応答しており、再利用可能とみなす。`transcribe` のキャンセル自体も
リセットを引き起こさない。

Rust側はモデルの常駐状態を `Transcriber::model_residency`(`watch` チャネルの
`ModelResidency`)で通知する。ロード成功ごとに新しい世代番号の `Resident`、リセットで
`Absent`、再spawn時の自動再ロード中は `Restoring` になる。デスクトップ側はロード成功後に
これを監視し続け、`Absent` ならモデルステータスを `not_loaded` に、`Restoring` なら
`loading` にして「Loading the speech model.」と進捗(`model-progress`)を表示し、再び
`Resident` になれば `ready` に戻す。監視は、別のロードや設定保存がステータスを
書き換えた時点で終わる(ステータスの値ではなく、どのロードが書いたかで判定する)。
次の録音・Retry・停止時の認識は `ready` でないモデルを読み込み直す。

### 4.3 キャンセル(現行の実装)

- `transcribe` は `watch::Receiver<bool>` のキャンセル信号を受け取る。
- 信号が立つと、Rust側は応答待ちを放棄して **即座に** `AsrError::Cancelled` を返す。
  呼び出し側(Escによる録音キャンセル、ライブ認識の停止)は再ロードを待たない。
- 放棄したリクエストの後始末は、ワーカーの状態ロックを保持したバックグラウンドタスクが行う:
  1. `cancel`(§2.5)を送る。
  2. 対象リクエストの応答(進捗通知以外の行)と `cancel` の応答を、順不同で両方読み捨てる。
  3. 猶予期間 `CANCEL_GRACE`(3秒)内に揃えばワーカーとロード済みモデルをそのまま使い続ける。
     揃わない、想定外の行が来る、または `shutdown` / `reconfigure` が割り込んだ場合はkillする
     (次のリクエストで再spawn・再ロード。§4.2)。
- 次のリクエストは後始末が終わるまでロック待ちになる(最長で猶予期間+kill)。
- 応答待ちを放棄しても、読みかけの行はワーカーごとのバッファに残り、後始末がその続きから
  読む。ストリームの同期は崩れない。
- キャンセル信号の送信側が破棄された(`changed()` が `Err` を返す)場合はキャンセル不能に
  なっただけとみなし、同じ応答の待機を続ける。**リクエストを再送することはない。**
- これがR-006のEscキャンセル要件の実現手段である。ライブ認識のキャンセルでもワーカーは
  生き残るため、直後の録音でモデル再ロードによる停止は起きない。

### 4.4 shutdownの待機

- `shutdown` 送信後、Rust側はレスポンス交換に続けてプロセス終了 (`child.wait()`) を
  タイムアウト付きで待機する。
- レスポンス交換が時間内に終わらなければ、終了を待たずにkillする。終了待ちが時間切れの
  場合もkillしてから再度 `wait` する。

### 4.5 ロードのキャンセルと割り込み

- `load` は応答待ちの間、ワーカーの状態ロックを保持する(初回ダウンロードでは長時間に及ぶ)。
  ロックの取得待ち自体もキャンセル信号と割り込みで中断できる。
- `Transcriber::load_cancellable` はキャンセル信号を受け取る。デスクトップ側は停止時の認識と
  Retry が必要とするロードにパイプライン操作のキャンセル信号を渡すため、Escでダウンロードや
  読み込みを中断できる。録音開始が必要とするロードは独立したタスクとして実行し、Escは開始の
  待機だけを止める(ロードやダウンロードは続き、次の開始で使われる。中断できるのは終了と
  モデル変更による割り込みだけ)。ロードには安全な中断点がないため、キャンセル
  されたロードはワーカーをkillし、`loaded_quantization` を消去して `Cancelled` を返す。
- 応答を待っていた側のfutureが破棄された場合(終了時にabortされた起動時ロードなど)、
  ワーカーは処理中のまま古い応答を出力しうる。次にロックを取ったリクエストや `shutdown()` は
  このワーカーを再利用も `shutdown` 送信もせず、即座にkillする。
- `shutdown()` と `reconfigure()` は状態ロックを取る前に割り込み信号(`watch` の世代番号)を
  進める。ロックを保持中のリクエスト(ロード、再ロード、応答待ち、キャンセルの後始末)は
  これを見てワーカーをkillしロックを解放するため、終了処理やモデル変更の保存がダウンロード
  完了まで待たされることはない。ロック待ちだったリクエストも `Cancelled` で終わる。
- デスクトップ側のロードは、ワーカーの状態ロックを得た時点(`Transcriber::load_when_started`
  の `started` コールバック)でモデルステータスを引き継ぎ、以後はステータスを引き継いでいる
  間だけ結果を表示する。先行ロード(起動時のダウンロードなど)の後ろで待っている間に
  キャンセルされたロードはステータスに触れないため、先行ロードの完了がそのまま表示される。
- キャンセルや割り込みで中断されたロードについて、デスクトップ側はモデルステータスを
  (ステータスをまだ引き継いでいれば)`not_loaded` に戻し、エラーとしては扱わない。

---

## 5. 過去の v2 拡張案

以下は当初の設計案の記録。現在は hello（§2.6）、進捗通知（§2.2.1）、
cancel（§2.5）を v1 の追加操作として実装している。実装上の仕様は §1〜4 を優先する。

> 本節は設計レビューで指摘された3点
> (バージョンハンドシェイクなし / 進捗イベントなし / キャンセル不能)への対応案を記す。
>
> 実装状況: **`load` の進捗通知**(§2.2.1)と **`cancel` 操作**(§2.5、§5.3 の案A)は
> 実装済みである。5.1 のハンドシェイクと 5.2 の `transcribe` 進捗は未実装である。

### 5.1 バージョンハンドシェイク(hello / capabilities)

**課題:** 現行プロトコルにはバージョン折衝がなく、Rustクライアントとワーカーの
プロトコル不整合を検出できない。新フィールドや新操作を追加した際の互換管理ができない。

**提案:** spawn直後の最初の交換として `hello` を導入する。

```json
→ {"id": 0, "command": "hello", "client_protocol": 2}
← {"id": 0, "ok": true, "protocol": 2, "backend": "vibevoice",
   "capabilities": ["transcribe", "progress", "cancel"]}
```

- ワーカーは自身が話せる最大プロトコルバージョンと、対応する操作・拡張機能の集合
  (`capabilities`)を返す。
- Rustクライアントは応答の `protocol` と `capabilities` を見て、利用可能な機能のみを使う。
  例えば `progress` や `cancel` が含まれなければ現行 (v1) の挙動にフォールバックする。
- v1ワーカーは `hello` を未知の操作として `unsupported_operation` を返すため、
  クライアントは「v1ワーカーである」と判別でき、後方互換を保てる。
- **`cancel` の導入にハンドシェイクは不要と判断した。** `cancel` を知らないワーカーも
  `unsupported_operation` で必ず1行応答し、クライアントは対象と `cancel` の両応答を読み捨てる
  手順(§4.3)をワーカーの対応状況に関係なく適用できる。非対応ワーカーで失うのは早期中断だけで、
  その場合も猶予期間後のkillという従来の挙動に戻るにすぎない。折衝で得られるのは「猶予期間を
  待たずにkillする」判断だけであり、spawnごとの往復と互換管理の複雑さに見合わない。

### 5.2 transcribe の進捗イベント

**課題:** R-006 は処理中に「ASR中」等の段階表示を求めるが、現行の `transcribe` は
処理完了まで単一の最終レスポンスしか返さず、進捗を可視化できない。

**提案:** `transcribe` に対し、最終レスポンスの前に **同一 `id` の進捗イベントを複数行**
送出する。最終行のみ `ok` を含み、進捗行は `event: "progress"` で区別する。

```json
→ {"id": 5, "command": "transcribe", "audio_path": "/tmp/utt.wav"}
← {"id": 5, "event": "progress", "stage": "preprocess"}
← {"id": 5, "event": "progress", "stage": "decode", "ratio": 0.4}
← {"id": 5, "ok": true, "text": "...", "segments": [...], "model": "...", "duration_ms": 842}
```

- `stage` は処理段階(例 `preprocess` / `decode` / `postprocess`)を示す列挙文字列。
- `ratio` は任意の進捗率(0.0〜1.0)。モデルによっては算出困難なため任意とする。
- クライアントは `ok` も `error` も持たない行を中間イベントとして扱い、最終行で完了とみなす。
  この読み取り規約は `load` の進捗通知(§2.2.1)としてすでに実装済みであり、`transcribe` へ
  拡張する場合も同じ形式を用いる。
- 注意: VibeVoice等は `model.generate(...)` がブロッキングであり、トークン単位の
  進捗取得には `streamer` 等の組み込みが必要になる。段階粒度の進捗(前処理/生成/後処理)は
  比較的容易だが、生成中の細粒度進捗は追加実装を要する。

### 5.3 cancel 操作の設計案

R-006 はEscキャンセルを要求する。実装計画書 §R-006 設計注記の通り、現行はkill+再spawn+
再ロードで代替している。v2での恒久対応として2案を比較する。

#### 案A: プロトコルに cancel 操作を追加

進行中の `transcribe` を識別子で指す `cancel` をワーカーに送る。

```json
→ {"id": 5, "command": "transcribe", "audio_path": "..."}
→ {"id": 6, "command": "cancel", "target_id": 5}
← {"id": 6, "ok": true}            (キャンセル受理)
← {"id": 5, "ok": false, "error": {"code": "cancelled", "message": "..."}}
```

- **利点:** モデルを再ロードせずに済むため、次の認識をすぐ開始できる。プロセスの再起動が不要。
- **欠点 / 技術的困難:**
  - 単一スレッドの同期的 `serve` ループでは、`transcribe` 処理中に後続行 (`cancel`) を
    読めない。読み取りと処理を別スレッド化し、`generate` 中に割り込む仕組みが必要になる。
  - 多くのモデル実装で `model.generate(...)` は協調的中断点を持たない。
    Hugging Faceの `StoppingCriteria` を使えば次トークン境界で停止できるが、
    バックエンド非依存ではない。faster-whisper等は中断APIの提供状況が異なる。
  - 中断後のモデル状態が健全である保証を、バックエンドごとに検証する必要がある。

#### 案B: kill + 再spawn + 再ロードで代替(現行の延長)

進行中リクエストを放棄し、ワーカープロセスをkillして再spawn・再ロードする。
これは **現行の `JsonlTranscriber` がすでに行っている挙動**(4.3)である。

- **利点:** 実装が単純で、すでに動作している。バックエンドの中断APIに依存せず、
  どのモデルでも確実に処理を停止できる。中断後のモデル状態破損を考慮する必要がない。
- **欠点:** キャンセルのたびにモデル再ロードが発生し、その遅延(数秒〜数十秒、量子化と
  モデルサイズに依存)の間は次の認識を開始できない。頻繁なキャンセルでコストが累積する。

#### 採用(2026-10、issue #38)

ライブ推論の導入でリクエストが録音時間の大部分を占めるようになり、「認識は短く、キャンセルは
まれ」という下記推奨の前提が崩れた(Esc直後の録音がモデル再ロードで数秒以上止まる)。
そこで **案Aを、案Bをフォールバックとして残す形で実装した**(§2.5、§4.3)。

- 読み取りと処理の分離: ワーカーは stdin を専用スレッドで読み、処理は従来どおり1件ずつ行う。
- 協調的中断: faster-whisper はセグメント境界、VibeVoice は `StoppingCriteria` で止まる。
  中断できないバックエンド(openai-compatible)は完了後に結果を破棄する。
- 中断後のモデル状態: どちらも生成やセグメント反復を通常の終了と同じ経路で打ち切るだけで、
  ロード済みの重みには触れない。
- 猶予期間内に確認できない場合は案Bと同じくkillする。
- バージョン折衝は導入しない(§5.1 末尾)。

以下は採用前の比較時点の推奨であり、経緯として残す。

#### 推奨(採用前)

**当面は案B(現行のkill+再spawn+再ロード)を正式な仕様として維持することを推奨する。**

理由:

- 案Bはすでに実装・動作しており、バックエンド(VibeVoice / faster-whisper)の中断対応の
  有無に依存せず確実に停止できる。ADR-0002 のbatch方式では1認識が比較的短時間で完了する
  想定であり、キャンセル頻度も限定的と考えられる。
- 案Aは「`generate` 中の協調的中断」というバックエンド横断で困難な前提に依存し、
  実装・検証コストが高い。プロトコル単純性(1リクエスト1レスポンス)も崩れる。

ただし、再ロードコストが体感品質を損なうことが計測で判明した場合(R-006のキャンセル応答性、
benchmarks 参照)は、案Aを `capabilities` で折衝可能な拡張として追加し、対応バックエンドのみ
有効化する段階導入を検討する。その際は 5.1 のハンドシェイクを前提とする。
