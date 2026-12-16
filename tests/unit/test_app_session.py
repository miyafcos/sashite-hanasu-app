"""デスクトップのアプリ (app/) から届く回の単体試験。音は WAV、画面は app: のアプリ名。"""
import base64
import json

from host import process_session

from tests.unit.test_host_v2 import STARTED, png, run_session, sandbox, target  # noqa: F401

APP_PAGE = {"url": "app:WINWORD.EXE", "title": "見本.docx - Word"}
APP_VIEW = {"width": 1920, "height": 1080, "dpr": 1, "scroll_x": 0, "scroll_y": 0}


def app_line(text, left, top, indent):
    return {"text": text, "rect": [left, top, 300, 20], "selector": "Word > ページ 1 のコンテンツ", "tag": "_WwG",
            "source": "", "indent": indent, "font_size": "12pt"}


def app_box(number, time_ms):
    shape = {"kind": "rect", "rect": [250, 400, 400, 120], "duration_ms": 700, "items": [],
             "lines": [app_line("1. 台割を決める", 270, 420, "字下げ 0pt・部品の情報"),
                       app_line("2. 原稿を集める", 278, 447, "字下げ 6pt・部品の情報"),
                       app_line("3. 校正を回す", 270, 474, "字下げ 0pt・部品の情報")]}
    return {"type": "point", "time_ms": time_ms, "number": number, "page": APP_PAGE, "target": target("", "", full=True),
            "point": [250, 400], "viewport": APP_VIEW, "via": "box", "shape": shape}


def wav_bytes(seconds=0.5):
    frames = b"\x00\x00" * int(16000 * seconds)
    header = (b"RIFF" + (0).to_bytes(4, "little") + b"WAVEfmt " + (16).to_bytes(4, "little")
              + (1).to_bytes(2, "little") + (1).to_bytes(2, "little") + (16000).to_bytes(4, "little")
              + (32000).to_bytes(4, "little") + (2).to_bytes(2, "little") + (16).to_bytes(2, "little")
              + b"data" + (0).to_bytes(4, "little"))
    return header + frames


def app_messages():
    return [
        {"type": "start", "started_ms": STARTED, "page": APP_PAGE, "viewport": APP_VIEW, "guarded": False, "audio": "wav"},
        {"type": "audio", "index": 0, "data": base64.b64encode(wav_bytes()).decode("ascii")},
        {"type": "event", "event": {"type": "navigation", "time_ms": STARTED + 10, "page": APP_PAGE, "heading": ""}},
        {"type": "event", "event": app_box(1, STARTED + 2_000)},
        {"type": "shot", "number": 1, "index": 0, "final": True,
         "data": base64.b64encode(png(1920, 1080, (250, 400, 650, 520))).decode("ascii"), "capture_ms": STARTED + 2_100},
        {"type": "stop", "ended_ms": STARTED + 5_000, "reason": "manual"},
    ]


def test_wav_session_is_saved_as_audio_wav(sandbox):  # noqa: F811
    folder, config = sandbox
    answers = run_session(config, app_messages())
    assert all(answer["ok"] for answer in answers), answers
    saved = folder / "sessions" / answers[0]["id"]
    audio = (saved / "audio.wav").read_bytes()
    assert audio.startswith(b"RIFF") and not (saved / "audio.webm").exists()
    # アプリは長さ 0 の頭で送る。受け手が届いた分に合わせて書き直す。
    assert int.from_bytes(audio[4:8], "little") == len(audio) - 8
    assert int.from_bytes(audio[40:44], "little") == len(audio) - 44
    meta = json.loads((saved / "session.json").read_text(encoding="utf-8"))
    assert meta["audio_format"] == "wav" and meta["page"]["url"] == "app:WINWORD.EXE"


def test_extension_sessions_keep_webm_and_odd_formats_are_refused(sandbox):  # noqa: F811
    folder, config = sandbox
    start = {"type": "start", "started_ms": STARTED, "page": APP_PAGE, "viewport": APP_VIEW, "guarded": False}
    answers = run_session(config, [start, {"type": "stop", "ended_ms": STARTED + 1, "reason": "manual"}])
    saved = folder / "sessions" / answers[0]["id"]
    assert (saved / "audio.webm").exists() and "audio_format" not in json.loads((saved / "session.json").read_text(encoding="utf-8"))
    refused = run_session(config, [{**start, "audio": "mp3"}])
    assert refused[0]["ok"] is False


def test_app_session_is_processed_from_the_wav_with_app_wording(sandbox, monkeypatch):  # noqa: F811
    folder, config = sandbox
    answers = run_session(config, app_messages())
    saved = folder / "sessions" / answers[0]["id"]
    heard = []

    def fake(stream, started_ms, _navigation, **_options):
        heard.append(stream.read(4))
        word = {"text": "ここ", "start_ms": started_ms + 2_000, "end_ms": started_ms + 2_300, "probability": 0.9}
        return {"segments": [{"start_ms": started_ms + 2_000, "end_ms": started_ms + 2_500, "text": "ここずれてる",
                              "words": [word]}], "language": "ja", "model": "fake", "device": "cpu",
                "hotword_candidates": [], "excluded": []}

    import host.transcribe
    monkeypatch.setattr(host.transcribe, "transcribe", fake)
    process_session.process(saved)
    assert heard == [b"RIFF"]
    text = (saved / "指摘.md").read_text(encoding="utf-8")
    assert "(アプリ `WINWORD.EXE`)" in text and "app:WINWORD.EXE" not in text
    assert "画面の左からの位置 (px" in text and "字下げ・読み方" in text
    assert "| 2 | 278 (+8) | 2. 原稿を集める |" in text
    assert "字下げ 6pt・部品の情報" in text

