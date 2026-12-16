"""Kanaria v1.0 (Parakeet 株式会社・Apache-2.0) で、日本語を CPU だけで書き起こす。

モデルは Hugging Face の Parakeet-Inc/kanaria (版 v1.0) を手元に置いて使い、書き起こしの間はネットにつながない。
1 回に渡せる声は 60 秒までなので、声のある区間 (silero VAD) に分けて順に読む。
出す形は faster-whisper の道と同じ (区間ごとの text と、時刻つきの words)。
"""
import importlib.metadata
import json
import os
import re
import time
from pathlib import Path

import numpy as np

REPO = "Parakeet-Inc/kanaria"
REVISION = "v1.0"
SUBDIR = "onnx/v1_0"
REQUIRED = ("encoder.q8.onnx", "decoder.onnx", "joiner.onnx", "tokens.txt", "model.json")
RATE = 16_000
MAX_CHUNK_SECONDS = 30  # モデルの上限は 60 秒。余裕をみて半分で切る。
# ponytail: 1 文字の終わりの時刻は出ないので、次の文字の始まりか、始まり + 200 ms の早い方とみなす。
#   無音 900 ms で発言を区切る (transcribe.SILENCE_BREAK_MS) には足りる。字ごとの長さが要るなら強制アラインメントに替える。
CHAR_MS = 200
DOWNLOAD_HINT = (f"hf download {REPO} --revision {REVISION} --include "
                 + " ".join(f'"{SUBDIR}/{name}"' for name in REQUIRED))


def local_model():
    """手元の Hugging Face の置き場から、版 v1.0 のモデルのフォルダを返す (無ければ取り方を添えて止める)。"""
    cache = Path(os.environ.get("HF_HUB_CACHE") or Path.home() / ".cache" / "huggingface" / "hub")
    repo = cache / ("models--" + REPO.replace("/", "--"))
    try:
        ref = (repo / "refs" / REVISION).read_text(encoding="utf-8").strip()
    except OSError:
        raise FileNotFoundError(f"Kanaria のモデルが手元にありません。次の行で取ってください: {DOWNLOAD_HINT}") from None
    if not re.fullmatch(r"[0-9a-f]{40}", ref):
        raise ValueError("手元の Kanaria のモデルの版が読み取れません。")
    model = repo / "snapshots" / ref / SUBDIR
    missing = [name for name in REQUIRED if not (model / name).is_file()]
    if missing:
        raise FileNotFoundError(f"手元の Kanaria のモデルに {', '.join(missing)} がありません。次の行で取ってください: {DOWNLOAD_HINT}")
    return model


def mel_banks(spec):
    """Kaldi の MelBanks と同じ三角の重み (fft の 0〜255 番の幅に対する 80 本)。"""
    pre = spec["preprocessing"]
    window = RATE * pre["frame_length_ms"] // 1000
    padded = 1 << (window - 1).bit_length()
    width = RATE / padded

    def mel(freq):
        return 1127.0 * np.log(1.0 + freq / 700.0)

    low, high = mel(pre["low_freq_hz"]), mel(pre["high_freq_hz"])
    delta = (high - low) / (pre["num_mel_bins"] + 1)
    fft_mel = mel(width * np.arange(padded // 2))
    banks = np.zeros((pre["num_mel_bins"], padded // 2 + 1))
    for index in range(pre["num_mel_bins"]):
        left, center, right = low + index * delta, low + (index + 1) * delta, low + (index + 2) * delta
        rising = (fft_mel - left) / (center - left)
        falling = (right - fft_mel) / (right - center)
        inside = (fft_mel > left) & (fft_mel < right)
        banks[index, :padded // 2] = np.where(inside, np.where(fft_mel <= center, rising, falling), 0.0)
    return banks


def fbank(samples, spec, banks):
    """Kaldi の fbank (snip_edges=false・povey 窓・dither 0) を numpy で作る。値は -1〜1 の声のまま (×32768 しない)。"""
    pre = spec["preprocessing"]
    window = RATE * pre["frame_length_ms"] // 1000
    shift = RATE * pre["frame_shift_ms"] // 1000
    padded = 1 << (window - 1).bit_length()
    count = (len(samples) + shift // 2) // shift
    if count < 1:
        return np.zeros((0, pre["num_mel_bins"]), dtype=np.float32)
    starts = np.arange(count) * shift + shift // 2 - window // 2
    index = starts[:, None] + np.arange(window)[None, :]
    size = len(samples)
    index = np.where(index < 0, -index - 1, index)  # 端は Kaldi と同じく折り返す
    index = np.where(index >= size, 2 * size - 1 - index, index)
    frames = samples.astype(np.float64)[np.clip(index, 0, size - 1)]
    frames -= frames.mean(axis=1, keepdims=True)
    coeff = pre["preemphasis_coefficient"]
    frames[:, 1:] -= coeff * frames[:, :-1]
    frames[:, 0] -= coeff * frames[:, 0]
    povey = (0.5 - 0.5 * np.cos(2 * np.pi * np.arange(window) / (window - 1))) ** 0.85
    power = np.abs(np.fft.rfft(frames * povey, n=padded)) ** 2
    energies = power @ banks.T
    return np.log(np.maximum(energies, np.finfo(np.float32).eps)).astype(np.float32)


class Kanaria:
    def __init__(self, model_dir, threads=None):
        import onnxruntime as ort

        self.spec = json.loads((model_dir / "model.json").read_text(encoding="utf-8"))
        threads = threads or min(4, os.cpu_count() or 1)

        def session(name, count):
            options = ort.SessionOptions()
            options.intra_op_num_threads = count
            return ort.InferenceSession(str(model_dir / name), options, providers=["CPUExecutionProvider"])

        self.encoder = session("encoder.q8.onnx", threads)
        self.decoder = session("decoder.onnx", 1)
        self.joiner = session("joiner.onnx", 1)
        rows = (model_dir / "tokens.txt").read_text(encoding="utf-8").splitlines()
        self.tokens = {int(index): token for token, index in (row.rsplit(" ", 1) for row in rows if row.strip())}
        self.blank = self.spec["blank_id"]
        self.frame_ms = self.spec["encoder_frame_shift_ms"]
        self.banks = mel_banks(self.spec)

    def decode(self, samples):
        """1 区間 (60 秒まで) を貪欲法で読み、(文字, 区間の頭からの ms, 確からしさ) を返す。"""
        features = fbank(samples, self.spec, self.banks)
        if len(features) < 9:
            return []
        frames, lengths = self.encoder.run(
            ["encoder_out", "encoder_out_lens"],
            {"x": features[None], "x_lens": np.array([len(features)], dtype=np.int64)})
        frames = frames[0, :int(lengths[0])]
        context = np.array([list(self.spec["decoder_initial_context"])], dtype=np.int64)
        state = self.decoder.run(["decoder_out"], {"y": context})[0]
        found = []
        position = 0
        # 空白 (blank) が続く間は文脈が変わらないので、16 枠ずつまとめて joiner に通す。結果は 1 枠ずつ読むのと同じ。
        while position < len(frames):
            block = frames[position:position + 16]
            logits = self.joiner.run(["logit"], {"encoder_out": block,
                                                 "decoder_out": np.repeat(state, len(block), axis=0)})[0]
            best = logits.argmax(axis=1)
            emitted = np.flatnonzero(best != self.blank)
            if not emitted.size:
                position += len(block)
                continue
            offset = int(emitted[0])
            token = int(best[offset])
            row = logits[offset].astype(np.float64)
            top = row.max()
            probability = float(1.0 / np.exp(row - top).sum())
            found.append((self.tokens[token], (position + offset) * self.frame_ms, probability))
            context[0] = [context[0, 1], token]
            state = self.decoder.run(["decoder_out"], {"y": context})[0]
            position += offset + 1
        return found


def group_words(chars, phrases):
    """1 文字ずつの結果を、指示語 (「ここ」「これから」など) と英数字の並びだけまとめて語にする。
    render の指示語の見つけ方は語の頭で見るため、「こ」「こ」のままだと「ここ」を拾えない。"""
    longest = sorted(phrases, key=len, reverse=True)
    words = []
    index = 0
    while index < len(chars):
        rest = "".join(text for text, _, _ in chars[index:index + max(map(len, longest), default=1)])
        phrase = next((item for item in longest if rest.startswith(item)), None)
        if phrase:
            # 1 文字 1 トークンとは限らないので、文字数ぶんのトークンを数えて取る
            take, length = 0, 0
            while length < len(phrase):
                length += len(chars[index + take][0])
                take += 1
        else:
            take = 1
            if re.fullmatch(r"[A-Za-z0-9'.]+", chars[index][0].lstrip("▁")):
                while (index + take < len(chars) and not chars[index + take][0].startswith("▁")
                       and re.fullmatch(r"[A-Za-z0-9'.]+", chars[index + take][0])):
                    take += 1
        group = chars[index:index + take]
        words.append({"text": "".join(text for text, _, _ in group).replace("▁", " "),
                      "start": group[0][1], "last": group[-1][1],
                      "probability": min(probability for _, _, probability in group)})
        index += take
    return words


def transcribe(audio, started_ms):
    """faster-whisper の道と同じ形 (区間と語) で返す。発言のまとめと除く句は transcribe.py が行う。"""
    os.environ["HF_HUB_OFFLINE"] = "1"
    os.environ["HF_HUB_DISABLE_TELEMETRY"] = "1"
    from faster_whisper.audio import decode_audio
    from faster_whisper.vad import VadOptions, get_speech_timestamps

    from host.render import DEICTIC, NOT_POINTING

    model_dir = local_model()
    began = time.perf_counter()
    model = Kanaria(model_dir)
    loaded = time.perf_counter()
    samples = decode_audio(audio, sampling_rate=RATE)
    chunks = get_speech_timestamps(samples, VadOptions(
        min_speech_duration_ms=250, min_silence_duration_ms=1000, speech_pad_ms=300,
        max_speech_duration_s=MAX_CHUNK_SECONDS))
    segments = []
    phrases = tuple(DEICTIC) + tuple(NOT_POINTING)
    for chunk in chunks:
        head_ms = chunk["start"] * 1000 // RATE
        tail_ms = chunk["end"] * 1000 // RATE
        words = group_words(model.decode(samples[chunk["start"]:chunk["end"]]), phrases)
        if not words:
            continue
        for word, after in zip(words, words[1:] + [None]):
            limit = after["start"] if after else tail_ms - head_ms
            word["end"] = max(word["last"], min(word["last"] + CHAR_MS, limit))
        segments.append({
            "start_ms": started_ms + head_ms + words[0]["start"],
            "end_ms": started_ms + head_ms + words[-1]["end"],
            "text": "".join(word["text"] for word in words),
            "words": [{"start_ms": started_ms + head_ms + word["start"], "end_ms": started_ms + head_ms + word["end"],
                       "text": word["text"], "probability": word["probability"]} for word in words],
        })
    finished = time.perf_counter()
    return {
        "engine": "kanaria", "model": REPO, "revision": REVISION, "snapshot": model_dir.parent.parent.name,
        "encoder": "encoder.q8.onnx", "device": "cpu", "language": "ja", "vad_filter": True,
        "word_timestamps": True, "onnxruntime_version": importlib.metadata.version("onnxruntime"),
        "duration_seconds": len(samples) / RATE,
        "after_vad_seconds": sum(chunk["end"] - chunk["start"] for chunk in chunks) / RATE,
        "load_seconds": round(loaded - began, 3), "transcribe_seconds": round(finished - loaded, 3),
        "segments": segments,
    }
