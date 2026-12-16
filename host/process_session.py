"""1 回分の録音から、書き起こし・拡大写真・指摘.md・見返し.html を作る (第 2 版)。"""
import argparse
import io
import json
import os
import sys
import time
from contextlib import contextmanager
from pathlib import Path

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from host import protocol as p
from host.catalog import ID_PATTERN
from host.host import config_path, read_config
from host.render import Record, markdown, plain, review_html
from host.storage import local_path, open_file, ordinary_path, session_lock

KEPT_TYPES = {"point", "hover", "undo", "navigation", "shot_saved", "shot_error", "recording_limit"}
ZOOM_MARGIN = 60
ZOOM_MIN = (380, 240)
ZOOM_AROUND_POINT = (640, 400)


def validate_row(row):
    p.require(isinstance(row, dict), "操作の形が異なります")
    kind = row.get("type")
    if kind == "audio_chunk":
        p.fields(row, "type time_ms index bytes")
        p.integer(row["index"])
        p.integer(row["bytes"], 1, p.MAX_CHUNK)
    elif kind == "shot_saved":
        p.fields(row, "type time_ms capture_ms number file bytes")
        number = p.integer(row["number"], 1)
        p.require(row["file"] == f"shots/{number:02d}.png", "写真の名前が異なります")
        p.integer(row["capture_ms"])
        p.integer(row["bytes"], 1, p.MAX_SHOT)
    elif kind in ("shot_error", "recording_limit"):
        p.fields(row, "type time_ms detail" + (" number" if kind == "shot_error" else ""))
        if kind == "shot_error":
            p.integer(row["number"], 1)
        p.text(row["detail"], 500)
    else:
        p.event(row)
    p.integer(row["time_ms"])


def read_events(path):
    rows, issues = [], []
    with open_file(path, "rb") as stream:
        index = 0
        while True:
            raw = stream.readline(p.MAX_FRAME + 1)
            if not raw:
                break
            index += 1
            try:
                p.require(len(raw) <= p.MAX_FRAME, "行が上限を超えています")
                p.require(raw.endswith(b"\n"), "末尾の行が確定していません")
                row = json.loads(raw.decode("utf-8"))
                validate_row(row)
                if row["type"] in KEPT_TYPES:
                    rows.append(row)
            except (ValueError, KeyError, TypeError, RecursionError) as exc:
                issues.append({"line": index, "detail": str(exc)})
    return rows, issues


def zoom_box(point, image_size):
    """指した部品のまわりを切り出す範囲 (写真の画素)。大きすぎる部品は押した点のまわりにする。"""
    view = point["viewport"]
    scale = image_size[0] / view["width"]
    shape = point.get("shape")
    # 囲んだ範囲・なぞった線は、その範囲を切り出す (画面のほとんどを囲んだときは、写真そのもので足りる)。
    x, y, w, h = shape["rect"] if shape else point["target"]["rect"]
    px, py = point["point"]
    if shape and w * h > 0.6 * view["width"] * view["height"]:
        return None
    huge = not shape and (w * h > 0.45 * view["width"] * view["height"] or w <= 0 or h <= 0)
    if huge:
        half_w, half_h = ZOOM_AROUND_POINT[0] / 2, ZOOM_AROUND_POINT[1] / 2
        left, top, right, bottom = px - half_w, py - half_h, px + half_w, py + half_h
    else:
        left, top = x - ZOOM_MARGIN, y - ZOOM_MARGIN
        right, bottom = x + w + ZOOM_MARGIN, y + h + ZOOM_MARGIN
        grow_w = max(0, ZOOM_MIN[0] - (right - left)) / 2
        grow_h = max(0, ZOOM_MIN[1] - (bottom - top)) / 2
        left, right, top, bottom = left - grow_w, right + grow_w, top - grow_h, bottom + grow_h
    box = [round(left * scale), round(top * scale), round(right * scale), round(bottom * scale)]
    box = [max(0, min(box[0], image_size[0])), max(0, min(box[1], image_size[1])),
           max(0, min(box[2], image_size[0])), max(0, min(box[3], image_size[1]))]
    if box[2] - box[0] < 8 or box[3] - box[1] < 8:
        return None
    return box


def make_zooms(folder, rows):
    from PIL import Image

    zooms = {}
    undone = {row["number"] for row in rows if row["type"] == "undo"}
    saved = {row["number"]: row for row in rows if row["type"] == "shot_saved"}
    for point in (row for row in rows if row["type"] == "point" and row["number"] not in undone):
        shot = saved.get(point["number"])
        if not shot:
            continue
        source = folder / Path(shot["file"])
        target = p.local_file(folder / "shots", f"{point['number']:02d}_zoom.png")
        try:
            ordinary_path(folder / "shots")
            with open_file(source, "rb") as stream, Image.open(stream, formats=["PNG"]) as image:
                box = zoom_box(point, image.size)
                if box is None:
                    continue
                cropped = image.crop(box)
                cropped.load()
            buffer = io.BytesIO()
            cropped.save(buffer, format="PNG")
            p.atomic_text(target, buffer.getvalue())
            zooms[point["number"]] = target
        except (OSError, ValueError) as exc:
            print(f"拡大写真を作れませんでした ({point['number']}): {exc}", file=sys.stderr)
    return zooms


def screen_changes(rows):
    """発言を区切る時刻。録音の最初の画面と、同じ画面の記録し直しでは区切らない。"""
    times, previous = [], None
    for row in rows:
        if row["type"] != "navigation":
            continue
        key = (row["page"]["url"], row["page"]["title"], row["heading"])
        if previous is not None and key != previous:
            times.append(row["time_ms"])
        previous = key
    return times


def empty_transcript():
    return {"segments": [], "excluded": []}


@contextmanager
def transcribe_turn(root, on_wait):
    """書き起こしは 1 本ずつ順に行う (同じモデルを 2 本動かして CPU・GPU を取り合わない)。順番が来るまで待つ。
    ponytail: 待つ時間に上限はない。前の書き起こしが固まったら、その処理を止めれば次へ進む (一覧では「順番待ち」のまま)。"""
    lock_path = p.local_file(root, ".transcribe.lock")
    try:
        lock = open_file(lock_path, "x+b")
    except FileExistsError:
        lock = open_file(lock_path, "r+b")
    with lock:
        waited = False
        while True:
            try:
                if os.name == "nt":
                    import msvcrt
                    msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
                else:
                    import fcntl
                    fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                break
            except OSError:
                if not waited:
                    on_wait(True)
                    waited = True
                time.sleep(1)
        if waited:
            on_wait(False)
        yield


def drop_undone_shots(folder, rows):
    """取り消した指摘の写真は残さない (取り消すのは、写したくなかった画面のことがあるため)。"""
    undone = {row["number"] for row in rows if row["type"] == "undo"}
    if not undone:
        return
    shots = folder / "shots"
    try:
        ordinary_path(shots)
    except FileNotFoundError:
        return
    for number in sorted(undone):
        for name in (f"{number:02d}.png", f"{number:02d}_zoom.png", f"{number:02d}.png.part"):
            try:
                path = p.local_file(shots, name)
                ordinary_path(path, file=True)
                path.unlink()
            except FileNotFoundError:
                pass
            except (OSError, ValueError) as exc:
                print(f"取り消した写真を消せませんでした ({name}): {exc}", file=sys.stderr)


def write_outputs(folder, session, rows, transcript):
    """指摘.md と 見返し.html を書き、その回の状態 (件数・最初の言葉・完成か欠けありか) を session に入れる。"""
    zooms = make_zooms(folder, rows)
    record = Record(folder, session, rows, transcript, zooms)
    p.atomic_text(p.local_file(folder, "指摘.md"), markdown(record))
    p.atomic_text(p.local_file(folder, "見返し.html"), review_html(record))
    texts = [record.fix(plain(segment["text"])) for segment in transcript["segments"]]
    first = next((text for text in texts if text), "")
    spoken = plain(" ".join(texts))
    session.update(points=len(record.points), first_text=first[:120], search_text=spoken[:4000],
                   md=str(folder / "指摘.md"), review=str(folder / "見返し.html"))
    session["status"] = "complete_with_gaps" if record.notes() else "complete"


def rerender(folder):
    """書き起こしは済んだまま、出力だけを作り直す (聞き違いを直したとき)。回の排他を持って行う。"""
    folder = local_path(folder)
    ordinary_path(folder)
    metadata = p.local_file(folder, "session.json")
    with session_lock(folder):
        with open_file(metadata, "rb") as stream:
            session = json.load(stream)
        p.require(session.get("version") == p.VERSION and session.get("id") == folder.name, "この回は作り直せません")
        p.require(session.get("status") in ("complete", "complete_with_gaps"), "書き起こしが済んだ回だけ直せます")
        with open_file(p.local_file(folder, "transcript.json"), "rb") as stream:
            transcript = json.load(stream)
        rows, _ = read_events(folder / "events.jsonl")
        write_outputs(folder, session, rows, transcript)
        p.save_json(metadata, session)
    return session["status"]


def process(folder):
    config, root = read_config(config_path())
    folder = local_path(folder)
    if folder.parent != root or not ID_PATTERN.fullmatch(folder.name):
        raise ValueError("受け手の保存先の直下にある、1 回分のフォルダを指定してください。")
    ordinary_path(folder)
    metadata = p.local_file(folder, "session.json")
    with session_lock(folder):
        with open_file(metadata, "rb") as stream:
            session = json.load(stream)
        if session.get("id") != folder.name:
            raise ValueError("1 回分のフォルダと記録の番号が異なります。")
        if session.get("version") != p.VERSION:
            raise ValueError("旧版の記録です。旧版の出力 (並べ書き.md・見返し.html) をそのまま使ってください。")
        if session["status"] in ("recording", "interrupted", "needs_recovery"):
            session.setdefault("recovered_from", session["status"])
        session["status"] = "processing"
        for key in ("processing_error", "transcribe_error"):
            session.pop(key, None)
        p.save_json(metadata, session)
        try:
            rows, issues = read_events(folder / "events.jsonl")
            session["event_read_issues"] = issues
            drop_undone_shots(folder, rows)
            # デスクトップのアプリの回は audio.wav、拡張機能の回は audio.webm。
            audio = folder / ("audio.wav" if session.get("audio_format") == "wav" else "audio.webm")

            def mark_queued(waiting):
                session["queued"] = waiting
                try:
                    p.save_json(metadata, session)
                except OSError as exc:  # 一覧に「順番待ち」と出ないだけ。書き起こしは続ける。
                    print(f"順番待ちの印を書けませんでした: {exc}", file=sys.stderr)

            with open_file(audio, "rb") as stream:
                session["audio_bytes_found"] = os.fstat(stream.fileno()).st_size
                transcript = empty_transcript()
                if session["audio_bytes_found"]:
                    try:
                        with transcribe_turn(root, mark_queued):
                            from host.transcribe import transcribe
                            transcript = transcribe(stream, session["started_ms"], screen_changes(rows),
                                                    engine=config.get("asr_engine"))
                    except Exception as exc:  # 書き起こしが落ちても、写真と指した物は残す。
                        session["transcribe_error"] = f"{type(exc).__name__}: {exc}"
            session.pop("queued", None)
            p.save_json(p.local_file(folder, "transcript.json"), transcript)
            write_outputs(folder, session, rows, transcript)
        except Exception as exc:
            session.update(status="failed", processing_error=str(exc))
            raise
        finally:
            p.save_json(metadata, session)


def main():
    parser = argparse.ArgumentParser(description="1 回分の録音から 指摘.md と見返しのページを作る")
    parser.add_argument("session", type=Path)
    args = parser.parse_args()
    try:
        process(args.session)
    except (OSError, ValueError) as exc:
        print(str(exc), file=sys.stderr)
        return 1
    print("指摘.md と見返しを保存しました。")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
