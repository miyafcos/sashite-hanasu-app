"""保存先にある録音の一覧と、1 回分の状態の読み取り (読むだけ)。"""
import json
import re
import time
from pathlib import Path

from host import protocol as p
from host.storage import open_file, ordinary_path, session_lock

ID_PATTERN = re.compile(r"\d{8}-\d{6}_[0-9a-f]{12}")
BUSY = ("recording", "processing")
MAX_LIST = 300
STALE_AFTER_S = 90       # これより長く状態が変わらず、排他も空いていれば「止まった」とみる
OUTPUTS = {"review": "見返し.html", "md": "指摘.md"}


def session_folder(root: Path, session_id: str) -> Path:
    if not isinstance(session_id, str) or not ID_PATTERN.fullmatch(session_id):
        raise ValueError("記録の番号の形が異なります")
    folder = root / session_id
    ordinary_path(folder)
    return folder


def read_json(path: Path):
    with open_file(path, "rb") as stream:
        return json.load(stream)


def first_text(folder: Path, session: dict) -> str:
    if isinstance(session.get("first_text"), str):
        return session["first_text"]
    try:
        transcript = read_json(folder / "transcript.json")
        for segment in transcript.get("segments", []):
            words = " ".join(str(segment.get("text", "")).split())
            if words:
                return words[:120]
    except (OSError, ValueError, AttributeError):
        pass
    return ""


def stalled(folder: Path, status) -> bool:
    """「録音中」「書き起こし中」のまま、受け手も書き起こしも動いていない回か。
    状態が少し前から変わっておらず、その回の排他を取れたら、動いている者はいない。"""
    if status not in BUSY:
        return False
    try:
        if time.time() - (folder / "session.json").stat().st_mtime < STALE_AFTER_S:
            return False
        with session_lock(folder):
            return True
    except (OSError, ValueError):
        return False


def claim_for_reprocess(folder: Path) -> None:
    """作り直す前に、その回を「書き起こし中」にする。判定から書き込みまで回の排他を持つので、
    二度押しや、動いている処理との取り違えが起きない。返したあと、すぐ待ち始めても古い結果を読まない。"""
    metadata = p.local_file(folder, "session.json")
    with session_lock(folder):
        session = read_json(metadata)
        p.require(isinstance(session, dict) and session.get("version") == p.VERSION, "旧版の記録は作り直せません")
        fresh = time.time() - metadata.stat().st_mtime < STALE_AFTER_S
        p.require(session.get("status") not in BUSY or not fresh, "この回は録音中か書き起こし中です")
        for key in ("processing_error", "transcribe_error", "queued"):
            session.pop(key, None)
        if session.get("status") in ("recording", "interrupted", "needs_recovery"):
            session.setdefault("recovered_from", session["status"])
        session["status"] = "processing"
        p.save_json(metadata, session)


def release_claim(folder: Path, error: str) -> None:
    """作り直しの処理を起こせなかったら、「書き起こし中」のまま残さず失敗にする。"""
    metadata = p.local_file(folder, "session.json")
    with session_lock(folder):
        session = read_json(metadata)
        if isinstance(session, dict) and session.get("status") == "processing":
            session.update(status="failed", processing_error=error[:300])
            p.save_json(metadata, session)


def summary(folder: Path) -> dict:
    session = read_json(folder / "session.json")
    if not isinstance(session, dict) or not isinstance(session.get("page") or {}, dict):
        raise ValueError("状態のファイルの形が異なります")
    page = session.get("page") or {}
    started = session.get("started_ms")
    ended = session.get("ended_ms")
    md = next((folder / name for name in ("指摘.md", "並べ書き.md") if (folder / name).is_file()), None)
    review = folder / "見返し.html"
    points = session.get("points")
    if points is None:
        points = session.get("pins_total", 0)
    return {
        "id": folder.name,
        "version": session.get("version", 1),
        "status": session.get("status", "unknown"),
        "started_ms": started,
        "ended_ms": ended,
        "duration_ms": (ended - started) if isinstance(started, int) and isinstance(ended, int) else None,
        "url": page.get("url", ""),
        "title": page.get("title") or page.get("name") or "",
        "points": points,
        "first_text": first_text(folder, session),
        "search_text": session.get("search_text") if isinstance(session.get("search_text"), str) else "",
        "folder": str(folder),
        "md": str(md) if md else None,
        "review": str(review) if review.is_file() else None,
        "error": session.get("processing_error"),
        "transcribe_error": session.get("transcribe_error"),
        "end_reason": session.get("end_reason"),
        "audio_found": session.get("audio_bytes_found"),
        "queued": bool(session.get("queued")),
        "stalled": stalled(folder, session.get("status")),
        "guarded": bool(session.get("guarded")),
        **label_of(folder),
    }


def label_of(folder: Path) -> dict:
    """一覧で付けた名前とメモ (無ければ空)。"""
    from host.manage import read_label

    label = read_label(folder)
    return {"name": label.get("name", ""), "memo": label.get("memo", "")}


def list_sessions(root: Path, limit: int = MAX_LIST) -> list:
    rows = []
    names = sorted((path.name for path in root.iterdir() if ID_PATTERN.fullmatch(path.name)), reverse=True)
    for name in names[:limit]:
        folder = root / name
        try:
            ordinary_path(folder)
            rows.append(summary(folder))
        except (OSError, ValueError, TypeError, AttributeError, KeyError) as exc:
            # 1 回分が壊れていても、ほかの回は一覧に出す。
            rows.append({"id": name, "status": "unreadable", "error": str(exc), "folder": str(folder)})
    return rows


def output_path(root: Path, session_id: str, what: str) -> Path:
    """回の番号と種類から、その回の中の決まったファイルだけを返す。"""
    p.require(isinstance(what, str) and what in OUTPUTS, "開けない種類です")
    folder = session_folder(root, session_id)
    path = p.local_file(folder, OUTPUTS[what])
    try:
        ordinary_path(path, file=True)
    except FileNotFoundError as exc:
        raise p.Invalid(f"{OUTPUTS[what]} はまだできていません (書き起こしが済むとできます)") from exc
    return path


def wait(root: Path, session_id: str, timeout_s: float, interval_s: float = 0.5) -> dict:
    """文字起こしが終わるまで待ち、その回のまとめを返す。"""
    folder = session_folder(root, session_id)
    deadline = time.monotonic() + timeout_s
    while True:
        try:
            current = summary(folder)
        except (OSError, ValueError):
            current = None
        if current and (current["status"] not in BUSY or current.get("stalled")):
            return current
        if time.monotonic() >= deadline:
            return current or {"id": session_id, "status": "unknown", "folder": str(folder)}
        time.sleep(interval_s)
