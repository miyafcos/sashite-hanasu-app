"""受け手 (第 2 版) の単体試験。Chrome と GPU を使わずに、保存・一覧・出力までを確かめる。"""
import base64
import io
import json
import shutil
import struct
from pathlib import Path
from uuid import uuid4

import pytest
from PIL import Image, ImageDraw

from host import catalog, host, process_session
from host import protocol as p

ROOT = Path(__file__).resolve().parents[2]
STARTED = 1_796_900_000_000


@pytest.fixture()
def sandbox(monkeypatch):
    folder = ROOT / "test-output" / f"unit_{uuid4().hex[:10]}"
    folder.mkdir(parents=True)
    config = folder / "host_config.json"
    p.save_json(config, {"output_root": "sessions", "auto_process": False})
    monkeypatch.setenv("SASHITE_HOST_CONFIG", str(config))
    yield folder, config
    shutil.rmtree(folder, ignore_errors=True)


def frames(*messages):
    stream = io.BytesIO()
    for message in messages:
        p.write_frame(stream, message)
    stream.seek(0)
    return stream


def replies(raw):
    raw.seek(0)
    out = []
    while True:
        header = raw.read(4)
        if not header:
            return out
        size, = struct.unpack("<I", header)
        out.append(json.loads(raw.read(size).decode("utf-8")))


def png(width=1000, height=700, box=(100, 100, 300, 160)):
    image = Image.new("RGB", (width, height), "white")
    ImageDraw.Draw(image).rectangle(box, outline="red", width=3)
    buffer = io.BytesIO()
    image.save(buffer, format="PNG")
    return buffer.getvalue()


PAGE = {"url": "file:///C:/Users/example/report.html", "title": "報告のページ"}
VIEW = {"width": 1000, "height": 700, "dpr": 1, "scroll_x": 0, "scroll_y": 0}


def target(text="保存", role="button", rect=(100, 100, 200, 60), full=True):
    value = {"text": text, "role": role, "tag": "button", "selector": "main > button.save",
             "rect": list(rect), "source": "", "heading": "まとめ"}
    if full:
        value.update(style={"fontSize": "14px", "fontWeight": "600", "color": "rgb(0, 0, 0)",
                            "backgroundColor": "rgb(255, 255, 255)", "padding": "4px 8px", "margin": "0px",
                            "borderRadius": "4px", "lineHeight": "20px"},
                     html='<button class="save">', label="")
    return value


def point(number, time_ms, **extra):
    return {"type": "point", "time_ms": time_ms, "number": number, "page": PAGE, "target": target(**extra),
            "point": [150, 130], "viewport": VIEW, "via": "click"}


def recording_messages(shot=True):
    data = base64.b64encode(png()).decode("ascii")
    messages = [
        {"type": "start", "started_ms": STARTED, "page": PAGE, "viewport": VIEW, "guarded": False},
        {"type": "event", "event": {"type": "navigation", "time_ms": STARTED + 10, "page": PAGE, "heading": "まとめ"}},
        {"type": "audio", "index": 0, "data": base64.b64encode(b"webm-bytes").decode("ascii")},
        {"type": "event", "event": {"type": "hover", "time_ms": STARTED + 1_000, "page": PAGE,
                                    "target": target("見出し", "heading", full=False), "point": [40, 40]}},
        {"type": "event", "event": point(1, STARTED + 5_000)},
        {"type": "event", "event": point(2, STARTED + 9_000, text="表", role="table")},
        {"type": "event", "event": {"type": "undo", "time_ms": STARTED + 9_500, "number": 2}},
        {"type": "event", "event": point(3, STARTED + 12_000, text="余白", role="")},
    ]
    if shot:
        messages.append({"type": "shot", "number": 1, "index": 0, "final": True, "data": data,
                         "capture_ms": STARTED + 5_100})
    messages.append({"type": "shot_error", "number": 3, "detail": "タブが裏にありました。"})
    messages.append({"type": "stop", "ended_ms": STARTED + 20_000, "reason": "manual"})
    return messages


def run_session(config, messages):
    out = io.BytesIO()
    host.serve(frames(*messages), out, config)
    return replies(out)


def test_protocol_rejects_unknown_fields_and_via():
    good = point(1, STARTED)
    p.event(good)
    with pytest.raises(p.Invalid):
        p.event({**good, "extra": 1})
    with pytest.raises(p.Invalid):
        p.event({**good, "via": "dwell"})
    with pytest.raises(p.Invalid):
        p.event({**good, "target": {**good["target"], "text": "x" * 1001}})


def test_session_saves_points_shots_and_lists(sandbox):
    folder, config = sandbox
    answers = run_session(config, recording_messages())
    assert all(answer["ok"] for answer in answers), answers
    session_id = answers[0]["id"]
    saved = folder / "sessions" / session_id
    assert answers[-1]["status"] == "captured" and answers[-1]["folder"] == str(saved)
    meta = json.loads((saved / "session.json").read_text(encoding="utf-8"))
    assert meta["version"] == 2 and meta["points"] == 2 and meta["photos_saved"] == 1 and meta["photo_errors"] == 1
    assert (saved / "shots" / "01.png").read_bytes()[:8] == b"\x89PNG\r\n\x1a\n"
    assert (saved / "audio.webm").read_bytes() == b"webm-bytes"

    listing = run_session(config, [{"type": "list"}])[0]
    assert listing["ok"] and listing["sessions"][0]["id"] == session_id
    assert listing["sessions"][0]["points"] == 2
    waited = run_session(config, [{"type": "wait", "id": session_id, "timeout_s": 0}])[0]
    assert waited["session"]["status"] == "captured"
    assert run_session(config, [{"type": "ping"}])[0]["version"] == 2


def test_point_numbers_must_increase_and_undo_only_last(sandbox):
    _, config = sandbox
    start = {"type": "start", "started_ms": STARTED, "page": PAGE, "viewport": VIEW, "guarded": True}
    answers = run_session(config, [
        start,
        {"type": "event", "event": point(2, STARTED + 1)},
        {"type": "event", "event": point(2, STARTED + 2)},
        {"type": "event", "event": point(5, STARTED + 3)},
        {"type": "event", "event": {"type": "undo", "time_ms": STARTED + 4, "number": 2}},
        {"type": "stop", "ended_ms": STARTED + 5, "reason": "manual"},
    ])
    assert [answer["ok"] for answer in answers] == [True, True, False, True, False, True]


def test_interrupted_session_is_marked(sandbox):
    folder, config = sandbox
    messages = recording_messages()[:-1]
    answers = run_session(config, messages)
    meta = json.loads((folder / "sessions" / answers[0]["id"] / "session.json").read_text(encoding="utf-8"))
    assert meta["status"] == "interrupted" and meta["end_reason"] == "connection_closed"


def test_failed_close_is_saved_as_interrupted(sandbox, monkeypatch):
    folder, config = sandbox
    real_save = p.save_json
    failed = []

    def flaky_save(path, obj):
        # 締め (captured) の保存を 1 回だけ失敗させる。
        if path.name == "session.json" and obj.get("status") == "captured" and not failed:
            failed.append(True)
            raise OSError("disk full")
        return real_save(path, obj)

    monkeypatch.setattr(p, "save_json", flaky_save)
    answers = run_session(config, recording_messages())
    assert answers[-1]["ok"] is False and failed
    meta = json.loads((folder / "sessions" / answers[0]["id"] / "session.json").read_text(encoding="utf-8"))
    assert meta["status"] in ("interrupted", "needs_recovery") and meta["end_reason"] == "connection_closed"


def fake_transcript(_stream, started_ms, _navigation, **_options):
    def word(text, start, end):
        return {"text": text, "start_ms": started_ms + start, "end_ms": started_ms + end, "probability": 0.9}

    first = [word("ここ", 4_800, 5_100), word("の", 5_100, 5_200), word("ボタン", 5_200, 5_600),
             word("小さい", 5_600, 6_000)]
    second = [word("これ", 1_100, 1_300), word("は", 1_300, 1_400), word("最低", 1_400, 1_800)]
    return {"segments": [
        {"start_ms": started_ms + 1_100, "end_ms": started_ms + 1_800, "text": "これは最低", "words": second},
        {"start_ms": started_ms + 4_800, "end_ms": started_ms + 6_000, "text": "ここのボタン小さい", "words": first},
    ], "excluded": []}


def test_process_writes_markdown_review_and_zoom(sandbox, monkeypatch):
    folder, config = sandbox
    answers = run_session(config, recording_messages())
    saved = folder / "sessions" / answers[0]["id"]
    import host.transcribe
    monkeypatch.setattr(host.transcribe, "transcribe", fake_transcript)
    process_session.process(saved)
    meta = json.loads((saved / "session.json").read_text(encoding="utf-8"))
    assert meta["status"] == "complete_with_gaps"  # ③ の写真がないため
    assert meta["md"] == str(saved / "指摘.md") and meta["first_text"] == "これは最低"
    text = (saved / "指摘.md").read_text(encoding="utf-8")
    assert "指した 2 件" in text
    assert "ここ〔→①〕" in text
    assert "これ〔カーソル: 「見出し」見出し〕" in text
    assert str(saved / "shots" / "01.png") in text
    assert "「最低」→「裁定」" in text
    assert "③ の写真: タブが裏にありました。" in text
    assert "②" not in text.split("## 指した部品")[1]
    zoom = saved / "shots" / "01_zoom.png"
    with Image.open(zoom) as image:
        assert image.size == (380, 240)
    review = (saved / "見返し.html").read_text(encoding="utf-8")
    assert "shots/01.png" in review and "AI に渡すパスをコピー" in review
    summary = catalog.summary(saved)
    assert summary["md"] == str(saved / "指摘.md") and summary["review"]


def test_process_keeps_points_when_transcription_fails(sandbox, monkeypatch):
    folder, config = sandbox
    answers = run_session(config, recording_messages())
    saved = folder / "sessions" / answers[0]["id"]
    import host.transcribe

    def broken(*_args, **_options):
        raise RuntimeError("CUDA out of memory")

    monkeypatch.setattr(host.transcribe, "transcribe", broken)
    process_session.process(saved)
    meta = json.loads((saved / "session.json").read_text(encoding="utf-8"))
    assert meta["status"] == "complete_with_gaps" and "CUDA" in meta["transcribe_error"]
    text = (saved / "指摘.md").read_text(encoding="utf-8")
    assert "書き起こしに失敗しました" in text and "①" in text


def test_screen_changes_skip_first_and_repeated_screens():
    def nav(time_ms, heading):
        return {"type": "navigation", "time_ms": time_ms, "page": PAGE, "heading": heading}

    rows = [nav(10, "まとめ"), point(1, 50), nav(100, "まとめ"), nav(200, "表"), nav(300, "表"), nav(400, "まとめ")]
    assert process_session.screen_changes(rows) == [200, 400]


def test_speech_windows_do_not_overlap():
    from host.render import Record

    rows = [point(1, STARTED + 1_000), point(2, STARTED + 4_000), point(3, STARTED + 40_000)]
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, rows, {"segments": []}, {})
    spans = [span for _, span in record.windows()]
    assert spans[0] == (STARTED - 2_000, STARTED + 3_000)
    assert spans[1] == (STARTED + 3_000, STARTED + 37_000)
    assert spans[2] == (STARTED + 37_000, STARTED + 52_000)


def words_of(tokens, start_ms, step_ms=300):
    return [{"text": token, "start_ms": start_ms + index * step_ms, "end_ms": start_ms + (index + 1) * step_ms}
            for index, token in enumerate(tokens)]


def test_speech_is_split_by_sentence_not_mid_word():
    from host.render import Record

    # ② を指した 1 秒前から話し始めた文が、時間の区切りで「このボ / タン」と割れないこと。
    first = words_of(["ここの", "段落", "は", "薄い。"], STARTED + 0)
    second = words_of(["この", "ボ", "タン", "は", "小さすぎます。"], STARTED + 1_900)
    segment = {"text": "".join(word["text"] for word in first + second), "start_ms": STARTED,
               "end_ms": second[-1]["end_ms"], "words": first + second}
    rows = [point(1, STARTED + 200), point(2, STARTED + 3_200), point(3, STARTED + 6_000)]
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, rows, {"segments": [segment]}, {})
    speech = record.speech_by_point()
    assert speech[1] == "ここの〔→①〕段落は薄い。"
    assert speech[2] == "この〔→②〕ボタンは小さすぎます。"
    assert speech[3] == ""


def test_source_place_finds_line_in_local_html(tmp_path):
    from host.render import source_place, source_text

    page = tmp_path / "報告.html"
    page.write_text("<!doctype html>\n<main>\n<p id=\"lead\">はじめの段落です</p>\n<td>台割</td>\n</main>\n",
                    encoding="utf-8")
    url = page.as_uri()
    assert source_place(url, {"selector": "#lead", "text": ""})["line"] == 3
    by_text = source_place(url, {"selector": "main > p", "text": "はじめの段落です"})
    assert by_text["line"] == 3 and by_text["how"] == "text"
    assert source_place(url, {"selector": "td", "text": "台割"})["line"] == 4
    assert "見つかりませんでした" in source_text(source_place(url, {"selector": "td", "text": "無い文字の部品"}))
    assert source_place("https://example.com/a.html", {"selector": "#lead"}) is None


def test_zoom_box_uses_point_for_huge_targets():
    huge = point(1, STARTED, rect=(0, 0, 1000, 700))
    assert process_session.zoom_box(huge, (2000, 1400)) == [0, 0, 940, 660]
    small = point(1, STARTED, rect=(100, 100, 50, 20))
    assert process_session.zoom_box(small, (1000, 700)) == [0, 0, 315, 230]


# ---------- 12/10 の磨き込みで足した物 ----------

def test_point_may_carry_row_context_but_nothing_else():
    good = point(1, STARTED)
    p.event({**good, "target": {**good["target"], "context": "4 月号 台割 編集"}})
    with pytest.raises(p.Invalid):
        p.event({**good, "target": {**good["target"], "context": "x", "extra": 1}})
    with pytest.raises(p.Invalid):
        p.event({**good, "target": {**good["target"], "context": "x" * 501}})


def test_not_pointing_words_are_not_annotated():
    from host.render import Record

    words = [{"text": token, "start_ms": STARTED + 400 * index, "end_ms": STARTED + 400 * (index + 1)}
             for index, token in enumerate(["これから", "説明", "します。", "この", "ボタン", "です。"])]
    segment = {"text": "", "start_ms": STARTED, "end_ms": words[-1]["end_ms"], "words": words}
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, [point(1, STARTED + 1_300)],
                    {"segments": [segment]}, {})
    text, _ = record.annotate(segment)
    assert text == "これから説明します。この〔→①〕ボタンです。"


def test_sentence_pointing_elsewhere_is_not_given_to_last_click():
    from host.render import Record

    tokens = ["この", "セル", "は", "狭い", "です。", "ここの", "段落", "は", "薄い", "です。"]
    times = [1_000, 1_300, 1_600, 1_900, 2_200, 9_000, 9_300, 9_600, 9_900, 10_200]
    words = [{"text": token, "start_ms": STARTED + time, "end_ms": STARTED + time + 300}
             for token, time in zip(tokens, times)]
    segment = {"text": "", "start_ms": STARTED + 1_000, "end_ms": STARTED + 10_500, "words": words}
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, [point(1, STARTED + 900)],
                    {"segments": [segment]}, {})
    speech = record.speech_by_point()
    assert speech[1] == "この〔→①〕セルは狭いです。"


def test_undone_photo_is_removed_when_processing(sandbox, monkeypatch):
    folder, config = sandbox
    answers = run_session(config, recording_messages())
    saved = folder / "sessions" / answers[0]["id"]
    (saved / "shots" / "02.png").write_bytes(png())   # 取り消した ② の写真が残っていた場合
    import host.transcribe
    monkeypatch.setattr(host.transcribe, "transcribe", fake_transcript)
    process_session.process(saved)
    assert not (saved / "shots" / "02.png").exists()
    assert (saved / "shots" / "01.png").exists() and (saved / "shots" / "01_zoom.png").exists()


def test_list_survives_a_broken_session(sandbox):
    folder, config = sandbox
    answers = run_session(config, recording_messages())
    broken = folder / "sessions" / "20990101-000000_0123456789ab"
    broken.mkdir()
    (broken / "session.json").write_text("[]", encoding="utf-8")
    listing = run_session(config, [{"type": "list"}])[0]
    assert listing["ok"]
    by_id = {row["id"]: row for row in listing["sessions"]}
    assert by_id[broken.name]["status"] == "unreadable"
    assert by_id[answers[0]["id"]]["status"] == "captured"


def test_locate_and_reprocess_by_id(sandbox, monkeypatch):
    import os
    import time as clock

    folder, config = sandbox
    answers = run_session(config, recording_messages())
    session_id = answers[0]["id"]
    saved = folder / "sessions" / session_id
    import host.transcribe as transcribe_module
    monkeypatch.setattr(transcribe_module, "transcribe", fake_transcript)
    process_session.process(saved)

    located = run_session(config, [{"type": "locate", "id": session_id, "what": "review"}])[0]
    assert located["ok"] and located["path"] == str(saved / "見返し.html")
    assert not run_session(config, [{"type": "locate", "id": session_id, "what": "audio"}])[0]["ok"]
    (saved / "見返し.html").unlink()
    missing = run_session(config, [{"type": "locate", "id": session_id, "what": "review"}])[0]
    assert not missing["ok"] and "まだできていません" in missing["error"]
    process_session.process(saved)
    assert not run_session(config, [{"type": "locate", "id": "../x", "what": "md"}])[0]["ok"]

    started = []
    monkeypatch.setattr(host, "start_processor", lambda directory: started.append(directory) or 4321)
    redo = run_session(config, [{"type": "reprocess", "id": session_id}])[0]
    assert redo["ok"] and redo["pid"] == 4321 and started == [saved]

    # 書き起こし中 (状態が新しい) の回は作り直さない。古いまま排他も空いていれば「止まった」とみて作り直せる。
    meta_path = saved / "session.json"
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    p.save_json(meta_path, {**meta, "status": "processing"})
    assert catalog.summary(saved)["stalled"] is False
    assert not run_session(config, [{"type": "reprocess", "id": session_id}])[0]["ok"]
    old = clock.time() - 600
    os.utime(meta_path, (old, old))
    assert catalog.summary(saved)["stalled"] is True
    assert run_session(config, [{"type": "reprocess", "id": session_id}])[0]["ok"]


def test_transcription_waits_for_its_turn(sandbox):
    import threading

    folder, _ = sandbox
    root = folder / "turns"
    root.mkdir()
    order, waits = [], []
    first_inside = threading.Event()
    release = threading.Event()

    def first():
        with process_session.transcribe_turn(root, waits.append):
            order.append("first")
            first_inside.set()
            release.wait(5)

    def second():
        with process_session.transcribe_turn(root, waits.append):
            order.append("second")

    one = threading.Thread(target=first)
    one.start()
    assert first_inside.wait(5)
    two = threading.Thread(target=second)
    two.start()
    two.join(1.5)
    assert two.is_alive() and order == ["first"] and waits == [True]
    release.set()
    one.join(5)
    two.join(5)
    assert order == ["first", "second"] and waits == [True, False]


def test_bad_output_root_is_reported_as_config_problem(sandbox):
    folder, config = sandbox
    blocker = folder / "blocked"
    blocker.write_text("ファイルで塞ぐ", encoding="utf-8")
    p.save_json(config, {"output_root": "blocked", "auto_process": False})
    for message in ({"type": "ping"}, {"type": "list"}):
        answer = run_session(config, [message])[0]
        assert not answer["ok"] and answer["code"] == "config", answer
        assert str(config) in answer["error"] and "output_root" in answer["error"]
    started = run_session(config, recording_messages()[:1])[0]
    assert not started["ok"] and started["code"] == "config"


def test_reprocess_marks_processing_before_returning_and_rejects_odd_requests(sandbox, monkeypatch):
    folder, config = sandbox
    answers = run_session(config, recording_messages())
    session_id = answers[0]["id"]
    saved = folder / "sessions" / session_id
    meta_path = saved / "session.json"
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    p.save_json(meta_path, {**meta, "status": "failed", "processing_error": "前の失敗", "transcribe_error": "x"})
    import os
    import time as clock
    old = clock.time() - 600
    os.utime(meta_path, (old, old))
    monkeypatch.setattr(host, "start_processor", lambda directory: 99)
    assert run_session(config, [{"type": "reprocess", "id": session_id}])[0]["ok"]
    after = json.loads(meta_path.read_text(encoding="utf-8"))
    # すぐ待ち始めても、前の「failed」を終わったと読まない。前の失敗の印も残さない。
    assert after["status"] == "processing" and "processing_error" not in after and "transcribe_error" not in after
    # 二度押し: 書き起こし中 (新しい) なので断る
    again = run_session(config, [{"type": "reprocess", "id": session_id}])[0]
    assert not again["ok"]
    odd = run_session(config, [{"type": "locate", "id": session_id, "what": ["md"]}])
    assert odd and not odd[0]["ok"]


# ---------- 12/10 の裁定で足した物 (名前とメモ・聞き違いの直し・ごみ箱・指すだけ) ----------

def processed_session(sandbox, monkeypatch):
    folder, config = sandbox
    answers = run_session(config, recording_messages())
    saved = folder / "sessions" / answers[0]["id"]
    import host.transcribe as transcribe_module
    monkeypatch.setattr(transcribe_module, "transcribe", fake_transcript)
    process_session.process(saved)
    return config, answers[0]["id"], saved


def test_label_is_saved_listed_and_validated(sandbox, monkeypatch):
    config, session_id, saved = processed_session(sandbox, monkeypatch)
    reply = run_session(config, [{"type": "label", "id": session_id, "name": " 台割の裁定 ", "memo": "4 月号"}])[0]
    assert reply["ok"] and reply["name"] == "台割の裁定"
    row = run_session(config, [{"type": "list"}])[0]["sessions"][0]
    assert row["name"] == "台割の裁定" and row["memo"] == "4 月号"
    assert not run_session(config, [{"type": "label", "id": session_id, "name": "a\nb", "memo": ""}])[0]["ok"]
    assert not run_session(config, [{"type": "label", "id": session_id, "name": "x" * 61, "memo": ""}])[0]["ok"]
    # 名前を付けても、書き起こし (session.json) には触らない
    assert json.loads((saved / "session.json").read_text(encoding="utf-8"))["status"] == "complete_with_gaps"


def test_fixes_rerender_outputs_without_transcribing(sandbox, monkeypatch):
    config, session_id, saved = processed_session(sandbox, monkeypatch)
    view = run_session(config, [{"type": "fixes_get", "id": session_id}])[0]
    assert view["ok"] and "最低" in view["text"] and ["最低", "裁定"] in view["candidates"]

    import host.transcribe as transcribe_module

    def must_not_run(*_args):
        raise AssertionError("直しでは書き起こしをしない")

    monkeypatch.setattr(transcribe_module, "transcribe", must_not_run)
    reply = run_session(config, [{"type": "fixes_set", "id": session_id, "fixes": [["最低", "裁定"]]}])[0]
    assert reply["ok"] and reply["fixes"] == [["最低", "裁定"]]
    text = (saved / "指摘.md").read_text(encoding="utf-8")
    # 「これ」の直後にはカーソルの注記が入るので、続きの部分で確かめる
    assert "〕は裁定" in text and "は最低" not in text and "「最低」→「裁定」" not in text
    assert "最低" in (saved / "transcript.json").read_text(encoding="utf-8")   # 書き起こしの原本は残す
    meta = json.loads((saved / "session.json").read_text(encoding="utf-8"))
    assert meta["first_text"] == "これは裁定" and "裁定" in meta["search_text"]
    # 注記の中 (〔カーソル: 「見出し」見出し〕) は書き換えない
    run_session(config, [{"type": "fixes_set", "id": session_id, "fixes": [["見出し", "ミダシ"], ["最低", "裁定"]]}])
    assert "〔カーソル: 「見出し」見出し〕" in (saved / "指摘.md").read_text(encoding="utf-8")
    for bad in ([["", "x"]], [["a〔", "b"]], [["a", "b"]] * 0 + [[1, 2]], "最低", [["a", "b"]] * 51):
        assert not run_session(config, [{"type": "fixes_set", "id": session_id, "fixes": bad}])[0]["ok"], bad


def test_trash_refuses_busy_session_and_moves_settled_one(sandbox, monkeypatch):
    from host import manage

    config, session_id, saved = processed_session(sandbox, monkeypatch)
    moved = []

    def fake_recycle(path):   # 試験では本物のごみ箱へ入れない
        moved.append(path)
        path.rename(path.with_name("_recycled_" + path.name))

    monkeypatch.setattr(manage, "recycle", fake_recycle)
    meta_path = saved / "session.json"
    meta = json.loads(meta_path.read_text(encoding="utf-8"))
    p.save_json(meta_path, {**meta, "status": "processing"})
    assert not run_session(config, [{"type": "trash", "id": session_id}])[0]["ok"] and not moved
    # 失敗した回には直しを残さない
    p.save_json(meta_path, {**meta, "status": "failed"})
    assert not run_session(config, [{"type": "fixes_set", "id": session_id, "fixes": [["最低", "裁定"]]}])[0]["ok"]
    assert not (saved / "fixes.json").exists()
    p.save_json(meta_path, meta)
    reply = run_session(config, [{"type": "trash", "id": session_id}])[0]
    assert reply["ok"] and moved == [saved] and not saved.exists()
    assert not run_session(config, [{"type": "trash", "id": "../sessions"}])[0]["ok"]


def test_reprocess_start_failure_does_not_leave_processing(sandbox, monkeypatch):
    config, session_id, saved = processed_session(sandbox, monkeypatch)

    def broken(_directory):
        raise OSError("起動できません")

    monkeypatch.setattr(host, "start_processor", broken)
    assert not run_session(config, [{"type": "reprocess", "id": session_id}])[0]["ok"]
    meta = json.loads((saved / "session.json").read_text(encoding="utf-8"))
    assert meta["status"] == "failed" and "起動できません" in meta["processing_error"]


def test_point_only_click_is_accepted_and_labelled(sandbox, monkeypatch):
    folder, config = sandbox
    messages = recording_messages()
    for message in messages:
        if message.get("type") == "event" and message["event"]["type"] == "point" and message["event"]["number"] == 1:
            message["event"]["via"] = "point"
    answers = run_session(config, messages)
    saved = folder / "sessions" / answers[0]["id"]
    import host.transcribe as transcribe_module
    monkeypatch.setattr(transcribe_module, "transcribe", fake_transcript)
    process_session.process(saved)
    assert "**① 00:05 指した**" in (saved / "指摘.md").read_text(encoding="utf-8")
