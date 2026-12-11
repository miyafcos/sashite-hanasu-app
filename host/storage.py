"""録音ファイルの場所・実体と、読み書きの排他を確認する。"""
import os
import stat
from contextlib import contextmanager
from pathlib import Path

from host import protocol as p

REPO = Path(__file__).absolute().parent.parent


def ordinary_path(path, *, file=False):
    info = path.lstat()
    p.require(not stat.S_ISLNK(info.st_mode) and not (
        getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    ), "別の場所を指すファイルやフォルダは使えません")
    if file:
        p.require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "録音用の単独のファイルを使ってください")
    else:
        p.require(stat.S_ISDIR(info.st_mode), "フォルダを指定してください")
    return info


def fixed_disk(drive):
    if os.name != "nt":
        return True
    import ctypes
    get_type = ctypes.windll.kernel32.GetDriveTypeW
    get_type.argtypes = [ctypes.c_wchar_p]
    return get_type(drive) == 3


def local_path(raw, *, base=None):
    """共有・ネットワークドライブは stat や resolve に渡す前に断る。"""
    path = Path(raw)
    p.require(not path.drive.startswith(("\\", "/")) and not str(raw).startswith(("\\\\", "//"))
              and (path.is_absolute() or not path.anchor), "共有先やネットワーク上の場所は使えません")
    path = path if path.is_absolute() else (base or Path.cwd()) / path
    p.require(fixed_disk(path.anchor), "手元の固定ディスクの場所を指定してください")
    path = Path(os.path.normpath(path))
    p.require(all(":" not in part for part in path.parts[1:]), "データストリーム名は使えません")
    for parent in reversed(path.parents):
        try:
            ordinary_path(parent)
        except FileNotFoundError:
            break
    return path


def approved_root(config_path, value):
    root = local_path(value, base=config_path.parent)
    allowed = (REPO / "captures", REPO / "test-output", Path.home() / "_work")
    p.require(any(root.is_relative_to(folder) for folder in allowed),
              "保存先は手元の captures、test-output、または _work の中を指定してください")
    try:
        ordinary_path(root)
    except FileNotFoundError:
        root.mkdir(parents=True, exist_ok=True)
        ordinary_path(root)
    # 作成の前後で、途中のフォルダに共有を指すリンクがないことを確認する。
    local_path(root)
    return root


def identity(info):
    return info.st_dev, info.st_ino


def verify_open(path, stream):
    named = ordinary_path(path, file=True)
    opened = os.fstat(stream.fileno())
    p.require(opened.st_nlink == 1 and identity(named) == identity(opened),
              "開いたファイルと録音の保存先が一致しません")


def open_file(path, mode):
    p.local_file(path.parent, path.name)
    if not mode.startswith("x"):
        ordinary_path(path, file=True)
    stream = path.open(mode)
    try:
        verify_open(path, stream)
        return stream
    except BaseException:
        stream.close()
        raise


@contextmanager
def session_lock(folder):
    lock_path = folder / ".processing.lock"
    try:
        lock = open_file(lock_path, "x+b")
    except FileExistsError:
        lock = open_file(lock_path, "r+b")
    with lock:
        if os.name == "nt":
            import msvcrt
            try:
                msvcrt.locking(lock.fileno(), msvcrt.LK_NBLCK, 1)
            except OSError as exc:
                raise p.Invalid("この回は録音中か文字起こし中です。終了してから再処理してください。") from exc
        else:
            import fcntl
            try:
                fcntl.flock(lock.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            except OSError as exc:
                raise p.Invalid("この回は録音中か文字起こし中です。終了してから再処理してください。") from exc
        verify_open(lock_path, lock)
        yield
