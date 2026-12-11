"""囲む・なぞる (12/10 に足した指し方) の単体試験。形の確かめ・指摘.md の表・「ここ」の結び・拡大の範囲。"""
import base64
import json
from pathlib import Path

import pytest

from host import process_session
from host import protocol as p
from host.render import Record, markdown, review_html

from tests.unit.test_host_v2 import PAGE, STARTED, VIEW, png, run_session, sandbox, target, words_of  # noqa: F401


def line(text, left, top, indent="p (外 24px) < div.doc", selector="div.doc > p:nth-of-type(1)"):
    return {"text": text, "rect": [left, top, 300, 20], "selector": selector, "tag": "p", "source": "",
            "indent": indent, "font_size": "16px"}


def box_point(number, time_ms, lines=None, rect=(80, 90, 420, 80), page=PAGE, duration_ms=600):
    shape = {"kind": "rect", "rect": list(rect), "duration_ms": duration_ms,
             "lines": lines if lines is not None else [line("1. はじめに", 104, 100), line("2. 目的", 128, 130)],
             "items": []}
    return {"type": "point", "time_ms": time_ms, "number": number, "page": page, "target": target("", "", full=True),
            "point": list(rect[:2]), "viewport": VIEW, "via": "box", "shape": shape}


def trace_point(number, time_ms, duration_ms=3_000, traced=("言い回しが変",)):
    shape = {"kind": "stroke", "rect": [100, 200, 160, 4], "duration_ms": duration_ms,
             "lines": [line("ここの言い回しが変です", 96, 192)], "items": [],
             "points": [[100, 204], [180, 202], [260, 200]], "traced": list(traced)}
    return {"type": "point", "time_ms": time_ms, "number": number, "page": PAGE, "target": target("", "", full=True),
            "point": [100, 204], "viewport": VIEW, "via": "trace", "shape": shape}


def test_protocol_accepts_shapes_and_rejects_odd_ones():
    p.event(box_point(1, STARTED))
    p.event(trace_point(2, STARTED))
    good = box_point(1, STARTED)
    bad_cases = [
        {key: value for key, value in good.items() if key != "shape"},           # 囲みなのに形が無い
        {**good, "via": "click"},                                                # クリックに形が付いている
        {**good, "shape": {**good["shape"], "kind": "stroke"}},                  # 種類が食い違う
        {**good, "shape": {**good["shape"], "lines": [line("x", 0, 0)] * 81}},   # 行が多すぎる
        {**good, "shape": {**good["shape"], "lines": [{**line("x", 0, 0), "extra": 1}]}},
        {**good, "shape": {**good["shape"], "items": [{"tag": "img"}]}},
        {**good, "via": ["box"]},
    ]
    stroke = trace_point(2, STARTED)
    bad_cases += [
        {**stroke, "shape": {**stroke["shape"], "points": [[1, 1]]}},            # 点が 1 個
        {**stroke, "shape": {**stroke["shape"], "points": [[1, 1]] * 401}},
        {**stroke, "shape": {**stroke["shape"], "traced": ["x" * 301]}},
        {**stroke, "shape": {key: value for key, value in stroke["shape"].items() if key != "traced"}},
    ]
    for case in bad_cases:
        with pytest.raises(p.Invalid):
            p.event(case)


def test_host_stores_shape_events(sandbox):  # noqa: F811
    folder, config = sandbox
    data = base64.b64encode(png()).decode("ascii")
    answers = run_session(config, [
        {"type": "start", "started_ms": STARTED, "page": PAGE, "viewport": VIEW, "guarded": False},
        {"type": "event", "event": box_point(1, STARTED + 1_000)},
        {"type": "event", "event": trace_point(2, STARTED + 4_000)},
        {"type": "shot", "number": 1, "index": 0, "final": True, "data": data, "capture_ms": STARTED + 1_100},
        {"type": "stop", "ended_ms": STARTED + 9_000, "reason": "manual"},
    ])
    assert all(answer["ok"] for answer in answers), answers
    saved = folder / "sessions" / answers[0]["id"]
    rows = [json.loads(raw) for raw in (saved / "events.jsonl").read_text(encoding="utf-8").splitlines()]
    shapes = [row["shape"]["kind"] for row in rows if row["type"] == "point"]
    assert shapes == ["rect", "stroke"]
    meta = json.loads((saved / "session.json").read_text(encoding="utf-8"))
    assert meta["points"] == 2


def test_markdown_lists_lines_with_left_edges_and_source_lines(tmp_path):
    page_file = tmp_path / "資料.html"
    page_file.write_text("<!doctype html>\n<div class=\"doc\">\n<p>1. はじめに</p>\n<p>2. 目的</p>\n</div>\n",
                         encoding="utf-8")
    page = {"url": page_file.as_uri(), "title": "資料"}
    rows = [box_point(1, STARTED + 1_000, page=page), trace_point(2, STARTED + 5_000)]
    record = Record(tmp_path, {"started_ms": STARTED, "page": page}, rows, {"segments": []}, {})
    text = markdown(record)
    assert "囲んだ範囲 (2 行)「1. はじめに」から" in text
    assert "囲んだ**" in text and "なぞった**" in text
    assert "| 2 | 128 (+24) | 2. 目的 |" in text            # いちばん左の行との差
    assert "| 3 行目 |" in text and "| 4 行目 |" in text      # 元のファイルの行
    assert "p (外 24px) \\< div.doc" in text                 # 左の余白の内訳
    assert "線の上の文字: 「言い回しが変」" in text
    assert "横の線・長さ 160px" in text
    html = review_html(record)
    assert '<table class="lines">' in html and "128 (+24)" in html and "なぞった所「言い回しが変」" in html


def test_word_said_while_drawing_links_to_the_shape():
    # 3 秒かけてなぞりながら「ここ」と言った (なぞり始めから 2.8 秒後)。クリックなら 2.5 秒の窓の外。
    words = words_of(["ここの", "言い回しが", "変です。"], STARTED + 2_800)
    segment = {"text": "ここの言い回しが変です。", "start_ms": STARTED + 2_800, "end_ms": STARTED + 3_700,
               "words": words}
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, [trace_point(1, STARTED, duration_ms=3_000)],
                    {"segments": [segment]}, {})
    assert record.speech_by_point()[1] == "ここの〔→①〕言い回しが変です。"


def test_two_boxes_in_one_sentence_are_both_linked():
    words = words_of(["ここと", "ここの", "インデントが", "揃って", "いません。"], STARTED + 1_200, step_ms=500)
    segment = {"text": "".join(word["text"] for word in words), "start_ms": STARTED + 1_200,
               "end_ms": words[-1]["end_ms"], "words": words}
    rows = [box_point(1, STARTED, duration_ms=800), box_point(2, STARTED + 1_500, duration_ms=700)]
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, rows, {"segments": [segment]}, {})
    speech = record.speech_by_point()
    assert "ここと〔→①〕ここの〔→②〕インデントが" in speech[1] and speech[1] == speech[2]


def test_zoom_box_follows_the_shape():
    small = box_point(1, STARTED, rect=(300, 300, 100, 40))
    left, top, right, bottom = process_session.zoom_box(small, (1000, 700))
    assert right - left >= 380 and left <= 300 and right >= 400
    huge = box_point(1, STARTED, rect=(0, 0, 990, 690))
    assert process_session.zoom_box(huge, (1000, 700)) is None


def test_deictic_words_not_listed_keep_nearest_link():
    # 「この表のここが」は並べた言い方ではないので、それぞれいちばん近い指摘へ結ぶ (順に割り当てない)。
    words = words_of(["この", "表の", "ここが", "狭い。"], STARTED + 1_600, step_ms=300)
    segment = {"text": "".join(word["text"] for word in words), "start_ms": STARTED + 1_600,
               "end_ms": words[-1]["end_ms"], "words": words}
    rows = [box_point(1, STARTED, duration_ms=500), box_point(2, STARTED + 1_500, duration_ms=1_000)]
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, rows, {"segments": [segment]}, {})
    assert record.sentences()[0]["text"] == "この〔→②〕表のここが狭い。"


def test_comma_restatement_is_not_a_list_but_repeated_word_is():
    # 「ここ、この見出しが大きい」は言い直し (並べていない)。前と同じく、どちらも近い方 (②) へ結ぶ。
    def said(texts, start):
        words = words_of(texts, start, step_ms=150)
        return {"text": "".join(word["text"] for word in words), "start_ms": start,
                "end_ms": words[-1]["end_ms"], "words": words}

    clicks = [{**box_point(1, STARTED), "via": "point"}, {**box_point(2, STARTED + 2_000), "via": "point"}]
    for click in clicks:
        click.pop("shape")
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, clicks,
                    {"segments": [said(["ここ", "、", "この", "見出しが", "大きい。"], STARTED + 2_300)]}, {})
    assert record.sentences()[0]["text"] == "ここ〔→②〕、この見出しが大きい。"
    # 「ここ、ここ」と同じ指示語を読点で並べたときは、2 か所へ順に結ぶ。
    record = Record(Path("."), {"started_ms": STARTED, "page": PAGE}, clicks,
                    {"segments": [said(["ここ", "、", "ここが", "揃って", "いない。"], STARTED + 1_200)]}, {})
    assert record.sentences()[0]["text"] == "ここ〔→①〕、ここが〔→②〕揃っていない。"


def test_late_shot_note_counts_from_release_for_shapes(tmp_path):
    rows = [box_point(1, STARTED + 1_000, duration_ms=2_500),
            {"type": "shot_saved", "number": 1, "file": "shots/01.png", "capture_ms": STARTED + 3_700, "index": 0}]
    (tmp_path / "shots").mkdir()
    (tmp_path / "shots" / "01.png").write_bytes(png())
    record = Record(tmp_path, {"started_ms": STARTED, "page": PAGE}, rows, {"segments": []}, {})
    assert record.shot_delay(rows[0]) == 0.2
    assert "秒後の画面" not in markdown(record)


def test_pdf_lines_use_millimetres_and_page(tmp_path):
    pdf = tmp_path / "資料.pdf"
    pdf.write_bytes(b"%PDF-1.4\n<p>1. \xe5\x8f\xb0\xe5\x89\xb2</p>\n")   # HTML として照らさないこと
    page = {"url": pdf.as_uri(), "title": "資料.pdf"}
    rows = [line("1. 台割を決める", 101, 120, indent="PDF 1 ページ・左から 25.4 mm・上から 30.0 mm",
                 selector="div.page > div.textLayer > span:nth-of-type(3)"),
            line("2. 原稿を集める", 109, 150, indent="PDF 1 ページ・左から 27.5 mm・上から 37.4 mm",
                 selector="div.page > div.textLayer > span:nth-of-type(4)")]
    for row in rows:
        row["source"] = "資料.pdf 1 ページ"
        row["font_size"] = "約 10.5pt"
    point = box_point(1, STARTED + 1_000, lines=rows, page=page)
    record = Record(tmp_path, {"started_ms": STARTED, "page": page}, [point], {"segments": []}, {})
    text = markdown(record)
    assert "| 1 | 25.4 mm |" in text and "| 2 | 27.5 mm (+2.1) |" in text
    assert "資料.pdf 1 ページ" in text and "行目" not in text
    assert "PDF のページの左からの位置 (mm)" in text and "| ページの中の位置 |" in text
    assert f"元のファイル: `{pdf}`" in text
    html = review_html(record)
    assert "27.5 mm (+2.1)" in html and "PDF のページの左から mm" in html


def test_pdf_left_edge_may_be_negative(tmp_path):
    rows = [line("はみ出した見出し", 10, 100, indent="PDF 2 ページ・左から -0.4 mm・上から 10.0 mm"),
            line("本文", 30, 130, indent="PDF 2 ページ・左から 3.1 mm・上から 20.0 mm")]
    point = box_point(1, STARTED, lines=rows)
    record = Record(tmp_path, {"started_ms": STARTED, "page": PAGE}, [point], {"segments": []}, {})
    text = markdown(record)
    assert "| 1 | -0.4 mm |" in text and "| 2 | 3.1 mm (+3.5) |" in text
