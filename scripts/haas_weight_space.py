#!/usr/bin/env python3
"""Weight-space adaptation of Haas-ja-v1.5 for whispered and noisy speech (Issue #131, Part B).

The adaptation never sees a transcript. The unmodified encoder (teacher) hears
clean speech; a copy with low-rank deltas (student) hears a time-aligned
degradation of the same audio and is trained to give the teacher's encoder
output. The prediction network and the joint's output stay untouched, so no
vocabulary can be learned. Two deltas are extracted, ``whisper`` (pseudo
whispers: the spectral envelope re-excited with noise) and ``noisy`` (room
noise), and merged as ``W' = W + alpha * dW_whisper + beta * dW_noisy`` into a
new Q8_0 GGUF file, which speech.cpp runs at the unmodified model's cost.

Subcommands
-----------
verify  decode WAVs with this PyTorch port and print the texts (port parity)
ridge   closed-form ridge alignment of the subsampling projection ``sub.out``
train   extract one low-rank delta by encoder-output distillation
export  merge deltas into a new GGUF file (never overwrites)

Weights derived from JVS audio are for local personal use only and must stay
under ``bench_data/`` (JVS: non-commercial, no redistribution).
"""

from __future__ import annotations

import argparse
import hashlib
import json
import math
import mmap
import random
import re
import struct
import sys
import time
from pathlib import Path
from typing import Any

import numpy as np
import torch
import torch.nn.functional as F
import torch.utils.checkpoint

SAMPLE_RATE = 16_000
F32, F16, Q8_0 = 0, 1, 8
MEL_LOW_BINS = 25


# --------------------------------------------------------------------------- #
# GGUF
# --------------------------------------------------------------------------- #
class Gguf:
    """Read access to a GGUF v3 file's metadata and tensors."""

    _SCALARS = {0: "<B", 1: "<b", 2: "<H", 3: "<h", 4: "<I", 5: "<i", 6: "<f", 7: "<?", 10: "<Q", 11: "<q", 12: "<d"}

    def __init__(self, path: Path) -> None:
        self.path = path
        with path.open("rb") as stream:
            self.data = mmap.mmap(stream.fileno(), 0, access=mmap.ACCESS_READ)
        self._at = 0
        if self._take("<4s") != b"GGUF" or self._take("<I") != 3:
            raise ValueError(f"not a GGUF v3 file: {path}")
        tensors, fields = self._take("<Q"), self._take("<Q")
        self.fields: dict[str, Any] = {}
        for _ in range(fields):
            key = self._string()
            self.fields[key] = self._value(self._take("<I"))
        entries = []
        for _ in range(tensors):
            name = self._string()
            shape = [self._take("<Q") for _ in range(self._take("<I"))]
            entries.append((name, shape, self._take("<I"), self._take("<Q")))
        alignment = self.fields.get("general.alignment", 32)
        start = (self._at + alignment - 1) // alignment * alignment
        # name -> (shape slowest axis first, type, absolute offset)
        self.tensors = {name: (tuple(reversed(shape)), kind, start + offset) for name, shape, kind, offset in entries}

    def _take(self, layout: str) -> Any:
        value = struct.unpack_from(layout, self.data, self._at)[0]
        self._at += struct.calcsize(layout)
        return value

    def _string(self) -> str:
        size = self._take("<Q")
        value = self.data[self._at:self._at + size]
        self._at += size
        return value.decode("utf-8", errors="replace")

    def _value(self, kind: int) -> Any:
        if kind == 8:
            return self._string()
        if kind == 9:
            inner, count = self._take("<I"), self._take("<Q")
            return [self._value(inner) for _ in range(count)]
        return self._take(self._SCALARS[kind])

    def array(self, name: str) -> np.ndarray:
        shape, kind, offset = self.tensors[name]
        if kind not in (F32, F16):
            raise ValueError(f"{name} is stored as type {kind}; read it from the F16 file")
        dtype = np.float32 if kind == F32 else np.float16
        return np.frombuffer(self.data, dtype, math.prod(shape), offset).reshape(shape).astype(np.float32)


def encode_tensor(values: np.ndarray, kind: int) -> bytes:
    """``values`` in ggml's storage of ``kind``."""
    values = values.astype(np.float32)
    if kind == F32:
        return values.tobytes()
    if kind == F16:
        return values.astype(np.float16).tobytes()
    if kind != Q8_0:
        raise ValueError(f"unsupported tensor type {kind}")
    blocks = values.reshape(-1, 32)
    scale = np.abs(blocks).max(axis=1, keepdims=True) / np.float32(127)
    inverse = np.divide(np.float32(1), scale, out=np.zeros_like(scale), where=scale != 0)
    scaled = blocks * inverse
    rounded = np.copysign(np.floor(np.abs(scaled) + np.float32(0.5)), scaled).astype(np.int8)
    return np.concatenate([scale.astype("<f2").view(np.uint8), rounded.view(np.uint8)], axis=1).tobytes()


# --------------------------------------------------------------------------- #
# Model (speech.cpp src/families/fastconformer, offline attention)
# --------------------------------------------------------------------------- #
class Haas:
    """The offline encoder, joint and KDA prediction network over a dict of tensors."""

    def __init__(self, source: Gguf, device: str) -> None:
        self.meta = source.fields
        self.device = device
        self.w = {name: torch.from_numpy(source.array(name)).to(device)
                  for name in source.tensors if not name.startswith(("spk.", "film."))}
        self.layers = self.meta["fastconformer.encoder.num_layers"]
        self.heads = self.meta["fastconformer.encoder.num_heads"]
        self.width = self.meta["fastconformer.encoder.d_model"]
        self.window = F.pad(self.w["frontend.window"], (56, 56))
        # name -> (A, B): the low-rank delta B @ A added to a matrix.
        self.lora: dict[str, tuple[torch.Tensor, torch.Tensor]] = {}
        self.checkpoint = False

    def log_mel(self, audio: torch.Tensor) -> torch.Tensor:
        """Un-normalized log-mel power, [batch, frames, mels]."""
        with torch.autocast(self.device, enabled=False):
            audio = audio.float()
            emphasized = torch.cat([audio[:, :1], audio[:, 1:] - 0.97 * audio[:, :-1]], dim=1)
            spectrum = torch.stft(emphasized, 512, 160, window=self.window, center=True, pad_mode="constant", return_complex=True)
            power = spectrum.abs().square().transpose(1, 2)[:, :audio.shape[1] // 160]
            return torch.log(power @ self.w["frontend.filterbank"].T + 2.0 ** -24)

    def features(self, audio: torch.Tensor) -> torch.Tensor:
        mel = self.log_mel(audio)
        return (mel - mel.mean(1, keepdim=True)) / (mel.std(1, keepdim=True) + 1e-5)

    def linear(self, x: torch.Tensor, name: str, bias: bool = False) -> torch.Tensor:
        y = F.linear(x, self.w[name + ".weight"], self.w[name + ".bias"] if bias else None)
        if name in self.lora:
            a, b = self.lora[name]
            y = y + F.linear(F.linear(x, a), b)
        return y

    def norm(self, x: torch.Tensor, name: str) -> torch.Tensor:
        return F.layer_norm(x, (self.width,), self.w[name + ".weight"], self.w[name + ".bias"], 1e-5)

    def conv_features(self, features: torch.Tensor) -> torch.Tensor:
        """The subsampling's convolutions, flattened: the input of ``sub.out``."""
        w = self.w
        x = F.relu(F.conv2d(features[:, None], w["sub.conv.0.weight"], w["sub.conv.0.bias"], 2, 1))
        for i in (1, 2):
            p = f"sub.conv.{i}."
            x = F.conv2d(x, w[p + "dw.weight"], w[p + "dw.bias"], 2, 1, groups=256)
            x = F.relu(F.conv2d(x, w[p + "pw.weight"][:, :, None, None], w[p + "pw.bias"]))
        return x.permute(0, 2, 1, 3).flatten(2)

    def positions(self, frames: int) -> torch.Tensor:
        position = torch.arange(frames - 1, -frames, -1, device=self.device, dtype=torch.float32)
        angle = position[:, None] * torch.exp(torch.arange(0, self.width, 2, device=self.device) * (-math.log(10000.0) / self.width))
        return torch.stack([angle.sin(), angle.cos()], dim=2).flatten(1)

    def attention(self, x: torch.Tensor, pe: torch.Tensor, p: str) -> torch.Tensor:
        batch, t, _ = x.shape
        dk = self.width // self.heads
        h = self.norm(x, p + "attn_norm")
        q, k, v = (self.linear(h, p + "attn_" + part).view(batch, t, self.heads, dk) for part in "qkv")
        pos = self.linear(pe, p + "attn_pos").view(2 * t - 1, self.heads, dk).transpose(0, 1)
        content = (q + self.w[p + "attn_pos_bias_u"]).transpose(1, 2) @ k.permute(0, 2, 3, 1)
        relative = (q + self.w[p + "attn_pos_bias_v"]).transpose(1, 2) @ pos.transpose(1, 2)
        # Element (i, j) is the encoding of the relative position i - j.
        relative = F.pad(relative, (1, 0)).view(batch, self.heads, 2 * t, t)[:, :, 1:].reshape(batch, self.heads, t, 2 * t - 1)[..., :t]
        weights = ((content + relative) / math.sqrt(dk)).softmax(-1)
        return x + self.linear((weights @ v.transpose(1, 2)).transpose(1, 2).flatten(2), p + "attn_out")

    def layer(self, x: torch.Tensor, pe: torch.Tensor, index: int) -> torch.Tensor:
        p = f"blk.{index}."

        def feed_forward(y: torch.Tensor, name: str) -> torch.Tensor:
            return y + 0.5 * self.linear(F.silu(self.linear(self.norm(y, name + "_norm"), name + "_up")), name + "_down")

        x = self.attention(feed_forward(x, p + "ff1"), pe, p)
        h = self.norm(x, p + "conv_norm")
        h = self.linear(h, p + "conv_pw1_a") * torch.sigmoid(self.linear(h, p + "conv_pw1_gate"))
        h = F.conv1d(h.transpose(1, 2), self.w[p + "conv_dw.weight"][:, None], self.w[p + "conv_dw.bias"], padding=4, groups=self.width)
        x = x + self.linear(F.silu(h).transpose(1, 2), p + "conv_pw2")
        return self.norm(feed_forward(x, p + "ff2"), p + "out_norm")

    def encode(self, audio: torch.Tensor) -> torch.Tensor:
        """The encoder's frames projected into the joint, [batch, frames, 640]."""
        x = self.linear(self.conv_features(self.features(audio)), "sub.out", True) * 32.0
        pe = self.positions(x.shape[1])
        for index in range(self.layers):
            if self.checkpoint and torch.is_grad_enabled():
                x = torch.utils.checkpoint.checkpoint(self.layer, x, pe, index, use_reentrant=False)
            else:
                x = self.layer(x, pe, index)
        return self.linear(x, "joint.enc", True)

    # Greedy TDT decoding, only to check the port against speech.cpp.
    def _predict(self, label: int, state: list[dict[str, torch.Tensor]]) -> torch.Tensor:
        w, x = self.w, self.w["pred.embed.weight"][label]
        for index, layer in enumerate(state):
            p = f"pred.kda.{index}."
            normed = F.layer_norm(x, (640,), w[p + "norm.weight"], w[p + "norm.bias"], 1e-5)
            parts = {}
            for part in "qkv":
                window = torch.cat([layer[part][:, 1:], (w[p + part + ".weight"] @ normed)[:, None]], 1)
                layer[part] = window
                parts[part] = F.silu((window * w[p + part + "_conv.weight"]).sum(1)).view(5, 64)
            q, k = (parts[n] / (parts[n].square().sum(-1, keepdim=True) + 1e-6).sqrt() for n in "qk")
            gate = F.softplus((w[p + "f_b.weight"] @ (w[p + "f_a.weight"] @ normed) + w[p + "dt_bias"]).view(5, 64))
            memory = layer["s"] * torch.exp(-gate * w[p + "a_log"].exp()[:, None])[:, :, None]
            beta = torch.sigmoid(w[p + "b.weight"] @ normed)[:, None]
            error = beta * (parts["v"] - torch.einsum("hkv,hk->hv", memory, k))
            layer["s"] = memory + torch.einsum("hk,hv->hkv", k, error)
            out = torch.einsum("hkv,hk->hv", layer["s"], q)
            out = out / (out.square().mean(-1, keepdim=True) + 1e-5).sqrt() * w[p + "o_norm.weight"]
            out = out * torch.sigmoid(w[p + "g_b.weight"] @ (w[p + "g_a.weight"] @ normed) + w[p + "g_b.bias"]).view(5, 64)
            x = x + w[p + "o.weight"] @ out.flatten()
        return F.layer_norm(x, (640,), w["pred.norm.weight"], w["pred.norm.bias"], 1e-5)

    @torch.no_grad()
    def transcribe(self, audio: torch.Tensor) -> str:
        frames, blank = self.encode(audio[None])[0].float(), 3072
        state = [{**{n: torch.zeros(320, 4, device=self.device) for n in "qkv"},
                  "s": torch.zeros(5, 64, 64, device=self.device)} for _ in range(2)]
        at, on_frame, ids = 0, 0, []
        prediction = self.linear(self._predict(blank, state), "joint.pred", True)
        while at < len(frames):
            logits = self.linear(F.relu(frames[at] + prediction), "joint.out", True)
            label, duration = int(logits[:blank + 1].argmax()), int(logits[blank + 1:].argmax())
            if label == blank:
                at, on_frame = at + max(duration, 1), 0
                continue
            ids.append(label)
            prediction = self.linear(self._predict(label, state), "joint.pred", True)
            on_frame = 0 if duration else on_frame + 1
            at += duration
            if on_frame >= 10:
                at, on_frame = at + 1, 0
        tokens = self.meta["fastconformer.tokenizer.tokens"]
        data = b"".join(bytes([int(tokens[i][3:5], 16)]) if re.fullmatch(r"<0x[0-9A-F]{2}>", tokens[i])
                        else tokens[i].replace("\u2581", " ").encode() for i in ids)
        return data.decode("utf-8", errors="replace").strip()


# --------------------------------------------------------------------------- #
# Audio and paired degradations
# --------------------------------------------------------------------------- #
def load_wav(path: Path) -> np.ndarray:
    import soundfile
    samples, rate = soundfile.read(path, dtype="float32", always_2d=True)
    samples = samples.mean(1)
    if rate != SAMPLE_RATE:
        from scipy.signal import resample_poly
        divisor = math.gcd(rate, SAMPLE_RATE)
        samples = resample_poly(samples, SAMPLE_RATE // divisor, rate // divisor).astype(np.float32)
    return samples


def room_noise(shape: torch.Size, device: str) -> torch.Tensor:
    """Unit-RMS noise with a random spectral slope (white to brown-ish) per item."""
    spectrum = torch.fft.rfft(torch.randn(shape, device=device))
    frequency = torch.linspace(0, SAMPLE_RATE / 2, spectrum.shape[1], device=device).clamp(min=60)
    slope = torch.rand(shape[0], 1, device=device) * 0.75
    noise = torch.fft.irfft(spectrum * (frequency / 1000)[None] ** -slope, shape[1])
    return noise / noise.square().mean(1, keepdim=True).sqrt()


def add_noise(audio: torch.Tensor, low: float, high: float) -> torch.Tensor:
    snr = low + (high - low) * torch.rand(audio.shape[0], 1, device=audio.device)
    level = audio.square().mean(1, keepdim=True).sqrt() * 10 ** (-snr / 20)
    return audio + level * room_noise(audio.shape, audio.device.type)


def pseudo_whisper(audio: torch.Tensor) -> torch.Tensor:
    """Whispered-like speech with the input's timing and articulation.

    The cepstrally smoothed envelope of each frame is moved up in frequency
    (more at low frequencies, as F1 and F2 move in whispering), stripped of
    the F0 region, flattened in level between voiced and unvoiced frames, and
    excited with noise.
    """
    batch, device = audio.shape[0], audio.device
    window = torch.hann_window(512, device=device)
    magnitude = torch.stft(audio, 512, 128, window=window, return_complex=True).abs().clamp(min=1e-6)
    cepstrum = torch.fft.irfft(magnitude.log(), dim=1)
    lifter = torch.zeros(512, device=device)
    lifter[:28], lifter[-27:] = 1, 1  # below the pitch period of a 570 Hz voice
    envelope = torch.fft.rfft(cepstrum * lifter[None, :, None], dim=1).real
    hertz = torch.linspace(0, SAMPLE_RATE / 2, 257, device=device)[None]
    shift = 40 + 160 * torch.rand(batch, 1, device=device)
    source = (hertz - shift * torch.exp(-hertz / 1500)).clamp(min=0) / (SAMPLE_RATE / 2) * 256
    low = source.floor().long().clamp(max=255)
    fraction = (source - low)[:, :, None]
    index = low[:, :, None].expand(-1, -1, envelope.shape[2])
    envelope = envelope.gather(1, index) * (1 - fraction) + envelope.gather(1, index + 1) * fraction
    # Energy below the first formant disappears; the tilt flattens.
    cut = 250 + 250 * torch.rand(batch, 1, device=device)
    tilt = (2 + 4 * torch.rand(batch, 1, device=device)) * math.log(10) / 20
    octaves = torch.log2(hertz.clamp(min=125) / 1000)
    envelope = envelope + (tilt * octaves - 1.5 * F.softplus((cut - hertz) / 60))[:, :, None]
    level = envelope.logsumexp(1, keepdim=True)
    peak = level.amax(2, keepdim=True)
    envelope = envelope + 0.35 * (peak - level).clamp(max=4) - 0.35 * 4
    noise = torch.stft(torch.randn_like(audio), 512, 128, window=window, return_complex=True)
    noise = noise / noise.abs().square().mean((1, 2), keepdim=True).sqrt()
    return torch.istft(envelope.exp() * noise, 512, 128, window=window, length=audio.shape[1])


def degrade(audio: torch.Tensor, kind: str) -> torch.Tensor:
    if kind == "noisy":
        return add_noise(audio, 2, 25)
    whispered = pseudo_whisper(audio)
    return add_noise(whispered, 12, 40)


def training_files(args: argparse.Namespace) -> list[Path]:
    files = sorted(path for root in args.audio for path in Path(root).rglob("*.wav"))
    if not files:
        raise SystemExit("no training WAV found")
    return files


# --------------------------------------------------------------------------- #
# Subcommands
# --------------------------------------------------------------------------- #
def publish(path: Path, payload: dict[str, Any]) -> None:
    if path.exists():
        raise SystemExit(f"refusing to overwrite {path}")
    path.parent.mkdir(parents=True, exist_ok=True)
    torch.save(payload, path)
    print(f"wrote {path}")


def command_verify(args: argparse.Namespace) -> None:
    model = Haas(Gguf(args.model), args.device)
    for path in args.wav:
        print(model.transcribe(torch.from_numpy(load_wav(path)).to(args.device)))


def batches(files: list[Path], size: int, seconds: float, rng: random.Random) -> Any:
    """Endless [batch, samples] crops; items of a batch have similar lengths."""
    audio = sorted((load_wav(path) for path in files), key=len)
    audio = [item for item in audio if len(item) >= SAMPLE_RATE]
    groups = [audio[i:i + size] for i in range(0, len(audio) - size + 1, size)]
    while True:
        rng.shuffle(groups)
        for group in groups:
            length = min(int(seconds * SAMPLE_RATE), min(map(len, group)))
            starts = [rng.randint(0, len(item) - length) for item in group]
            yield torch.from_numpy(np.stack([item[s:s + length] for item, s in zip(group, starts)]))


def low_mel_columns(bins: int) -> torch.Tensor:
    """sub.out's inputs (256 channels x 16 positions, 8 bins apart) centred below mel bin ``bins``."""
    position = torch.arange(4096) % 16
    return torch.nonzero(position * 8 < bins)[:, 0]


@torch.no_grad()
def command_ridge(args: argparse.Namespace) -> None:
    """min_W ||W h(degraded) - W0 h(clean)||^2 + ridge ||W - W0||^2, over sub.out's inputs.

    ``--mel-bins N`` changes only the inputs centred on the lowest N mel bins:
    the convolutions share weights across bins, so sub.out is the first place
    after the per-feature normalization where bins can be told apart.
    """
    torch.manual_seed(args.seed)
    model = Haas(Gguf(args.model), args.device)
    gram = torch.zeros(4097, 4097, dtype=torch.float64, device=args.device)
    cross = torch.zeros(4097, 1024, dtype=torch.float64, device=args.device)
    weight = torch.cat([model.w["sub.out.weight"], model.w["sub.out.bias"][:, None]], 1).double()
    stream = batches(training_files(args), args.batch, args.seconds, random.Random(args.seed))
    started, frames = time.time(), 0
    for _ in range(args.steps):
        clean = next(stream).to(args.device)
        target = model.conv_features(model.features(clean)).flatten(0, 1).double()
        target = target @ weight[:, :-1].T + weight[:, -1]
        kinds = ("whisper", "noisy") if args.kind == "both" else (args.kind,)
        for heard in (clean, *(degrade(clean, kind) for kind in kinds)):
            h = model.conv_features(model.features(heard)).flatten(0, 1).double()
            h = torch.cat([h, torch.ones_like(h[:, :1])], 1)
            gram += h.T @ h
            cross += h.T @ (target - h @ weight.T)
            frames += len(h)
    free = low_mel_columns(args.mel_bins).to(args.device) if args.mel_bins else torch.arange(4097, device=args.device)
    gram, cross = gram[free][:, free], cross[free]
    scale = args.ridge * gram.diagonal().mean()
    delta = torch.zeros_like(weight)
    delta[:, free] = torch.linalg.solve(gram + scale * torch.eye(len(free), dtype=torch.float64, device=args.device), cross).T
    delta = delta.float()
    print(f"{frames} frames, relative change {float(delta.norm() / weight.norm()):.4f}, {time.time() - started:.0f} s")
    publish(args.output, {"kind": args.kind, "method": "ridge", "args": {k: str(v) for k, v in vars(args).items()},
                          "delta": {"sub.out.weight": delta[:, :-1].cpu(), "sub.out.bias": delta[:, -1].cpu()}})


def command_train(args: argparse.Namespace) -> None:
    torch.manual_seed(args.seed)
    torch.backends.cuda.matmul.allow_tf32 = True
    model = Haas(Gguf(args.model), args.device)
    model.checkpoint = args.checkpoint
    names = ["sub.out", "joint.enc"] + [f"blk.{i}.{part}" for i in range(args.layers) for part in (
        "ff1_up", "ff1_down", "ff2_up", "ff2_down", "attn_q", "attn_k", "attn_v", "attn_out",
        "conv_pw1_a", "conv_pw1_gate", "conv_pw2")]
    lora = {}
    for name in names:
        rows, columns = model.w[name + ".weight"].shape
        a = torch.randn(args.rank, columns, device=args.device) / math.sqrt(columns)
        lora[name] = (a.requires_grad_(), torch.zeros(rows, args.rank, device=args.device, requires_grad=True))
    parameters = [tensor for pair in lora.values() for tensor in pair]
    optimizer = torch.optim.AdamW(parameters, lr=args.lr, weight_decay=0.01)
    schedule = torch.optim.lr_scheduler.LambdaLR(optimizer, lambda step: min(1, (step + 1) / 50) * 0.5 * (
        1 + math.cos(math.pi * min(1, step / args.steps))))
    stream = batches(training_files(args), args.batch, args.seconds, random.Random(args.seed))
    started, history = time.time(), []
    for step in range(args.steps):
        clean = next(stream).to(args.device)
        with torch.autocast(args.device, torch.bfloat16):
            with torch.no_grad():
                model.lora = {}
                target = model.encode(clean).float()
                scale = target.var(dim=(0, 1), keepdim=True) + 1e-3
                heard = torch.cat([degrade(clean, args.kind), clean[:max(1, len(clean) // 4)]])
            model.lora = lora
            output = model.encode(heard).float()
        error = ((output - torch.cat([target, target[:max(1, len(clean) // 4)]])).square() / scale).mean((1, 2))
        adapted, kept = error[:len(clean)].mean(), error[len(clean):].mean()
        (adapted + args.keep_weight * kept).backward()
        torch.nn.utils.clip_grad_norm_(parameters, 1.0)
        optimizer.step()
        schedule.step()
        optimizer.zero_grad(set_to_none=True)
        history.append((float(adapted), float(kept)))
        if (step + 1) % 50 == 0:
            recent = np.mean(history[-50:], axis=0)
            print(f"step {step + 1} degraded {recent[0]:.4f} clean {recent[1]:.4f} {time.time() - started:.0f} s", flush=True)
    delta = {name + ".weight": (b @ a).detach().cpu() for name, (a, b) in lora.items()}
    publish(args.output, {"kind": args.kind, "method": "lora", "args": {k: str(v) for k, v in vars(args).items()},
                          "history": history, "delta": delta})


def command_export(args: argparse.Namespace) -> None:
    """Q8_0 file with the merged matrices re-quantized from the F16 weights."""
    source, target = Gguf(args.model), Gguf(args.base)
    if args.output.exists():
        raise SystemExit(f"refusing to overwrite {args.output}")
    merged: dict[str, np.ndarray] = {}
    for spec in args.delta:
        path, _, scale = spec.rpartition("=")
        for name, delta in torch.load(path, map_location="cpu", weights_only=True)["delta"].items():
            if name.startswith(("pred.", "joint.pred", "joint.out")):
                raise SystemExit(f"the prediction network must stay frozen: {name}")
            merged.setdefault(name, source.array(name).copy())
            merged[name] += float(scale) * delta.numpy().reshape(merged[name].shape)
    data = bytearray(target.data)
    for name, values in merged.items():
        shape, kind, offset = target.tensors[name]
        if shape != values.shape:
            raise SystemExit(f"{name}: shape {values.shape} differs from the base file's {shape}")
        encoded = encode_tensor(values, kind)
        data[offset:offset + len(encoded)] = encoded
    args.output.parent.mkdir(parents=True, exist_ok=True)
    with args.output.open("xb") as stream:
        stream.write(data)
    record = {"base_sha256": hashlib.sha256(target.data).hexdigest(), "source": args.model.name, "deltas": args.delta,
              "tensors": len(merged), "sha256": hashlib.sha256(data).hexdigest()}
    args.output.with_suffix(".json").write_text(json.dumps(record, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(record))


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--device", default="cuda")
    commands = parser.add_subparsers(dest="command", required=True)
    verify = commands.add_parser("verify")
    verify.add_argument("wav", nargs="+", type=Path)
    verify.set_defaults(run=command_verify)
    for name, run in (("ridge", command_ridge), ("train", command_train)):
        sub = commands.add_parser(name)
        sub.add_argument("--kind", choices=("whisper", "noisy", "both") if name == "ridge" else ("whisper", "noisy"), required=True)
        sub.add_argument("--audio", action="append", required=True, help="folder of clean training WAVs; repeatable")
        sub.add_argument("--output", type=Path, required=True)
        sub.add_argument("--steps", type=int, default=600 if name == "train" else 60)
        sub.add_argument("--batch", type=int, default=8)
        sub.add_argument("--seconds", type=float, default=8.0)
        sub.add_argument("--seed", type=int, default=20261222)
        sub.set_defaults(run=run)
        if name == "ridge":
            sub.add_argument("--ridge", type=float, default=0.1)
            sub.add_argument("--mel-bins", type=int, default=0, help="change only the inputs of the lowest N mel bins (0: all)")
        else:
            sub.add_argument("--layers", type=int, default=12)
            sub.add_argument("--rank", type=int, default=16)
            sub.add_argument("--lr", type=float, default=5e-4)
            sub.add_argument("--keep-weight", type=float, default=1.0)
            sub.add_argument("--checkpoint", action="store_true", help="trade time for GPU memory")
    export = commands.add_parser("export")
    export.add_argument("--base", type=Path, required=True, help="the unmodified Q8_0 file")
    export.add_argument("--delta", action="append", required=True, metavar="FILE=SCALE")
    export.add_argument("--output", type=Path, required=True)
    export.set_defaults(run=command_export)
    for sub in commands.choices.values():
        sub.add_argument("--model", type=Path, required=True, help="the F16 file of the same model")
    args = parser.parse_args(argv)
    args.run(args)
    return 0


if __name__ == "__main__":
    sys.exit(main())
