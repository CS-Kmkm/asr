"""transformers (torch) adapter: natively supported transformers ASR models.

Qwen3-ASR is loaded from the official transformers conversion published by the
Qwen organisation (``Qwen/Qwen3-ASR-0.6B-hf``) and Cohere Transcribe 2 from
Cohere's own checkpoints (``CohereLabs/cohere-transcribe-2.0``), each pinned
by revision and SHA256, and only from the app-managed folder:
``from_pretrained`` never contacts the network here. CUDA is required unless
``ASR_DEVICE=cpu`` explicitly asks for the (slow) CPU path; ``auto`` never
falls back silently.
"""
from __future__ import annotations

import contextlib
import gc
import os
from pathlib import Path
from typing import Any

from .backends import (
    BackendError,
    _cancel_stopping_criteria,
    _eos_token_ids,
    compute_max_new_tokens,
    generation_reached_limit,
    join_segment_texts,
)
from .runtime_adapter import ManagedModel, PinnedFile, RuntimeAdapter, split_on_quiet

QWEN3_ASR_0_6B = ManagedModel(
    id="qwen3-asr-0.6b",
    display_name="Qwen3-ASR 0.6B",
    repo="Qwen/Qwen3-ASR-0.6B-hf",
    revision="7f1569a48a89f3e3f4dc3a5c9d28bddd903bc76c",
    files=(
        PinnedFile("config.json", "9eecf6f1b383e343889c2e6010e632590fa57d4bc678e151c7d6a160a0dfb04a", 2398),
        PinnedFile("generation_config.json", "9939fc9388b79bd70757f938b87381e817173d6a6158f5af6506c0b73e775c3c", 165),
        PinnedFile("model.safetensors", "d3f212dd20abecd315d830bc54ae3865e56ebfc3276484e57b771288ba27fd35", 1564928088),
        PinnedFile("processor_config.json", "bc0b230081b44e629dd5b9045b78495615c1831b4b9f4cffe97bd37e82a6156a", 487),
        PinnedFile("chat_template.jinja", "f50e6b694fbf4a683206e37869990d68333fe95d285730f084c838a34b0d98c2", 1434),
        PinnedFile("tokenizer.json", "fe1fad59be22a41ee293363fcf95fdedbc7c93f3b49270b1d2e18bd1399a7a05", 11429653),
        PinnedFile("tokenizer_config.json", "945e980986de2ca7768f3326bfdbb4fbea3406f972b8ae0be233089f2b253c11", 998),
    ),
    license="Apache-2.0",
    japanese_only=False,
    kind="qwen3_asr",
)
# Same processor/tokenizer files as 0.6B (identical digests) except config.json.
# The pinned bfloat16 weight file is about 4.1 GB on disk. GPU fit, latency and
# OOM behaviour are not yet measured on hardware (see
# docs/tasks/issue-89-qwen3-asr.md). A CUDA OOM maps to ``gpu_oom``.
QWEN3_ASR_1_7B = ManagedModel(
    id="qwen3-asr-1.7b",
    display_name="Qwen3-ASR 1.7B",
    repo="Qwen/Qwen3-ASR-1.7B-hf",
    revision="bcd2b5b7f32b480ab5790554cfa8347f246a14f3",
    files=(
        PinnedFile("config.json", "117ac8e63e2af7cae3665e5a632d6eb03f5f384915519ceb6403c15ec6533f63", 2399),
        PinnedFile("generation_config.json", "9939fc9388b79bd70757f938b87381e817173d6a6158f5af6506c0b73e775c3c", 165),
        PinnedFile("model.safetensors", "2db53c7d81bd9b8cbc6a074e89be2c968a0d373fb4ee68bb1b1e14f7042dfee1", 4076193080),
        PinnedFile("processor_config.json", "bc0b230081b44e629dd5b9045b78495615c1831b4b9f4cffe97bd37e82a6156a", 487),
        PinnedFile("chat_template.jinja", "f50e6b694fbf4a683206e37869990d68333fe95d285730f084c838a34b0d98c2", 1434),
        PinnedFile("tokenizer.json", "fe1fad59be22a41ee293363fcf95fdedbc7c93f3b49270b1d2e18bd1399a7a05", 11429653),
        PinnedFile("tokenizer_config.json", "945e980986de2ca7768f3326bfdbb4fbea3406f972b8ae0be233089f2b253c11", 998),
    ),
    license="Apache-2.0",
    japanese_only=False,
    kind="qwen3_asr",
)

# Cohere Transcribe 2 (December 2026), the official transformers checkpoints
# (`cohere_asr_v2`, transformers 5.27.0+). The 2B model and the 450M Nano share
# every file but config.json and the weights. ``fp8_scales.safetensors`` (only
# for the fast-gpu-asr runtime), the README, test audio and images are not
# pinned. GPU fit and latency are not yet measured on hardware.
def _cohere_transcribe_2_files(config_sha256: str, config_size: int, weights_sha256: str,
                               weights_size: int) -> tuple[PinnedFile, ...]:
    return (
        PinnedFile("config.json", config_sha256, config_size),
        PinnedFile("generation_config.json", "66f1c7bee7c16a0ec29b660a9c178693aa3aebc527b5b49491eae5485f947bf4", 250),
        PinnedFile("model.safetensors", weights_sha256, weights_size),
        PinnedFile("processor_config.json", "c6b8badb39b4621af0348edf9c2fca088ff178d8b6e664933c5023ced493b773", 1187),
        PinnedFile("chat_template.jinja", "54a355aeca36937a3152140f93316847497717c68bdcbd534ec0db154812746c", 1921),
        PinnedFile("special_tokens_map.json", "d385b32b139031cd70ae6d5010b6ad47803e4e5e672418a8e2a10353eddb09bf", 4086),
        PinnedFile("tokenizer.json", "e1d0e811976d86979b8d4320d26b52c626b45588b1d9bb39846613bdb054fee5", 1816684),
        PinnedFile("tokenizer_config.json", "9acb489676f6933e83f121cb0974d1f055b283dca5b7bf7c99cc647c7942abc3", 4238),
        PinnedFile("alignment_tokenizer/tokenizer.json", "f8cc0473d6eddf38289a2084c3a12bbf211911ff95819fe5f3ee43c113bb1587", 1639617),
        PinnedFile("alignment_tokenizer/tokenizer_config.json", "0c661b8af99274bf302673793b8e85ae90050d330a8be42cf121f61c64c75f68", 269),
    )


COHERE_TRANSCRIBE_2 = ManagedModel(
    id="cohere-transcribe-2.0",
    display_name="Cohere Transcribe 2",
    repo="CohereLabs/cohere-transcribe-2.0",
    revision="48365bd792a8542f8a833ee468c261106a9dc80d",
    files=_cohere_transcribe_2_files(
        "ef82fbeab78cb16d616784ca68a0b718c1fefde75bb22de1703fb7a9fa006a68", 1938,
        "fa297096a0ca09110b7d21c89a8987ed5e8bfbd377809221dd45f0da11319e30", 4294823566,
    ),
    license="Apache-2.0",
    japanese_only=False,
    kind="cohere_asr_v2",
)
COHERE_TRANSCRIBE_2_NANO = ManagedModel(
    id="cohere-transcribe-2.0-nano",
    display_name="Cohere Transcribe 2 Nano",
    repo="CohereLabs/cohere-transcribe-2.0-nano",
    revision="5c711e69110b7a9759876fe2e1ad4d831ab7bdc8",
    files=_cohere_transcribe_2_files(
        "257e3681520efc671c34dc065cb04efdb93cb0688ace7654ea2662e5ee506d95", 1936,
        "4b59b6cec716eb988ac7e2e519293d42c5ddd6c615f58914849508f6d2bedc14", 912147414,
    ),
    license="Apache-2.0",
    japanese_only=False,
    kind="cohere_asr_v2",
)
# Languages the Cohere decoder prompt accepts (processor_config.json
# `prompt_slots.language`); ``None`` asks the model to detect the language.
COHERE_LANGUAGES = frozenset({"ar", "de", "el", "en", "es", "fr", "it", "ja", "ko", "nl", "pl", "pt", "vi", "zh"})
# The Cohere processor splits audio longer than `max_audio_clip_s` minus
# `overlap_chunk_second` (35 - 5 = 30 s) into chunks decoded as one batch. The
# adapter splits takes at quiet points into chunks of at most that length
# first, so the processor never chunks (and batches) a take itself.
COHERE_CHUNK_SECONDS = 30.0

MODELS = {
    model.id: model
    for model in (QWEN3_ASR_0_6B, QWEN3_ASR_1_7B, COHERE_TRANSCRIBE_2, COHERE_TRANSCRIBE_2_NANO)
}
SAMPLE_RATE = 16_000


class TransformersAsrBackend(RuntimeAdapter):
    backend_name = "transformers-asr"
    display_label = "transformers ASR"
    install_extra = "transformers-asr"
    models = MODELS
    default_model = QWEN3_ASR_0_6B.id

    def __init__(self) -> None:
        super().__init__()
        self.processor: Any = None
        self.network: Any = None
        # Kind of the open network (``ManagedModel.kind``); ``self.model`` is
        # set by the base class only after ``_open`` (and its warm-up) returns.
        self.kind: str | None = None
        # Cached StoppingCriteriaList so per-token GPU cancel tensors are
        # reused across chunks and requests, and released on unload.
        self._cancel_criteria: Any = None

    def _import_runtime(self) -> None:
        import torch  # noqa: F401
        from transformers import AutoProcessor  # noqa: F401

        # Each model class is imported on its own: an older transformers
        # without `cohere_asr_v2` must still report the missing class as an
        # incompatible version only for the Cohere models.
        model = self.models.get(self.catalog_id)
        self._model_class(model.kind if model is not None else "qwen3_asr")

    def dependency_error(self, exc: ImportError) -> BackendError:
        # `from transformers import X` on a release without X names the
        # (installed) package itself: report the version, not a missing module.
        if exc.name == "transformers" and "cannot import name" in str(exc):
            return BackendError(
                "backend_unavailable",
                f"The installed transformers release is too old for {self.display_label} "
                f"({exc}). Run 'uv sync --extra {self.install_extra}' and restart Local Voice.",
            )
        return super().dependency_error(exc)

    @staticmethod
    def _model_class(kind: str) -> Any:
        if kind == "cohere_asr_v2":
            from transformers import CohereAsrV2ForConditionalGeneration

            return CohereAsrV2ForConditionalGeneration
        from transformers import Qwen3ASRForConditionalGeneration

        return Qwen3ASRForConditionalGeneration

    def _open(self, model: ManagedModel, paths: dict[str, Path]) -> None:
        import torch
        import transformers
        from transformers import AutoProcessor

        network_class = self._model_class(model.kind)
        folder = str(paths["config.json"].parent)
        if self.device_policy == "cpu":
            device, dtype, compute_type = "cpu", torch.float32, "float32"
        else:
            if not torch.cuda.is_available():
                raise BackendError("gpu_unsupported", f"{model.display_name} requires a CUDA GPU; set the speech device to CPU to run it slowly on the CPU")
            if getattr(torch.cuda, "is_bf16_supported", lambda: True)():
                device, dtype, compute_type = "cuda", torch.bfloat16, "bfloat16"
            else:
                device, dtype, compute_type = "cuda", torch.float16, "float16"
        self.device = device
        self.kind = model.kind
        # local_files_only: the verified folder is the only source; nothing
        # is fetched implicitly, even when a file is unexpectedly missing.
        self.processor = AutoProcessor.from_pretrained(folder, local_files_only=True)
        # use_kernels=False: since 5.27 transformers otherwise defaults to
        # "kernelizing" the model with code downloaded from the Hub
        # (kernels-community/*) on every load, which is an unpinned network
        # fetch and fails without triton on Windows.
        self.network = network_class.from_pretrained(
            folder, local_files_only=True, dtype=dtype, device_map=device, use_kernels=False,
        )
        self.network.eval()
        actual = str(next(self.network.parameters()).device)
        if not actual.startswith(device):
            raise BackendError("gpu_unsupported", f"{model.display_name} was placed on {actual.split(':')[0]}, not {device}")
        self.report_progress("warmup")
        import numpy as np

        self._generate(np.zeros(SAMPLE_RATE, dtype=np.float32), "ja", None, max_new_tokens=8)
        self.compute_type = compute_type
        self.runtime_label = f"transformers {transformers.__version__} / torch {torch.__version__}"
        if device == "cuda":
            self.device_name = torch.cuda.get_device_name(self.network.device)

    def _get_cancel_criteria(self) -> Any:
        if self._cancel_criteria is None:
            self._cancel_criteria = _cancel_stopping_criteria(self)
        return self._cancel_criteria

    def _generate(self, samples: Any, language: str | None, prompt: str | None,
                  max_new_tokens: int) -> str:
        if self.kind == "cohere_asr_v2":
            return self._generate_cohere(samples, language, max_new_tokens)
        import torch

        with torch.inference_mode():
            inputs = self.processor.apply_transcription_request(
                audio=samples, language=language, prompt=prompt or None,
                sampling_rate=SAMPLE_RATE,
            ).to(self.network.device, self.network.dtype)
            input_length = inputs["input_ids"].shape[1]
            options: dict[str, Any] = {"max_new_tokens": max_new_tokens, "do_sample": False}
            if self.cancel_requested is not None:
                options["stopping_criteria"] = self._get_cancel_criteria()
            output = self.network.generate(**inputs, **options)
            del inputs
            self.raise_if_cancelled()
            generated = output[:, input_length:]
            if generation_reached_limit(generated, max_new_tokens, _eos_token_ids(self.network)) and max_new_tokens > 8:
                raise BackendError(
                    "transcript_truncated",
                    f"Qwen3-ASR reached its {max_new_tokens}-token output limit before the transcript ended. "
                    "Record a shorter clip or raise ASR_MAX_NEW_TOKENS.",
                )
            text = self.processor.decode(generated[0], return_format="transcription_only")
            del output, generated
        return str(text).strip()

    def _generate_cohere(self, samples: Any, language: str | None, max_new_tokens: int) -> str:
        """Transcribe one clip of at most ``COHERE_CHUNK_SECONDS``.

        The decoder prompt carries the language (``None``: detected) and the
        verbatim transcript mode; Cohere Transcribe has no context prompt, so
        dictionary terms are not passed. Greedy decoding, as the model card's
        default.
        """
        import torch

        with torch.inference_mode():
            inputs = self.processor.apply_transcription_request(samples, language=language).to(
                self.network.device, dtype=self.network.dtype,
            )
            audio_chunk_index = inputs["audio_chunk_index"]
            prompt_length = inputs["decoder_input_ids"].shape[1]
            options: dict[str, Any] = {"max_new_tokens": max_new_tokens, "do_sample": False, "num_beams": 1}
            if self.cancel_requested is not None:
                options["stopping_criteria"] = self._get_cancel_criteria()
            output = self.network.generate(**inputs, **options)
            del inputs
            self.raise_if_cancelled()
            generated = output[:, prompt_length:]
            # Rows that ended early are padded; only a full-length row whose
            # last token is neither end-of-sequence nor padding was cut off.
            finished = _eos_token_ids(self.network)
            pad = getattr(getattr(self.network, "generation_config", None), "pad_token_id", None)
            if pad is not None:
                finished.add(int(pad))
            if (max_new_tokens > 8 and generated.shape[1] >= max_new_tokens
                    and any(int(token) not in finished for token in generated[:, -1])):
                raise BackendError(
                    "transcript_truncated",
                    f"Cohere Transcribe reached its {max_new_tokens}-token output limit before the transcript ended. "
                    "Raise ASR_MAX_NEW_TOKENS.",
                )
            # The whole output: `decode` reads the prompt's language token to
            # join any chunks without spaces for Japanese and Chinese.
            text = self.processor.decode(output, skip_special_tokens=True, audio_chunk_index=audio_chunk_index)[0]
            del output, generated
        return str(text).strip()

    def _recognize(self, samples: Any, rate: int, language: str | None,
                   prompt: str | None) -> tuple[str, list[dict[str, Any]]]:
        if self.kind == "cohere_asr_v2" and language is not None and language not in COHERE_LANGUAGES:
            raise BackendError(
                "language_unsupported",
                f"Cohere Transcribe does not recognize '{language}'; it supports {', '.join(sorted(COHERE_LANGUAGES))}",
            )
        if rate != SAMPLE_RATE:
            import librosa

            samples = librosa.resample(samples, orig_sr=rate, target_sr=SAMPLE_RATE)
        if self.kind == "cohere_asr_v2":
            return self._recognize_cohere(samples, language)
        duration = len(samples) / SAMPLE_RATE
        max_new_tokens = compute_max_new_tokens(duration, os.environ.get("ASR_MAX_NEW_TOKENS"))
        text = self._generate(samples, language, prompt, max_new_tokens)
        return text, [{"start": 0.0, "end": round(duration, 3), "speaker": None, "text": text}]

    def _recognize_cohere(self, samples: Any, language: str | None) -> tuple[str, list[dict[str, Any]]]:
        """Decode long audio one quiet-split chunk at a time.

        The processor would split audio over 30 s itself, but into a single
        batch: a 15-minute take would hold every chunk's encoder activations at
        once. Sequential chunks keep the peak at one chunk's and let a cancel
        stop between chunks as well as between tokens.
        """
        segments: list[dict[str, Any]] = []
        offset = 0.0
        for chunk in split_on_quiet(samples, SAMPLE_RATE, COHERE_CHUNK_SECONDS):
            self.raise_if_cancelled()
            duration = len(chunk) / SAMPLE_RATE
            max_new_tokens = compute_max_new_tokens(duration, os.environ.get("ASR_MAX_NEW_TOKENS"))
            text = self._generate(chunk, language, None, max_new_tokens)
            segments.append({"start": round(offset, 3), "end": round(offset + duration, 3), "speaker": None, "text": text})
            offset += duration
        return join_segment_texts([segment["text"] for segment in segments]), segments

    def _close(self) -> None:
        self.kind = None
        self._cancel_criteria = None
        self.network = None
        self.processor = None
        gc.collect()
        with contextlib.suppress(ImportError, RuntimeError):
            import torch

            if torch.cuda.is_available():
                torch.cuda.empty_cache()
                if hasattr(torch.cuda, "ipc_collect"):
                    torch.cuda.ipc_collect()
