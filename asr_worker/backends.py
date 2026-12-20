from __future__ import annotations

import contextlib
import gc
import math
import mimetypes
import os
import time
import wave
from pathlib import Path
from typing import Any, Callable, Iterator, Protocol
from urllib.parse import urlparse
from .diagnostics import log_exception

from .download import (
    FASTER_WHISPER_ALLOW_PATTERNS,
    FASTER_WHISPER_BUILTIN_REQUIRED_FILES,
    FASTER_WHISPER_REQUIRED_FILES,
    ProgressCallback,
    cached_snapshot_path,
    download_snapshot,
)

CancelCheck = Callable[[], bool]

MODEL_ID = "microsoft/VibeVoice-ASR-HF"
QUANTIZATIONS = {"4bit", "8bit", "bf16"}
FASTER_WHISPER_DEFAULT_MODEL = "large-v3-turbo"


class BackendError(Exception):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code
        self.message = message


def cancelled_error() -> BackendError:
    return BackendError("cancelled", "Transcription was cancelled")


class Backend(Protocol):
    model_name: str
    progress: ProgressCallback | None
    cancel_requested: CancelCheck | None

    def load(self, quantization: str) -> None: ...

    def unload(self) -> None: ...

    def transcribe(
        self,
        audio_path: Path,
        prompt: str | None,
        language: str | None = None,
        decoding: str | None = None,
    ) -> tuple[str, list[dict[str, Any]]]:
        """`decoding` is an optional per-request hint (see `DECODINGS`); a
        backend without a cheaper decode ignores it."""
        ...


class ProgressReporting:
    """Load-progress sink that the worker assigns for the duration of a load.

    Loading a cached model and downloading it on first use look identical from
    the outside, so each backend reports which stage it has reached.
    """

    progress: ProgressCallback | None = None
    backend_name: str = "unknown"
    device: str | None = None
    compute_type: str | None = None
    # Assigned by the worker for the duration of a transcription. A backend
    # polls it where it can stop early (between segments or tokens) and raises
    # the `cancelled` error; one that cannot poll simply finishes.
    cancel_requested: CancelCheck | None = None

    def report_progress(self, stage: str, **fields: Any) -> None:
        callback = self.progress
        if callback is not None:
            callback({"stage": stage, **fields})

    def is_cancel_requested(self) -> bool:
        check = self.cancel_requested
        return check is not None and check()

    def raise_if_cancelled(self) -> None:
        if self.is_cancel_requested():
            raise cancelled_error()


def faster_whisper_repo_id(model_id: str) -> str | None:
    """Resolve a faster-whisper model name to its Hugging Face repository.

    Returns None when the name is not one of the mappings faster-whisper ships;
    the caller then leaves model resolution to faster-whisper itself and only
    gives up download progress reporting.
    """
    if "/" in model_id:
        return model_id
    try:
        from faster_whisper.utils import _MODELS
    except ImportError:
        return None
    return _MODELS.get(model_id)


def faster_whisper_required_files(repo_id: str) -> list[str]:
    """Files a cached snapshot of ``repo_id`` must hold to count as complete."""
    try:
        from faster_whisper.utils import _MODELS
    except ImportError:
        return list(FASTER_WHISPER_REQUIRED_FILES)
    if repo_id in _MODELS.values():
        return list(FASTER_WHISPER_BUILTIN_REQUIRED_FILES)
    return list(FASTER_WHISPER_REQUIRED_FILES)


def faster_whisper_compute_type(quantization: str, *, cuda: bool) -> str:
    if quantization in {"4bit", "8bit"}:
        return "int8_float16" if cuda else "int8"
    if quantization == "bf16":
        return "float16" if cuda else "int8"
    raise BackendError("unsupported_quantization", f"Unsupported quantization: {quantization}")


# VibeVoice output budget. The length-based estimate assumes about 40 output
# tokens per second of audio plus a fixed headroom for the structured
# (speaker/timestamp) wrapper.
VIBEVOICE_TOKENS_PER_AUDIO_SECOND = 40
VIBEVOICE_TOKEN_HEADROOM = 128
# Tied to the app's recording limit (MAX_RECORDING_DURATION, 15 minutes, in
# src-tauri/src/commands.rs): the ceiling covers a full-length recording plus
# one minute of margin. When the clip length is known, the per-clip estimate
# (seconds x VIBEVOICE_TOKENS_PER_AUDIO_SECOND + headroom) is the binding
# budget, so a full-length take fits only if the speech stays within that
# unmeasured ~40 tokens/second estimate; denser speech can still end with
# transcript_truncated. Keep both in step if the recording limit changes.
#
# Cost: max_new_tokens is only an upper bound (generation stops at the end of
# the transcript), but a long recording really does generate tens of thousands
# of tokens, and the KV cache grows with every one of them. A 15-minute take
# therefore needs considerably more VRAM than a short one; ASR_MAX_NEW_TOKENS
# lowers the budget on GPUs that cannot hold it.
APP_MAX_RECORDING_SECONDS = 15 * 60
VIBEVOICE_MAX_NEW_TOKENS = (
    APP_MAX_RECORDING_SECONDS + 60
) * VIBEVOICE_TOKENS_PER_AUDIO_SECOND + VIBEVOICE_TOKEN_HEADROOM


def compute_max_new_tokens(
    audio_seconds: float | None,
    env_override: str | None,
    floor: int = 256,
    ceiling: int = VIBEVOICE_MAX_NEW_TOKENS,
) -> int:
    if env_override is not None:
        try:
            override = int(env_override)
        except (TypeError, ValueError):
            override = 0
        if override > 0:
            return override
    if audio_seconds is None:
        return ceiling
    estimate = int(audio_seconds * VIBEVOICE_TOKENS_PER_AUDIO_SECOND) + VIBEVOICE_TOKEN_HEADROOM
    return max(floor, min(ceiling, estimate))


# Scripts written without spaces between words, plus the full-width forms used
# with them. Hangul is excluded on purpose: Korean separates words with spaces.
_UNSPACED_SCRIPT_RANGES = (
    (0x2E80, 0x2FDF),  # CJK radicals and Kangxi radicals
    (0x3000, 0x303F),  # CJK symbols and punctuation (、。「」)
    (0x3040, 0x30FF),  # Hiragana and Katakana (including ー)
    (0x3100, 0x312F),  # Bopomofo
    (0x31F0, 0x31FF),  # Katakana phonetic extensions
    (0x3200, 0x33FF),  # Enclosed CJK letters and CJK compatibility
    (0x3400, 0x4DBF),  # CJK unified ideographs extension A
    (0x4E00, 0x9FFF),  # CJK unified ideographs
    (0xF900, 0xFAFF),  # CJK compatibility ideographs
    (0xFE30, 0xFE4F),  # CJK compatibility forms
    (0xFF00, 0xFF9F),  # Full-width forms, half-width CJK punctuation and Katakana
    (0x20000, 0x3134F),  # CJK unified ideographs extensions B and later
)


def _is_unspaced_script(char: str) -> bool:
    code = ord(char)
    return any(start <= code <= end for start, end in _UNSPACED_SCRIPT_RANGES)


_NO_SPACE_BEFORE = frozenset(".,!?;:)]}%")
_NO_SPACE_AFTER = frozenset("([{")


def join_segment_texts(texts: list[str]) -> str:
    """Join segment texts with one space, except next to CJK, kana, full-width,
    or attached ASCII punctuation.

    Japanese and Chinese are written without spaces between words, so a space
    at a segment boundary would be inserted into the user's text verbatim.
    """
    joined = ""
    for text in texts:
        text = text.strip()
        if not text:
            continue
        if (
            joined
            and not (_is_unspaced_script(joined[-1]) or _is_unspaced_script(text[0]))
            and text[0] not in _NO_SPACE_BEFORE
            and joined[-1] not in _NO_SPACE_AFTER
        ):
            joined += " "
        joined += text
    return joined


def generation_reached_limit(
    generated_ids: Any,
    max_new_tokens: int,
    eos_token_ids: set[int],
) -> bool:
    """Whether generation stopped at ``max_new_tokens`` instead of finishing.

    A sequence whose end-of-sequence token is exactly the last allowed token is
    complete, so only a full-length sequence without one counts as cut off.
    """
    if generated_ids.shape[1] < max_new_tokens:
        return False
    return int(generated_ids[0, -1]) not in eos_token_ids


def _eos_token_ids(model: Any) -> set[int]:
    eos = getattr(getattr(model, "generation_config", None), "eos_token_id", None)
    if eos is None:
        return set()
    if isinstance(eos, int):
        return {eos}
    try:
        return {int(token) for token in eos}
    except (TypeError, ValueError):
        return set()


def wav_duration_seconds(audio_path: Path) -> float | None:
    try:
        with contextlib.closing(wave.open(str(audio_path), "rb")) as handle:
            frames = handle.getnframes()
            rate = handle.getframerate()
            if rate <= 0:
                return None
            return frames / float(rate)
    except (wave.Error, OSError, EOFError):
        return None


WHISPER_SAMPLE_RATE = 16_000
# Per-request `decoding` value the app sends for live-preview requests when
# the user opts into cheaper preview decoding. Final recognition never sends it.
GREEDY_DECODING = "greedy"
DECODINGS = {GREEDY_DECODING}


def load_pcm16_wav(audio_path: Path, sample_rate: int = WHISPER_SAMPLE_RATE) -> Any | None:
    """Load a mono 16-bit PCM WAV at ``sample_rate`` as float32 samples.

    Returns the array faster-whisper's own ``decode_audio`` would produce for
    such a file (``int16 / 32768``) without its generic PyAV decode, which
    resamples frame groups and runs ``gc.collect()`` on every call. Any other
    format, an unreadable file or a header that disagrees with the data
    returns None so the caller keeps the generic decoder.
    """
    try:
        import numpy as np

        with contextlib.closing(wave.open(str(audio_path), "rb")) as handle:
            if (
                handle.getnchannels() != 1
                or handle.getsampwidth() != 2
                or handle.getframerate() != sample_rate
                or handle.getcomptype() != "NONE"
            ):
                return None
            frames = handle.getnframes()
            data = handle.readframes(frames)
        if len(data) != frames * 2:
            return None
        return np.frombuffer(data, dtype="<i2").astype(np.float32) / 32768.0
    except (wave.Error, OSError, EOFError, ValueError, ImportError):
        return None


def map_backend_exception(exc: BaseException, operation: str, backend_label: str = "VibeVoice", *, device: str | None = None) -> BackendError:
    log_exception(exc, operation)
    details: list[str] = []
    current: BaseException | None = exc
    seen: set[int] = set()
    host_memory_exhausted = False
    while current is not None and id(current) not in seen:
        seen.add(id(current))
        host_memory_exhausted |= isinstance(current, MemoryError)
        details.extend((type(current).__name__.lower(), str(current).lower()))
        current = current.__cause__ or (None if current.__suppress_context__ else current.__context__)
    diagnostic = "\n".join(details)

    if "cuda" not in diagnostic and (
        host_memory_exhausted or any(marker in diagnostic for marker in ("bad_alloc", "bad allocation"))
    ):
        return BackendError("cpu_oom", "Not enough system memory while operating the ASR model")
    if "out of memory" in diagnostic or "cuda oom" in diagnostic:
        if device == "cpu":
            return BackendError("cpu_oom", "Not enough system memory while operating the ASR model")
        return BackendError("gpu_oom", "GPU out of memory while operating the ASR model")
    if operation == "load":
        if any(marker in diagnostic for marker in ("rate limit", "ratelimit", "too many requests", "status code: 429")):
            return BackendError(
                "hf_rate_limited",
                f"Hugging Face download rate limit reached for the {backend_label} model. "
                "Set HF_TOKEN for higher limits, wait, then try again.",
            )
        if "gatedrepoerror" in diagnostic or any(
            marker in diagnostic
            for marker in (
                "gated repo",
                "gated model",
                "access to this model is restricted",
                "access to model is restricted",
            )
        ):
            return BackendError(
                "hf_auth_required",
                f"Hugging Face authorization is required to download the {backend_label} model. "
                "Set HF_TOKEN to a read token, accept any gated-model access terms, and restart Local Voice.",
            )
        if "repositorynotfounderror" in diagnostic:
            return BackendError(
                "hf_repository_unavailable",
                f"The Hugging Face repository for the {backend_label} model was not found or is private. "
                "Check the model ID; for a private model, set HF_TOKEN with read access and restart Local Voice.",
            )
        if any(
            marker in diagnostic
            for marker in (
                "401 client error",
                "403 client error",
                "status code: 401",
                "status code: 403",
                "unauthorized",
                "forbidden",
                "invalid token",
                "authentication required",
            )
        ):
            return BackendError(
                "hf_auth_required",
                f"Hugging Face authentication failed while downloading the {backend_label} model. "
                "Set a valid read token in HF_TOKEN and restart Local Voice.",
            )
        if any(
            marker in diagnostic
            for marker in (
                "connectionerror",
                "connecttimeout",
                "readtimeout",
                "name resolution",
                "network is unreachable",
                "offlinemodeisenabled",
            )
        ):
            return BackendError(
                "hf_download_failed",
                f"Could not reach Hugging Face while downloading the {backend_label} model. "
                "Check the network connection and try again.",
            )
        return BackendError("model_load_failed", f"Unable to load {backend_label} model: {type(exc).__name__}")
    return BackendError("transcription_failed", f"{backend_label} transcription failed: {type(exc).__name__}")


def vibevoice_dependency_error(exc: ModuleNotFoundError) -> BackendError:
    missing = exc.name or "unknown"
    return BackendError(
        "backend_unavailable",
        f"VibeVoice support is not installed (missing Python module: {missing}). "
        "Run 'uv sync --extra vibevoice' and restart Local Voice.",
    )


class MockBackend(ProgressReporting):
    """Model-free backend for tests and protocol debugging.

    Environment hooks let process-level tests drive the worker lifecycle
    without downloading a model:

    - ``ASR_WORKER_MOCK_HOLD_FILE``: while this file exists, ``load``,
      ``transcribe`` and ``unload`` wait. A held transcription stops when it is
      cancelled, unless ``ASR_WORKER_MOCK_IGNORE_CANCEL=1``.
    - ``ASR_WORKER_MOCK_CRASH_FILE``: a transcription that finds this file
      removes it and exits the process, so it crashes exactly once.
    - ``ASR_WORKER_MOCK_EVENT_LOG``: appends ``<pid> <event>`` lines.
    """

    backend_name = "mock"
    model_name = f"{MODEL_ID}:mock"

    def __init__(self) -> None:
        self.loaded = False

    @staticmethod
    def _log_event(event: str) -> None:
        path = os.environ.get("ASR_WORKER_MOCK_EVENT_LOG")
        if path:
            with open(path, "a", encoding="utf-8") as log:
                log.write(f"{os.getpid()} {event}\n")

    def _hold(self, *, cancellable: bool) -> None:
        hold_file = os.environ.get("ASR_WORKER_MOCK_HOLD_FILE")
        honor_cancel = cancellable and os.environ.get("ASR_WORKER_MOCK_IGNORE_CANCEL") != "1"
        while hold_file and os.path.exists(hold_file):
            if honor_cancel and self.is_cancel_requested():
                self._log_event("cancelled")
                raise cancelled_error()
            time.sleep(0.01)

    def load(self, quantization: str) -> None:
        if quantization not in QUANTIZATIONS:
            raise BackendError("unsupported_quantization", f"Unsupported quantization: {quantization}")
        if os.environ.get("ASR_WORKER_MOCK_LOAD_ERROR") == "oom":
            raise BackendError("gpu_oom", "GPU out of memory while operating the ASR model")
        if os.environ.get("ASR_WORKER_MOCK_LOAD_ERROR") == "missing":
            raise BackendError("backend_unavailable", "mock backend dependency is not installed")
        self._log_event(f"load {quantization}")
        self._hold(cancellable=False)
        self.loaded = True

    def transcribe(
        self,
        audio_path: Path,
        prompt: str | None,
        language: str | None = None,
        decoding: str | None = None,
    ) -> tuple[str, list[dict[str, Any]]]:
        self._log_event("transcribe")
        crash_file = os.environ.get("ASR_WORKER_MOCK_CRASH_FILE")
        if crash_file and os.path.exists(crash_file):
            os.remove(crash_file)
            os._exit(3)
        self._hold(cancellable=True)
        text = os.environ.get("ASR_WORKER_MOCK_TEXT", "mock transcription")
        return text, [{"start": 0.0, "end": 0.0, "speaker": 0, "text": text}]

    def unload(self) -> None:
        self._hold(cancellable=False)
        self.loaded = False


class VibeVoiceBackend(ProgressReporting):
    backend_name = "vibevoice"

    def __init__(self) -> None:
        self.model_id = os.environ.get("ASR_MODEL_ID", MODEL_ID)
        self.model_name = self.model_id
        self.processor: Any = None
        self.model: Any = None

    def load(self, quantization: str) -> None:
        if quantization not in QUANTIZATIONS:
            raise BackendError("unsupported_quantization", f"Unsupported quantization: {quantization}")

        try:
            import torch
            from transformers import AutoProcessor, VibeVoiceAsrForConditionalGeneration

            if not torch.cuda.is_available():
                raise BackendError(
                    "gpu_unsupported",
                    "VibeVoice requires a CUDA GPU; CPU fallback is disabled",
                )

            kwargs: dict[str, Any] = {"device_map": "cuda"}
            if quantization == "4bit":
                from transformers import BitsAndBytesConfig
                compute_dtype = (
                    torch.bfloat16
                    if getattr(torch.cuda, "is_bf16_supported", lambda: True)()
                    else torch.float16
                )
                kwargs["quantization_config"] = BitsAndBytesConfig(
                    load_in_4bit=True,
                    bnb_4bit_quant_type="nf4",
                    bnb_4bit_use_double_quant=True,
                    bnb_4bit_compute_dtype=compute_dtype,
                )
            elif quantization == "8bit":
                from transformers import BitsAndBytesConfig
                kwargs["quantization_config"] = BitsAndBytesConfig(load_in_8bit=True)
            else:
                kwargs["torch_dtype"] = torch.bfloat16

            self._report_pending_download()
            self.processor = AutoProcessor.from_pretrained(self.model_id)
            self.model = VibeVoiceAsrForConditionalGeneration.from_pretrained(self.model_id, **kwargs)
            device = str(next(self.model.parameters()).device)
            if not device.startswith("cuda"):
                self.processor = None
                self.model = None
                raise BackendError(
                    "gpu_unsupported",
                    "VibeVoice was not placed on CUDA; CPU fallback is disabled",
                )
            self.device = "cuda"
            self.compute_type = quantization
        except BaseException as exc:
            # A partial load (e.g. OOM inside from_pretrained) leaves tensors
            # referenced from the traceback; drop them and release the cache.
            from .runtime_adapter import release_traceback_frames  # circular at import time

            if isinstance(exc, ModuleNotFoundError):
                mapped = vibevoice_dependency_error(exc)
            elif isinstance(exc, BackendError):
                mapped = exc
            else:
                mapped = map_backend_exception(exc, "load")
            release_traceback_frames(exc)
            # Cleanup must never replace the load error the caller reports.
            with contextlib.suppress(BaseException):
                self.unload()
            if mapped is exc:
                raise
            raise mapped from exc

    def _report_pending_download(self) -> None:
        """Report that model files are still missing before transformers loads.

        transformers downloads inside ``from_pretrained`` without a progress
        hook, so only the stage is reported for this backend.
        """
        if Path(self.model_id).is_dir():
            return
        if cached_snapshot_path(self.model_id) is None:
            self.report_progress("download", model=self.model_id)

    def unload(self) -> None:
        self.model = None
        self.processor = None
        self.device = None
        self.compute_type = None
        gc.collect()
        try:
            import torch

            if torch.cuda.is_available():
                torch.cuda.empty_cache()
                # Releases CUDA inter-process cache allocations when supported.
                if hasattr(torch.cuda, "ipc_collect"):
                    torch.cuda.ipc_collect()
        except (ImportError, RuntimeError):
            # Cleanup is best-effort and must not prevent worker shutdown.
            pass

    def transcribe(
        self,
        audio_path: Path,
        prompt: str | None,
        language: str | None = None,
        decoding: str | None = None,
    ) -> tuple[str, list[dict[str, Any]]]:
        try:
            import torch

            # Inference mode removes autograd bookkeeping and view tracking for
            # the entire preprocessing/generation path. Releasing the (often
            # large) audio inputs before decoding also lowers peak live VRAM.
            with torch.inference_mode():
                inputs = self.processor.apply_transcription_request(
                    audio=str(audio_path),
                    prompt=prompt,
                ).to(self.model.device, self.model.dtype)
                input_length = inputs["input_ids"].shape[1]
                max_new_tokens = compute_max_new_tokens(
                    wav_duration_seconds(audio_path),
                    os.environ.get("ASR_MAX_NEW_TOKENS"),
                )
                generate_options: dict[str, Any] = {"max_new_tokens": max_new_tokens}
                if self.cancel_requested is not None:
                    generate_options["stopping_criteria"] = _cancel_stopping_criteria(self)
                output_ids = self.model.generate(**inputs, **generate_options)
                del inputs
                # A cancelled generation stops at the next token; its partial
                # output is never parsed.
                self.raise_if_cancelled()
                generated_ids = output_ids[:, input_length:]
                # A cut-off transcript is an unterminated JSON array, which the
                # parser reports only as an opaque JSONDecodeError.
                if generation_reached_limit(generated_ids, max_new_tokens, _eos_token_ids(self.model)):
                    del generated_ids, output_ids
                    raise BackendError(
                        "transcript_truncated",
                        f"VibeVoice reached its {max_new_tokens}-token output limit before the "
                        "transcript ended. Record a shorter clip or raise ASR_MAX_NEW_TOKENS.",
                    )
                parsed = self.processor.decode(generated_ids, return_format="parsed")[0]
                del generated_ids, output_ids
            segments = [
                {
                    "start": float(item.get("Start", 0.0)),
                    "end": float(item.get("End", 0.0)),
                    "speaker": item.get("Speaker"),
                    "text": str(item.get("Content", "")),
                }
                for item in parsed
            ]
            text = join_segment_texts([segment["text"] for segment in segments])
            return text, segments
        except BackendError:
            raise
        except BaseException as exc:
            raise map_backend_exception(exc, "transcribe") from exc


def _cancel_stopping_criteria(backend: ProgressReporting) -> Any:
    """Stop `generate` at the next token once the worker cancels the request."""
    import torch
    from transformers import StoppingCriteria, StoppingCriteriaList

    class _CancelCriteria(StoppingCriteria):
        def __init__(self) -> None:
            # Cache pre-allocated boolean tensors per (batch_size, device) to
            # avoid per-token GPU allocations and host-to-device transfers.
            self._tensors: dict[tuple[int, Any], tuple[Any, Any]] = {}

        def __call__(self, input_ids: Any, scores: Any, **kwargs: Any) -> Any:
            key = (input_ids.shape[0], input_ids.device)
            pair = self._tensors.get(key)
            if pair is None:
                false_t = torch.zeros((key[0],), dtype=torch.bool, device=key[1])
                true_t = torch.ones((key[0],), dtype=torch.bool, device=key[1])
                pair = (false_t, true_t)
                self._tensors[key] = pair
            return pair[1] if backend.is_cancel_requested() else pair[0]

    return StoppingCriteriaList([_CancelCriteria()])


def whisper_decode_overrides() -> dict[str, Any]:
    """faster-whisper threshold options set explicitly in the environment.

    Unset or empty variables add nothing, so the library defaults stay in
    effect; any other value must be valid or the backend refuses to start.
    """
    options: dict[str, Any] = {}

    def setting(name: str) -> str | None:
        value = os.environ.get(name, "").strip()
        return value or None

    def number(name: str) -> float:
        try:
            return float(os.environ[name].strip())
        except ValueError:
            return math.nan

    if setting("ASR_WHISPER_NO_SPEECH_THRESHOLD") is not None:
        value = number("ASR_WHISPER_NO_SPEECH_THRESHOLD")
        if not (math.isfinite(value) and 0.0 <= value <= 1.0):
            raise BackendError(
                "invalid_decode_option", "ASR_WHISPER_NO_SPEECH_THRESHOLD must be a number from 0 to 1"
            )
        options["no_speech_threshold"] = value
    if setting("ASR_WHISPER_LOG_PROB_THRESHOLD") is not None:
        value = number("ASR_WHISPER_LOG_PROB_THRESHOLD")
        if not math.isfinite(value):
            raise BackendError("invalid_decode_option", "ASR_WHISPER_LOG_PROB_THRESHOLD must be a finite number")
        options["log_prob_threshold"] = value
    condition = setting("ASR_WHISPER_CONDITION_ON_PREVIOUS_TEXT")
    if condition is not None:
        flags = {"1": True, "true": True, "0": False, "false": False}
        if condition.lower() not in flags:
            raise BackendError(
                "invalid_decode_option", "ASR_WHISPER_CONDITION_ON_PREVIOUS_TEXT must be 0, 1, true, or false"
            )
        options["condition_on_previous_text"] = flags[condition.lower()]
    return options


class FasterWhisperBackend(ProgressReporting):
    backend_name = "faster-whisper"

    def __init__(self) -> None:
        self.model_id = os.environ.get(
            "ASR_MODEL_ID",
            os.environ.get("ASR_FASTER_WHISPER_MODEL", FASTER_WHISPER_DEFAULT_MODEL),
        )
        self.model_name = f"faster-whisper:{self.model_id}"
        self.model: Any = None
        self.device_policy = os.environ.get("ASR_DEVICE", "auto").strip().lower()
        if self.device_policy not in {"auto", "cpu", "cuda"}:
            raise BackendError("invalid_device", "ASR_DEVICE must be auto, cpu, or cuda")
        self.device: str | None = None
        self._model_source: str | None = None
        self.decode_profile = os.environ.get("ASR_WHISPER_DECODE_PROFILE", "standard").strip().lower()
        if self.decode_profile not in {"standard", "fast", "greedy"}:
            raise BackendError("invalid_decode_profile", "ASR_WHISPER_DECODE_PROFILE must be standard, fast, or greedy")
        self.decode_overrides = whisper_decode_overrides()
        # Research telemetry only: the app protocol's segments stay unchanged.
        self.segment_metrics = os.environ.get("ASR_WHISPER_SEGMENT_METRICS") == "1"

    def load(self, quantization: str) -> None:
        if quantization not in QUANTIZATIONS:
            raise BackendError("unsupported_quantization", f"Unsupported quantization: {quantization}")
        try:
            from faster_whisper import WhisperModel
        except ImportError as exc:
            raise BackendError(
                "backend_unavailable",
                "faster-whisper is not installed; install with: pip install faster-whisper",
            ) from exc
        device: str | None = None
        try:
            import ctranslate2

            cuda = self.device_policy == "cuda"
            if self.device_policy == "auto":
                try:
                    cuda = ctranslate2.get_cuda_device_count() > 0
                except Exception as exc:
                    log_exception(exc, "load")
                    self.report_progress("cpu_fallback")
                    cuda = False
            device = "cuda" if cuda else "cpu"
            compute_type = faster_whisper_compute_type(quantization, cuda=cuda)
            model_source = self._resolve_model_files()
            self.report_progress("load")
            retry_on_cpu = False
            try:
                self.model = WhisperModel(model_source, device=device, compute_type=compute_type)
                self._warm_up()
            except Exception as exc:
                if not cuda or self.device_policy != "auto":
                    raise
                log_exception(exc, "load")
                # CUDA libraries can be missing even when a driver reports a
                # device. Exercise kernels before declaring the model ready.
                retry_on_cpu = True
            # Leave the CUDA exception handler before CPU work so an unrelated
            # CPU failure does not inherit the earlier CUDA OOM as context.
            if retry_on_cpu:
                self.model = None
                gc.collect()
                self.report_progress("cpu_fallback")
                device = "cpu"
                compute_type = "int8"
                self.model = WhisperModel(model_source, device="cpu", compute_type="int8")
                self._warm_up()
            self.device = device
            self.compute_type = compute_type
            self._model_source = model_source
        except BackendError:
            raise
        except BaseException as exc:
            self.model = None
            self.device = None
            self.compute_type = None
            raise map_backend_exception(exc, "load", "faster-whisper", device=device) from exc

    def _warm_up(self) -> None:
        import numpy as np

        self.report_progress("warmup")
        segments, _ = self.model.transcribe(
            np.zeros(8_000, dtype=np.float32),
            language="en",
            beam_size=1,
            vad_filter=False,
            condition_on_previous_text=False,
        )
        # Decoding is lazy. Consume it so missing CUDA DLLs fail during load,
        # and discard the artificial transcript without emitting user output.
        for _ in segments:
            pass

    def _resolve_model_files(self) -> str:
        """Return a local model source, downloading it only when it is missing.

        WhisperModel downloads silently, which makes a first-use download
        indistinguishable from loading a cached model. Resolving the files here
        keeps the two apart and lets the download report byte progress.
        """
        if Path(self.model_id).is_dir():
            return self.model_id
        repo_id = faster_whisper_repo_id(self.model_id)
        if repo_id is None:
            return self.model_id
        cached = cached_snapshot_path(
            repo_id, FASTER_WHISPER_ALLOW_PATTERNS, faster_whisper_required_files(repo_id)
        )
        if cached is not None:
            return cached
        if os.environ.get("ASR_OFFLINE_ONLY") == "1":
            raise BackendError("model_not_cached", "Offline mode requires the speech model already cached")
        self.report_progress("download", model=repo_id)
        return download_snapshot(
            repo_id,
            FASTER_WHISPER_ALLOW_PATTERNS,
            lambda update: self.report_progress("download", model=repo_id, **update),
        )

    def unload(self) -> None:
        self.model = None
        self.device = None
        self.compute_type = None
        self._model_source = None
        gc.collect()

    def transcribe(
        self,
        audio_path: Path,
        prompt: str | None,
        language: str | None = None,
        decoding: str | None = None,
    ) -> tuple[str, list[dict[str, Any]]]:
        segments: list[dict[str, Any]] = []
        # faster-whisper decodes lazily, so cancellation takes effect at the
        # next segment boundary.
        for segment in self.transcribe_segments(audio_path, prompt, language, decoding):
            self.raise_if_cancelled()
            segments.append(segment)
        self.raise_if_cancelled()
        text = "".join(segment["text"] for segment in segments).strip()
        return text, segments

    def transcribe_segments(
        self,
        audio_path: Path,
        prompt: str | None,
        language: str | None = None,
        decoding: str | None = None,
    ) -> Iterator[dict[str, Any]]:
        """Yield segments as faster-whisper decodes them, for streaming."""
        options = self.decode_options(decoding)
        try:
            emitted = False
            self.raise_if_cancelled()
            audio = self._audio_input(audio_path)
            for attempt in range(2):
                self.raise_if_cancelled()
                try:
                    raw_segments, _info = self.model.transcribe(
                        audio,
                        # Whisper accepts an ISO 639 language, not a regional BCP 47 tag.
                        language=language.split("-", 1)[0] if language else None,
                        hotwords=prompt if prompt else None,
                        **options,
                    )
                    for segment in raw_segments:
                        self.raise_if_cancelled()
                        value = {
                            "start": float(segment.start),
                            "end": float(segment.end),
                            "speaker": None,
                            "text": str(segment.text),
                        }
                        if self.segment_metrics:
                            for key in ("avg_logprob", "no_speech_prob"):
                                metric = getattr(segment, key, None)
                                if (
                                    isinstance(metric, (int, float)) and not isinstance(metric, bool)
                                    and math.isfinite(float(metric))
                                ):
                                    value[key] = float(metric)
                        emitted = True
                        yield value
                    return
                except Exception as exc:
                    self.raise_if_cancelled()
                    if (
                        attempt != 0 or emitted or self.device_policy != "auto"
                        or self.device != "cuda" or self._model_source is None
                        or not self._is_cuda_failure(exc)
                    ):
                        raise
                    # Restart only before publishing any segment: consumers must
                    # never receive duplicated/mixed GPU and CPU output.
                    log_exception(exc, "transcribe")
                # No active CUDA exception context may contaminate CPU errors.
                self._retry_on_cpu()
        except GeneratorExit:
            # A consumer stopped reading; that is not a transcription failure.
            raise
        except BackendError:
            raise
        except BaseException as exc:
            raise map_backend_exception(exc, "transcribe", "faster-whisper", device=self.device) from exc

    def decode_options(self, decoding: str | None) -> dict[str, Any]:
        """faster-whisper options beyond its library defaults for one request.

        The process-wide ``fast`` profile trades beam search and adds VAD;
        the ``greedy`` profile changes only beam_size to 1, leaving VAD off. A
        ``greedy`` request (live preview only) switches beam search and
        best-of sampling to a single candidate and changes nothing else, so
        VAD and every other option stay as the profile sets them. Threshold
        overrides from the environment (research runs) apply only when set.
        """
        options: dict[str, Any] = {}
        if self.decode_profile in {"fast", "greedy"}:
            options["beam_size"] = 1
        if self.decode_profile == "fast":
            options["vad_filter"] = True
        options.update(self.decode_overrides)
        if decoding == GREEDY_DECODING:
            options.update(beam_size=1, best_of=1)
        return options

    def _audio_input(self, audio_path: Path) -> Any:
        """The decoded samples of the app's own WAV, else the path.

        The app writes 16 kHz mono PCM16, which needs no resampling, so it is
        read directly. Anything else is left to faster-whisper's decoder.
        """
        extractor = getattr(self.model, "feature_extractor", None)
        sample_rate = getattr(extractor, "sampling_rate", WHISPER_SAMPLE_RATE)
        if sample_rate != WHISPER_SAMPLE_RATE:
            return str(audio_path)
        samples = load_pcm16_wav(audio_path, WHISPER_SAMPLE_RATE)
        return str(audio_path) if samples is None else samples

    @staticmethod
    def _is_cuda_failure(exc: Exception) -> bool:
        current: BaseException | None = exc
        seen: set[int] = set()
        while current is not None and id(current) not in seen:
            seen.add(id(current))
            if isinstance(current, BackendError):
                return current.code == "gpu_oom"
            diagnostic = str(current).lower()
            if any(marker in diagnostic for marker in (
                "cuda", "cudnn", "cublas", "curand", "nvrtc", "nvcuda", "out of memory",
            )):
                return True
            current = current.__cause__ or (None if current.__suppress_context__ else current.__context__)
        return False

    def _retry_on_cpu(self) -> None:
        from faster_whisper import WhisperModel

        self.raise_if_cancelled()
        previous = self.model
        try:
            # Reuse the exact resolved snapshot rather than resolving/downloading
            # another model. Preserve the old model if CPU initialization fails.
            self.model = WhisperModel(self._model_source, device="cpu", compute_type="int8")
            self._warm_up()
            self.raise_if_cancelled()
        except BaseException as exc:
            self.model = previous
            if isinstance(exc, BackendError):
                raise
            raise map_backend_exception(exc, "transcribe", "faster-whisper", device="cpu") from exc
        self.device = "cpu"
        self.compute_type = "int8"


# Idle time an HTTP connection to the transcription endpoint stays pooled.
API_KEEPALIVE_SECONDS = 60.0


class OpenAICompatibleBackend(ProgressReporting):
    """Client for OpenAI's ``POST /v1/audio/transcriptions`` contract.

    The endpoint can be OpenAI itself or a locally served compatible model. API
    credentials are read from the environment so they are not part of worker
    protocol messages or diagnostic output.
    """

    backend_name = "openai-compatible"

    def __init__(self) -> None:
        self.base_url = os.environ.get("ASR_API_BASE_URL", "https://api.openai.com/v1").rstrip("/")
        self.api_key = os.environ.get("ASR_API_KEY") or os.environ.get("OPENAI_API_KEY")
        self.model_id = os.environ.get("ASR_MODEL_ID", "gpt-4o-mini-transcribe")
        self.model_name = f"openai-compatible:{self.model_id}"
        self.timeout = self._timeout_from_env()
        self.client: Any = None
        self._client_key: tuple[str, str | None, float] | None = None

    @staticmethod
    def _timeout_from_env() -> float:
        raw = os.environ.get("ASR_API_TIMEOUT_SECONDS", "300")
        try:
            timeout = float(raw)
        except ValueError as exc:
            raise BackendError("invalid_api_config", "ASR_API_TIMEOUT_SECONDS must be a number") from exc
        if not 1 <= timeout <= 3600:
            raise BackendError("invalid_api_config", "ASR_API_TIMEOUT_SECONDS must be between 1 and 3600")
        return timeout

    def load(self, quantization: str) -> None:
        parsed = urlparse(self.base_url)
        if parsed.scheme not in {"http", "https"} or not parsed.netloc:
            raise BackendError("invalid_api_config", "ASR API base URL must be an absolute HTTP(S) URL")
        if parsed.hostname == "api.openai.com" and not self.api_key:
            raise BackendError(
                "missing_api_key",
                "OPENAI_API_KEY or ASR_API_KEY is required for api.openai.com",
            )
        try:
            import httpx

            config = self._client_config()
            if self.client is not None and self._client_key == config:
                # Same endpoint and credentials: keep the pooled connection.
                return
            self._close_client()
            headers = {"Authorization": f"Bearer {self.api_key}"} if self.api_key else {}
            # Opening the client sends nothing; the first transcription
            # connects. A longer idle expiry than httpx's 5-second default
            # lets the next take reuse that connection (and its TLS session)
            # instead of reconnecting. A connection the server closed in the
            # meantime is discarded by the pool before it is reused.
            self.client = httpx.Client(
                base_url=f"{self.base_url}/",
                headers=headers,
                timeout=self.timeout,
                limits=httpx.Limits(keepalive_expiry=API_KEEPALIVE_SECONDS),
            )
            self._client_key = config
        except ModuleNotFoundError as exc:
            raise BackendError(
                "backend_unavailable",
                "OpenAI-compatible API support is not installed (missing Python module: httpx)",
            ) from exc

    def transcribe(
        self,
        audio_path: Path,
        prompt: str | None,
        language: str | None = None,
        decoding: str | None = None,
    ) -> tuple[str, list[dict[str, Any]]]:
        if self.client is None:
            raise BackendError("model_not_loaded", "Load the API backend before transcription")
        # JSON is supported by whisper-1, GPT-4o transcription models, and
        # compatible local servers. verbose_json is not accepted by every
        # OpenAI transcription model.
        data = {"model": self.model_id, "response_format": "json"}
        if prompt:
            data["prompt"] = prompt
        if language:
            # The Audio Transcriptions API accepts the base language only.
            data["language"] = language.split("-", 1)[0]
        media_type = mimetypes.guess_type(audio_path.name)[0] or "application/octet-stream"
        # An HTTP request in flight cannot be interrupted; the worker discards
        # its result when the request was cancelled meanwhile.
        self.raise_if_cancelled()
        try:
            with audio_path.open("rb") as audio:
                response = self.client.post(
                    "audio/transcriptions",
                    data=data,
                    files={"file": (audio_path.name, audio, media_type)},
                )
            if response.status_code >= 400:
                raise BackendError(
                    "api_request_failed",
                    f"Transcription API returned HTTP {response.status_code}",
                )
            payload = response.json()
            text = payload.get("text")
            if not isinstance(text, str):
                raise BackendError("invalid_api_response", "Transcription API response has no text field")
            raw_segments = payload.get("segments", [])
            segments: list[dict[str, Any]] = []
            if isinstance(raw_segments, list):
                for segment in raw_segments:
                    if not isinstance(segment, dict):
                        continue
                    try:
                        start = float(segment.get("start", 0.0))
                        end = float(segment.get("end", 0.0))
                    except (TypeError, ValueError):
                        continue
                    segments.append(
                        {
                            "start": start,
                            "end": end,
                            "speaker": segment.get("speaker"),
                            "text": str(segment.get("text", "")),
                        }
                    )
            if not segments:
                segments = [{"start": 0.0, "end": 0.0, "speaker": None, "text": text}]
            return text, segments
        except BackendError:
            raise
        except (OSError, ValueError) as exc:
            raise BackendError(
                "api_request_failed",
                f"Unable to use transcription API: {type(exc).__name__}",
            ) from exc
        except BaseException as exc:
            # httpx is an optional runtime import; avoid coupling exception
            # matching to it while still keeping credentials and response bodies
            # out of diagnostics.
            raise BackendError(
                "api_request_failed",
                f"Transcription API request failed: {type(exc).__name__}",
            ) from exc

    def _client_config(self) -> tuple[str, str | None, float]:
        return (self.base_url, self.api_key, self.timeout)

    def _close_client(self) -> None:
        if self.client is not None:
            self.client.close()
        self.client = None
        self._client_key = None

    def unload(self) -> None:
        self._close_client()
        gc.collect()


def create_backend(name: str) -> Backend:
    if name == "mock":
        return MockBackend()
    if name == "vibevoice":
        return VibeVoiceBackend()
    if name == "faster-whisper":
        return FasterWhisperBackend()
    if name == "openai-compatible":
        if os.environ.get("ASR_QWEN_DEMO_STREAMING") == "1":
            from .qwen_streaming_api import QwenStreamingApiBackend
            return QwenStreamingApiBackend()
        return OpenAICompatibleBackend()
    if name == "speech-cpp":
        from .speech_cpp import SpeechCppBackend
        return SpeechCppBackend()
    if name == "sherpa-onnx":
        from .sherpa_onnx_runtime import SherpaOnnxBackend
        return SherpaOnnxBackend()
    if name == "transformers-asr":
        from .transformers_runtime import TransformersAsrBackend
        return TransformersAsrBackend()
    raise BackendError("unsupported_backend", f"Unsupported backend: {name}")
