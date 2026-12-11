"""記録の一覧からの操作 (ごみ箱へ移す・名前とメモ・聞き違いの直し)。どれも 1 回分のフォルダの中だけを扱う。"""
import os
import time
from pathlib import Path

from host import catalog
from host import protocol as p
from host.storage import session_lock

LABEL_FILE = "label.json"
FIXES_FILE = "fixes.json"
MAX_NAME = 60
MAX_MEMO = 400
MAX_FIXES = 50
MAX_FIX_TEXT = 40
MAX_TRANSCRIPT_TEXT = 20_000


def settled(folder: Path) -> dict:
    """録音中・書き起こし中の回は触らない。回の排他を取れて、状態が新しくなければよい。"""
    metadata = p.local_file(folder, "session.json")
    with session_lock(folder):
        session = catalog.read_json(metadata)
        fresh = time.time() - metadata.stat().st_mtime < catalog.STALE_AFTER_S
        p.require(not (isinstance(session, dict) and session.get("status") in catalog.BUSY and fresh),
                  "この回は録音中か書き起こし中です")
    return session if isinstance(session, dict) else {}


# ---------- ごみ箱 ----------

def move_to_trash(folder: Path) -> None:
    settled(folder)
    # ponytail: 判定のあと排他を放してから移す (錠のファイルを開いたままでは移せないため)。
    # すき間で処理が始まったときは、使用中のファイルが残り、中身の一部だけが移ることがある (失敗として返る)。
    # ごみ箱に入らない大きさのときの Windows の確認は、Chrome の裏に出ることがある。
    p.require(os.name == "nt", "ごみ箱へ移せるのは Windows だけです")
    recycle(folder)
    p.require(not folder.exists(), "ごみ箱へ移せませんでした")


def recycle(path: Path) -> None:
    """Windows のごみ箱へ移す。ごみ箱に入らない大きさのときは、黙って消さずに Windows の確認を出す。"""
    import ctypes
    from ctypes import wintypes

    class FileOperation(ctypes.Structure):   # SHFILEOPSTRUCTW (64 ビットの既定の並び)
        _fields_ = [("hwnd", wintypes.HWND), ("wFunc", wintypes.UINT), ("pFrom", wintypes.LPCWSTR),
                    ("pTo", wintypes.LPCWSTR), ("fFlags", ctypes.c_ushort),
                    ("fAnyOperationsAborted", wintypes.BOOL), ("hNameMappings", ctypes.c_void_p),
                    ("lpszProgressTitle", wintypes.LPCWSTR)]

    fo_delete = 3
    flags = (0x0040      # FOF_ALLOWUNDO: ごみ箱へ
             | 0x0010    # FOF_NOCONFIRMATION
             | 0x0004    # FOF_SILENT
             | 0x0400    # FOF_NOERRORUI
             | 0x4000)   # FOF_WANTNUKEWARNING: ごみ箱に入らず消えるときは確認を出す
    source = ctypes.create_unicode_buffer(str(path) + "\0")   # 末尾は NUL 2 つ
    operation = FileOperation(None, fo_delete, ctypes.cast(source, wintypes.LPCWSTR), None, flags, False, None, None)
    result = ctypes.windll.shell32.SHFileOperationW(ctypes.byref(operation))
    p.require(result == 0 and not operation.fAnyOperationsAborted, f"ごみ箱へ移せませんでした (コード {result})")


# ---------- 名前とメモ ----------

def read_label(folder: Path) -> dict:
    try:
        data = catalog.read_json(folder / LABEL_FILE)
    except (OSError, ValueError):
        return {}
    if not isinstance(data, dict):
        return {}
    return {key: data[key] for key in ("name", "memo") if isinstance(data.get(key), str)}


def save_label(folder: Path, name, memo) -> dict:
    name = p.text(name, MAX_NAME).strip()
    memo = p.text(memo, MAX_MEMO).strip()
    p.require("\n" not in name and "\r" not in name, "名前は 1 行にしてください")
    label = {"name": name, "memo": memo}
    p.save_json(p.local_file(folder, LABEL_FILE), label)
    return label


# ---------- 聞き違いの直し ----------

def check_fixes(value) -> list:
    p.require(type(value) is list and len(value) <= MAX_FIXES, f"直しは {MAX_FIXES} 組までです")
    fixes = []
    for pair in value:
        p.require(type(pair) is list and len(pair) == 2, "直しの形が異なります")
        heard, right = (p.text(item, MAX_FIX_TEXT) for item in pair)
        heard, right = heard.strip(), right.strip()
        p.require(bool(heard) and not any(mark in heard + right for mark in "\r\n〔〕"),
                  "聞こえた語を 1 行で入れてください (〔〕は使えません)")
        if heard != right and [heard, right] not in fixes:
            fixes.append([heard, right])
    return fixes


def fixes_view(folder: Path) -> dict:
    """直しの画面に出す物: 書き起こしの全文・今の直し・聞き違いの候補。"""
    from host.render import homophones, load_fixes

    try:
        transcript = catalog.read_json(folder / "transcript.json")
    except FileNotFoundError as exc:
        raise p.Invalid("まだ書き起こしが済んでいません") from exc
    segments = transcript.get("segments", []) if isinstance(transcript, dict) else []
    text = "\n".join(" ".join(str(segment.get("text", "")).split()) for segment in segments
                     if isinstance(segment, dict)).strip()
    candidates = [[heard, right] for heard, right in homophones() if heard in text]
    return {"text": text[:MAX_TRANSCRIPT_TEXT], "fixes": load_fixes(folder), "candidates": candidates}


def save_fixes(folder: Path, value) -> dict:
    """直しを保存し、書き起こしはそのままで 指摘.md と 見返し.html を作り直す (GPU は使わない)。"""
    from host.process_session import rerender

    fixes = check_fixes(value)
    session = settled(folder)
    p.require(session.get("version") == p.VERSION, "旧版の記録は直せません")
    p.require(session.get("status") in ("complete", "complete_with_gaps"), "書き起こしが済んだ回だけ直せます")
    p.require((folder / "transcript.json").is_file(), "まだ書き起こしが済んでいません")
    p.save_json(p.local_file(folder, FIXES_FILE), fixes)
    status = rerender(folder)
    return {"fixes": fixes, "status": status}
