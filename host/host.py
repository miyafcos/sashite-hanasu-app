"""指して話す の受け手 (第 2 版)。Chrome の Native Messaging で起動される。

1 本の接続で 1 回分の録音を受ける (start → event/audio/shot → stop)。
最初の 1 通が ping・list・wait・open のときは、その 1 件だけ答えて終わる。
"""
import json
import os
import struct
import subprocess
import sys
import time
from contextlib import ExitStack
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from uuid import uuid4

if __package__ in (None, ""):
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from host import catalog
from host import protocol as p
from host.storage import approved_root, identity, local_path, open_file, ordinary_path, session_lock, verify_open

HERE = Path(__file__).resolve().parent
MAX_USER_EVENTS = 20_000
MAX_USER_EVENT_BYTES = 24 * 1024 * 1024
MAX_SESSION_SHOTS = 256 * 1024 * 1024
MAX_AUDIO_CHUNKS = 8192
MAX_POINTS = 500
MAX_PHOTO_PIXELS = 40_000_000
MAX_WAIT_S = 900


def now_ms():
    return time.time_ns() // 1_000_000


def read_config(config_path):
    try:
        config_path = local_path(config_path)
        with open_file(config_path, "rb") as stream:
            config = json.load(stream)
        value = p.text(config["output_root"])
        p.require(bool(value), "保存先が指定されていません")
        return config, approved_root(config_path, value)
    except (p.Invalid, OSError, ValueError, KeyError, TypeError) as exc:
        detail = str(exc) if isinstance(exc, p.Invalid) else type(exc).__name__
        raise p.Invalid(f"保存先の設定に問題があります ({detail})。設定のファイル {config_path} の output_root を、"
                        "captures・test-output・_work の中のふつうのフォルダにしてください。", code="config") from exc


def output_root(config_path):
    return read_config(config_path)[1]


def config_path():
    return Path(os.environ.get("SASHITE_HOST_CONFIG", HERE / "config.json"))


def sync(stream):
    stream.flush()
    os.fsync(stream.fileno())


@dataclass
class PhotoPart:
    path: Path
    stream: object
    capture_ms: int
    index: int = 0
    size: int = 0


def validate_png(stream):
    from PIL import Image

    stream.seek(0)
    header = stream.read(24)
    p.require(len(header) == 24 and header[:16] == b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR",
              "写真の先頭を読み取れません")
    width, height = struct.unpack(">II", header[16:24])
    p.require(0 < width * height <= MAX_PHOTO_PIXELS, "写真の画素数が上限を超えています")
    stream.seek(-12, os.SEEK_END)
    p.require(stream.read(12) == b"\x00\x00\x00\x00IEND\xaeB\x60\x82", "写真の末尾が欠けています")
    stream.seek(0)
    try:
        with Image.open(stream, formats=["PNG"]) as image:
            image.verify()
    except (OSError, SyntaxError, ValueError, Image.DecompressionBombError) as exc:
        raise p.Invalid("写真の内容を読み取れません") from exc
    stream.seek(0)
    return width, height


class Session:
    def __init__(self, root, message, auto_process=True):
        self.accepted_wall = now_ms()
        self.accepted_monotonic = time.monotonic_ns()
        # audio: デスクトップのアプリは WAV (16kHz・1ch・16bit) で送る。拡張機能は付けない (webm)。
        p.fields(message, "type started_ms page viewport guarded" + (" audio" if "audio" in message else ""))
        audio_format = message.get("audio", "webm")
        p.require(audio_format in ("webm", "wav"), "音の形が異なります")
        started = p.integer(message["started_ms"], 1, 253402300799999)
        p.page(message["page"])
        p.viewport(message["viewport"])
        p.require(type(message["guarded"]) is bool, "書き込み止めの指定が異なります")
        stamp = datetime.fromtimestamp(started / 1000).strftime("%Y%m%d-%H%M%S")
        self.id = stamp + "_" + uuid4().hex[:12]
        self.directory = p.local_file(root, self.id)
        self.directory.mkdir()
        self.shots = self.directory / "shots"
        self.shots.mkdir()
        self.directory_id = identity(ordinary_path(self.directory))
        self.shots_id = identity(ordinary_path(self.shots))
        self.audio_path = self.directory / f"audio.{audio_format}"
        self.events_path = self.directory / "events.jsonl"
        self.files = ExitStack()
        self.auto_process = auto_process
        self.last_point = 0
        self.active_points = []
        self.shot_parts = {}
        self.shot_results = {}
        self.shot_bytes = 0
        self.audio_index = 0
        self.audio_bytes = 0
        self.user_event_count = 0
        self.user_event_bytes = 0
        self.event_limit_noted = False
        self.damaged = False
        self.metadata = {"id": self.id, "version": p.VERSION, "status": "recording", "started_ms": started,
                         "page": message["page"], "viewport": message["viewport"],
                         "guarded": message["guarded"]}
        if audio_format != "webm":
            self.metadata["audio_format"] = audio_format
        try:
            self.files.enter_context(session_lock(self.directory))
            self.audio_stream = self.files.enter_context(open_file(self.audio_path, "x+b"))
            self.events_stream = self.files.enter_context(open_file(self.events_path, "x+b"))
            self.save_metadata()
        except BaseException:
            self.files.close()
            raise

    def clock(self):
        return self.accepted_wall + (time.monotonic_ns() - self.accepted_monotonic) // 1_000_000

    def check_directory(self, photos=False):
        p.require(identity(ordinary_path(self.directory)) == self.directory_id,
                  "録音のフォルダが途中で入れ替わりました")
        if photos:
            p.require(identity(ordinary_path(self.shots)) == self.shots_id,
                      "写真のフォルダが途中で入れ替わりました")

    def save_metadata(self):
        self.check_directory()
        p.save_json(p.local_file(self.directory, "session.json"), self.metadata)

    def append(self, writes):
        """本体と受領履歴の両方を確定し、途中で失敗したら直前の位置に戻す。"""
        self.check_directory()
        checkpoints = []
        try:
            for path, stream, data in writes:
                verify_open(path, stream)
                offset = stream.seek(0, os.SEEK_END)
                checkpoints.append((stream, offset))
                if stream.write(data) != len(data):
                    raise OSError("書き込みが途中で止まりました。")
                sync(stream)
                verify_open(path, stream)
        except (OSError, p.Invalid):
            for stream, offset in reversed(checkpoints):
                try:
                    stream.seek(offset)
                    stream.truncate()
                    sync(stream)
                except OSError:
                    self.damaged = True
            raise

    def record(self, row):
        self.append([(self.events_path, self.events_stream, p.json_bytes(row) + b"\n")])

    def store_event(self, msg):
        p.fields(msg, "type event")
        event = msg["event"]
        p.event(event)
        kind = event["type"]
        if kind == "point":
            p.require(event["number"] > self.last_point and len(self.active_points) < MAX_POINTS,
                      "指した番号は前より大きくしてください")
        elif kind == "undo":
            p.require(self.active_points and event["number"] == self.active_points[-1],
                      "最後に指した 1 件だけを取り消せます")
        line = p.json_bytes(event) + b"\n"
        if self.user_event_count >= MAX_USER_EVENTS or self.user_event_bytes + len(line) > MAX_USER_EVENT_BYTES:
            if not self.event_limit_noted:
                self.record({"type": "recording_limit", "time_ms": self.clock(), "detail": "操作記録の上限に達しました。"})
                self.event_limit_noted = True
            raise p.Invalid("操作記録が上限に達しました。声の録音は続けます。", code="event_limit")
        self.append([(self.events_path, self.events_stream, line)])
        self.user_event_count += 1
        self.user_event_bytes += len(line)
        if kind == "point":
            self.last_point = event["number"]
            self.active_points.append(event["number"])
        elif kind == "undo":
            self.active_points.pop()

    def store_audio(self, msg):
        p.fields(msg, "type index data")
        index = p.integer(msg["index"])
        p.require(index == self.audio_index, "音声の小分けの順序が異なります")
        data = p.chunk(msg["data"])
        p.require(self.audio_bytes + len(data) <= p.MAX_AUDIO and self.audio_index < MAX_AUDIO_CHUNKS,
                  "1 回分の音声の上限を超えました")
        row = {"type": "audio_chunk", "time_ms": self.clock(), "index": index, "bytes": len(data)}
        self.append([(self.audio_path, self.audio_stream, data),
                     (self.events_path, self.events_stream, p.json_bytes(row) + b"\n")])
        self.audio_index += 1
        self.audio_bytes += len(data)
        return {"received_ms": row["time_ms"]}

    def patch_wav(self):
        """アプリは録り終えるまで長さを知らないので、WAV の頭の長さを 0 で送ってくる。届いた分に合わせて書き直す。"""
        if self.metadata.get("audio_format") != "wav":
            return
        stream = self.audio_stream
        verify_open(self.audio_path, stream)
        size = stream.seek(0, os.SEEK_END)
        if size < 44:
            return
        stream.seek(0)
        head = stream.read(44)
        if head[:4] != b"RIFF" or head[8:12] != b"WAVE" or head[36:40] != b"data":
            return
        stream.seek(4)
        stream.write(struct.pack("<I", min(size - 8, 0xFFFFFFFF)))
        stream.seek(40)
        stream.write(struct.pack("<I", min(size - 44, 0xFFFFFFFF)))
        sync(stream)

    def verify_shot_number(self, number):
        p.integer(number, 1, self.last_point)
        p.require(number not in self.shot_results, "写真の結果は記録済みです")

    def store_shot(self, msg):
        p.fields(msg, "type number index final data capture_ms")
        number = msg["number"]
        self.verify_shot_number(number)
        index = p.integer(msg["index"])
        p.require(type(msg["final"]) is bool, "写真の終わりの指定が異なります")
        capture_ms = p.integer(msg["capture_ms"], self.metadata["started_ms"] - 60_000)
        part = self.shot_parts.get(number)
        p.require(index == (part.index if part else 0), "写真の小分けの順序が異なります")
        data = p.chunk(msg["data"])
        if self.shot_bytes + len(data) > MAX_SESSION_SHOTS:
            raise p.Invalid("1 回分の写真の容量が上限に達しました。", code="photo_limit")
        p.require((part.size if part else 0) + len(data) <= p.MAX_SHOT, "写真が 32 MiB を超えました")
        self.check_directory(photos=True)
        if not part:
            p.require(data.startswith(b"\x89PNG\r\n\x1a\n"), "写真は PNG で送ります")
            pending = self.shots / f"{number:02d}.png.part"
            part = PhotoPart(pending, open_file(pending, "x+b"), capture_ms)
            self.shot_parts[number] = part
        p.require(capture_ms == part.capture_ms and not part.stream.closed, "写真の撮影時刻か状態が異なります")
        self.append([(part.path, part.stream, data)])
        part.size += len(data)
        part.index += 1
        self.shot_bytes += len(data)
        if msg["final"]:
            self.commit_shot(number, part)

    def commit_shot(self, number, part):
        try:
            validate_png(part.stream)
            verify_open(part.path, part.stream)
        except (OSError, p.Invalid):
            part.stream.close()
            self.shot_parts.pop(number, None)
            self.shot_results[number] = "error"
            self.record({"type": "shot_error", "time_ms": self.clock(), "number": number,
                         "detail": "写真の内容を確かめられませんでした。"})
            raise
        part.stream.close()
        name = f"{number:02d}.png"
        target = p.local_file(self.shots, name)
        p.require(not target.exists(), "同じ番号の写真がすでにあります")
        os.rename(part.path, target)
        self.shot_parts.pop(number)
        self.shot_results[number] = "saved"
        self.record({"type": "shot_saved", "time_ms": self.clock(), "capture_ms": part.capture_ms,
                     "number": number, "file": "shots/" + name, "bytes": part.size})

    def shot_error(self, msg):
        p.fields(msg, "type number detail")
        number = msg["number"]
        self.verify_shot_number(number)
        detail = p.text(msg["detail"], 500)
        part = self.shot_parts.pop(number, None)
        if part:
            part.stream.close()
        self.shot_results[number] = "error"
        self.record({"type": "shot_error", "time_ms": self.clock(), "number": number, "detail": detail})

    def complete_shots(self):
        for number in list(self.active_points):
            if number not in self.shot_results:
                detail = ("写真が最後まで届きませんでした。" if number in self.shot_parts
                          else "写真の到着を確認できませんでした。")
                self.shot_error({"type": "shot_error", "number": number, "detail": detail})

    def close_capture(self, **updates):
        results = list(self.shot_results.values())
        self.metadata.update(audio_chunks=self.audio_index, audio_bytes=self.audio_bytes,
                             points=len(self.active_points), photo_bytes=self.shot_bytes,
                             recorded_events=self.user_event_count, photos_saved=results.count("saved"),
                             photo_errors=results.count("error"), **updates)
        try:
            self.save_metadata()
        finally:
            self.close_files()

    def close_files(self):
        for part in self.shot_parts.values():
            part.stream.close()
        self.files.close()

    def finish(self, msg):
        p.fields(msg, "type ended_ms reason" + (" audio_problem" if "audio_problem" in msg else ""))
        ended = p.integer(msg["ended_ms"], self.metadata["started_ms"])
        reason = p.text(msg["reason"], 100)
        if "audio_problem" in msg:
            # 拡張機能が、声の最後の小分けを送れなかったと知らせてきた。
            self.metadata["audio_problem"] = p.text(msg["audio_problem"], 300)
        self.complete_shots()
        self.patch_wav()
        status = "processing" if self.auto_process else "captured"
        try:
            self.close_capture(status=status, ended_ms=ended, end_reason=reason)
        except BaseException:
            # 締めを保存できなかった。接続が切れたときに「途中で切れた」として保存し直す。
            self.metadata["status"] = "recording"
            raise
        base = {"id": self.id, "folder": str(self.directory)}
        if not self.auto_process:
            return {**base, "status": "captured"}
        try:
            pid = start_processor(self.directory)
        except (OSError, p.Invalid) as exc:
            return {**base, **self.record_launch_failure(exc)}
        return {**base, "status": "processing", "pid": pid}

    def record_launch_failure(self, error):
        try:
            with session_lock(self.directory):
                self.metadata.update(status="needs_processing", processing_error=str(error))
                self.save_metadata()
        except p.Invalid:
            return {"status": "processing"}
        return {"status": "needs_processing", "notice": "声と写真は保存しました。文字起こしは再処理してください。"}

    def interrupt(self):
        if self.metadata["status"] != "recording":
            self.close_files()
            return
        try:
            if not self.damaged:
                self.complete_shots()
                self.patch_wav()
        except Exception:  # 閉じたファイルへの書き込み (ValueError) も含めて、記録の欠けとして扱う
            self.damaged = True
        self.close_capture(status="needs_recovery" if self.damaged else "interrupted",
                           ended_ms=max(self.metadata["started_ms"], self.clock()), end_reason="connection_closed")


def start_processor(directory):
    command = [sys.executable, "-X", "utf8", "-B", str(HERE / "process_session.py"), str(directory)]
    log_path = p.local_file(directory, "processing.log")
    try:
        log = open_file(log_path, "xb")
    except FileExistsError:
        log = open_file(log_path, "r+b")
    with log:
        log.seek(0, os.SEEK_END)
        options = dict(stdin=subprocess.DEVNULL, stdout=log, stderr=subprocess.STDOUT,
                       close_fds=True, cwd=HERE)
        if os.name == "nt":
            flags = (subprocess.DETACHED_PROCESS | subprocess.CREATE_NEW_PROCESS_GROUP
                     | subprocess.CREATE_BREAKAWAY_FROM_JOB)
            return subprocess.Popen(command, creationflags=flags, **options).pid
        return subprocess.Popen(command, start_new_session=True, **options).pid


ONE_SHOT = ("ping", "list", "wait", "open", "locate", "reprocess", "trash", "label", "fixes_get", "fixes_set")


def one_shot(msg, config):
    """録音の外で 1 件だけ答える問い合わせ。"""
    kind = msg.get("type")
    root = output_root(config)
    if kind == "ping":
        p.fields(msg, "type")
        return {"version": p.VERSION, "root": str(root)}
    if kind == "list":
        p.fields(msg, "type")
        return {"root": str(root), "sessions": catalog.list_sessions(root)}
    if kind == "wait":
        p.fields(msg, "type id timeout_s")
        timeout = p.integer(msg["timeout_s"], 0, MAX_WAIT_S)
        return {"session": catalog.wait(root, msg["id"], timeout)}
    if kind == "open":
        p.fields(msg, "type id")
        folder = catalog.session_folder(root, msg["id"])
        if os.name == "nt":
            os.startfile(folder)  # noqa: S606 (保存先の直下の 1 回分のフォルダだけを開く)
        return {"opened": str(folder)}
    if kind == "locate":
        # 一覧の「見返し」などは、パスを受け取らず、回の番号と種類から受け手が場所を決める。
        p.fields(msg, "type id what")
        return {"path": str(catalog.output_path(root, msg["id"], msg["what"]))}
    if kind == "reprocess":
        p.fields(msg, "type id")
        folder = catalog.session_folder(root, msg["id"])
        catalog.claim_for_reprocess(folder)
        try:
            pid = start_processor(folder)
        except OSError as exc:
            catalog.release_claim(folder, f"書き起こしを始められませんでした: {exc}")
            raise
        return {"id": folder.name, "status": "processing", "pid": pid}
    if kind in ("trash", "label", "fixes_get", "fixes_set"):
        from host import manage

        if kind == "trash":
            p.fields(msg, "type id")
            folder = catalog.session_folder(root, msg["id"])
            manage.move_to_trash(folder)
            return {"id": folder.name, "trashed": True}
        if kind == "label":
            p.fields(msg, "type id name memo")
            folder = catalog.session_folder(root, msg["id"])
            return {"id": folder.name, **manage.save_label(folder, msg["name"], msg["memo"])}
        if kind == "fixes_get":
            p.fields(msg, "type id")
            return manage.fixes_view(catalog.session_folder(root, msg["id"]))
        p.fields(msg, "type id fixes")
        return manage.save_fixes(catalog.session_folder(root, msg["id"]), msg["fixes"])
    raise p.Invalid("受け取れない種類です")


def serve(reader, writer, config):
    session = None
    first = True
    try:
        while True:
            try:
                msg = p.read_frame(reader)
            except p.Invalid as exc:
                p.write_frame(writer, {"ok": False, "error": str(exc), "code": exc.code})
                break
            if msg is None:
                break
            kind = msg.get("type")
            try:
                if first and kind in ONE_SHOT:
                    p.write_frame(writer, {"ok": True, **one_shot(msg, config)})
                    break
                first = False
                if kind == "start":
                    p.require(session is None, "録音はすでに始まっています")
                    settings, root = read_config(config)
                    auto_process = settings.get("auto_process", True)
                    p.require(type(auto_process) is bool, "自動処理の指定を確認してください")
                    session = Session(root, msg, auto_process)
                    result = {"id": session.id, "folder": str(session.directory), "version": p.VERSION}
                else:
                    p.require(session is not None and session.metadata["status"] == "recording",
                              "録音は始まっていません")
                    if session.damaged:
                        raise OSError("直前の保存位置を復元できなかったため、追記を止めました。")
                    result = {}
                    if kind == "event":
                        session.store_event(msg)
                    elif kind == "audio":
                        result = session.store_audio(msg)
                    elif kind == "shot":
                        session.store_shot(msg)
                    elif kind == "shot_error":
                        session.shot_error(msg)
                    elif kind == "stop":
                        result = session.finish(msg)
                    else:
                        raise p.Invalid("受け取れない種類です")
                p.write_frame(writer, {"ok": True, **result})
            except p.Invalid as exc:
                p.write_frame(writer, {"ok": False, "error": str(exc), "code": exc.code})
            except (ValueError, OSError, KeyError, OverflowError, struct.error) as exc:
                print(repr(exc), file=sys.stderr, flush=True)
                p.write_frame(writer, {"ok": False, "error": "受け手の保存状態を確認してください", "code": "storage"})
    except (BrokenPipeError, OSError):
        pass
    finally:
        if session is not None:
            try:
                session.interrupt()
            except Exception as exc:  # 最後の片付けでは、どの失敗でもファイルを閉じて終える
                print(repr(exc), file=sys.stderr, flush=True)
                session.close_files()


def main():
    if os.name == "nt":
        import msvcrt
        msvcrt.setmode(sys.stdin.fileno(), os.O_BINARY)
        msvcrt.setmode(sys.stdout.fileno(), os.O_BINARY)
    serve(sys.stdin.buffer, sys.stdout.buffer, config_path())


if __name__ == "__main__":
    main()
