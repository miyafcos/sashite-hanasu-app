import importlib.metadata
import os
import re
import time
import unicodedata
from pathlib import Path

HERE = Path(__file__).resolve().parent
MODEL_NAME = "mobiuslabsgmbh/faster-whisper-large-v3-turbo"
SILENCE_BREAK_MS = 900
USE_HOTWORDS = False
ENGINES = ("kanaria", "whisper")
DEFAULT_ENGINE = "kanaria"


def spelling(text):
    return "".join(ch for ch in unicodedata.normalize("NFKC", text).casefold()
                   if not ch.isspace() and not unicodedata.category(ch).startswith("P"))


def excluded_phrases():
    return [line.strip() for line in (HERE / "hallucination_phrases.txt").read_text(encoding="utf-8").splitlines()
            if line.strip()]


def text_hits(unit, phrase, normalize=lambda value: value):
    text = normalize(unit["text"])
    search = normalize(phrase)
    if not search:
        return
    ranges = []
    position = 0
    words = unit.get("words", [])
    for word in words:
        end = position + len(normalize(word["text"]))
        ranges.append((position, end, word))
        position = end
    if text != "".join(normalize(word["text"]) for word in words):
        ranges = []
    offset = 0
    while (start := text.find(search, offset)) >= 0:
        end = start + len(search)
        found = [word for left, right, word in ranges if start < right and left < end]
        timed = bool(found) and all(isinstance(word.get(key), int) for word in found for key in ("start_ms", "end_ms"))
        times = {"start_ms": found[0]["start_ms"], "end_ms": found[-1]["end_ms"]} if timed else {
            key: unit[key] for key in ("start_ms", "end_ms") if key in unit}
        yield {"phrase": phrase, "index": start, "word_timing": timed, **times}
        offset = end


def filter_phrases(units, phrases):
    kept, removed = [], []
    normalized = {spelling(phrase): phrase for phrase in phrases if spelling(phrase)}
    tokens = [spelling(unit["text"]) for unit in units]
    cursor = 0
    while cursor < len(units):
        matched = None
        joined = ""
        for index in range(cursor, len(units)):
            if index > cursor and units[index].get("start_ms", 0) - units[index - 1].get("end_ms", 0) > 2_000:
                break
            if not tokens[index]:
                break
            joined += tokens[index]
            if joined in normalized:
                matched = index, normalized[joined]
            if not any(token.startswith(joined) and token != joined for token in normalized):
                break
        if matched:
            index, phrase = matched
            removed.extend({**unit, "matched_phrases": [phrase]} for unit in units[cursor:index + 1])
            cursor = index + 1
        else:
            unit = units[cursor]
            hits = [hit for phrase in normalized.values() for hit in text_hits(unit, phrase, spelling)]
            kept.append({**unit, "phrase_candidates": hits} if hits else unit)
            cursor += 1
    return kept, removed


def homophones():
    rows = (HERE / "homophones.txt").read_text(encoding="utf-8").splitlines()
    return [(before.strip(), after.strip()) for row in rows if row.strip() and not row.startswith("#")
            for before, after in [row.split("→", 1)] if before.strip() and after.strip()]


def utterances(segments, navigation_ms):
    """句点・無音・画面移動で区切り、聞き取った表記を保つ。"""
    units = []
    pending = []
    cuts = sorted(navigation_ms)
    cursor = 0

    def flush():
        if pending:
            units.append({
                "start_ms": pending[0]["start_ms"], "end_ms": pending[-1]["end_ms"],
                "text": "".join(word["text"] for word in pending), "words": list(pending),
            })
            pending.clear()

    for segment in segments:
        if not segment["words"]:
            flush()
            units.append(segment)
            continue
        for word in segment["words"]:
            crossed = False
            while cursor < len(cuts) and cuts[cursor] <= word["start_ms"]:
                crossed |= bool(pending and cuts[cursor] > pending[-1]["start_ms"])
                cursor += 1
            if pending and (crossed or word["start_ms"] - pending[-1]["end_ms"] >= SILENCE_BREAK_MS):
                flush()
            pending.append(word)
            if word["text"].rstrip().endswith(("。", "！", "？", "!", "?")):
                flush()
    flush()
    return units


def local_model():
    cache = Path.home() / ".cache" / "huggingface" / "hub" / ("models--" + MODEL_NAME.replace("/", "--"))
    ref = (cache / "refs" / "main").read_text(encoding="utf-8").strip()
    if not re.fullmatch(r"[0-9a-f]{40}", ref):
        raise ValueError("手元のモデルの版が読み取れません。")
    model = cache / "snapshots" / ref
    for name in ("model.bin", "config.json", "tokenizer.json"):
        if not (model / name).is_file():
            raise FileNotFoundError(f"手元のモデルに {name} がありません。")
    return model


def transcribe(audio, started_ms, navigation_ms=(), *, hotwords=None, engine=None):
    """engine は "kanaria" (CPU・日本語専用・既定) か "whisper" (GPU の faster-whisper large-v3-turbo)。"""
    engine = engine or DEFAULT_ENGINE
    if engine not in ENGINES:
        raise ValueError(f"書き起こしの方式 {engine!r} は使えません。{' か '.join(ENGINES)} にしてください。")
    if engine == "kanaria":
        from host.asr_kanaria import transcribe as kanaria

        result = kanaria(audio, started_ms)
        kept, removed = filter_phrases(utterances(result["segments"], navigation_ms), excluded_phrases())
        return {**result, "segments": kept, "excluded": removed}
    return transcribe_whisper(audio, started_ms, navigation_ms, hotwords=hotwords)


def transcribe_whisper(audio, started_ms, navigation_ms=(), *, hotwords=None):
    os.environ["HF_HUB_OFFLINE"] = "1"
    os.environ["HF_HUB_DISABLE_TELEMETRY"] = "1"
    from faster_whisper import WhisperModel

    model_path = local_model()
    began = time.perf_counter()
    model = WhisperModel(str(model_path), device="cuda", compute_type="float16", local_files_only=True)
    loaded = time.perf_counter()
    prompt = (HERE / "vocab_ja.txt").read_text(encoding="utf-8").strip()
    enabled = USE_HOTWORDS if hotwords is None else hotwords
    options = {"hotwords": " ".join(prompt.split())} if enabled else {}
    source = str(audio) if isinstance(audio, Path) else audio
    segments, info = model.transcribe(source, language="ja", initial_prompt=prompt,
                                      word_timestamps=True, vad_filter=True, **options)

    def epoch(seconds):
        return started_ms + round(seconds * 1000)

    captured = []
    for segment in segments:
        captured.append({
            "start_ms": epoch(segment.start), "end_ms": epoch(segment.end), "text": segment.text,
            "words": [
                {"start_ms": epoch(word.start), "end_ms": epoch(word.end),
                 "text": word.word, "probability": word.probability}
                for word in (segment.words or [])],
        })
    finished = time.perf_counter()
    kept, removed = filter_phrases(utterances(captured, navigation_ms), excluded_phrases())
    return {
        "engine": "whisper", "model": MODEL_NAME, "snapshot": model_path.name, "device": "cuda", "compute_type": "float16",
        "language": "ja", "vad_filter": True, "word_timestamps": True, "hotwords": enabled,
        "faster_whisper_version": importlib.metadata.version("faster-whisper"),
        "duration_seconds": info.duration, "after_vad_seconds": info.duration_after_vad,
        "load_seconds": round(loaded - began, 3), "transcribe_seconds": round(finished - loaded, 3),
        "segments": kept, "excluded": removed,
    }
