"""拡張機能と受け手のあいだの通信の形 (第 2 版)。

拡張機能から届く値は信用せず、ここで型・長さ・範囲を確かめてから保存する。
"""
import base64
import binascii
import json
import math
import stat
import struct
from pathlib import Path

VERSION = 2
MAX_FRAME = 1024 * 1024
MAX_CHUNK = 512 * 1024
MAX_SHOT = 32 * 1024 * 1024
MAX_AUDIO = 256 * 1024 * 1024

STYLE_KEYS = ("fontSize", "fontWeight", "color", "backgroundColor", "padding", "margin",
              "borderRadius", "lineHeight")
BRIEF_KEYS = ("text", "role", "tag", "selector", "rect", "source", "heading")
FULL_KEYS = BRIEF_KEYS + ("style", "html", "label")
OPTIONAL_FULL_KEYS = ("context",)   # 12/10 に足した項目。前の記録には無い
POINT_VIA = ("click", "alt_click", "point", "box", "trace")   # point: 「指すだけ」でのクリック
SHAPE_VIA = {"box": "rect", "trace": "stroke"}   # 囲んだ範囲・なぞった線 (12/10 に足した。shape を必ず持つ)
LINE_KEYS = ("text", "rect", "selector", "tag", "source", "indent", "font_size")
ITEM_KEYS = ("tag", "role", "text", "selector", "rect")
SHAPE_LINES_MAX = 80
SHAPE_ITEMS_MAX = 12
STROKE_POINTS_MAX = 400
TRACED_MAX = 20


class Invalid(ValueError):
    def __init__(self, message, *, code="invalid"):
        super().__init__(message)
        self.code = code


def require(condition, message):
    if not condition:
        raise Invalid(message)


def fields(obj, keys):
    expected = set(keys.split()) if isinstance(keys, str) else set(keys)
    require(type(obj) is dict and obj.keys() == expected, "項目が規定と異なります")
    return obj


def integer(value, minimum=0, maximum=2**53 - 1):
    require(type(value) is int and minimum <= value <= maximum, "整数が範囲外です")
    return value


def number(value):
    require(type(value) in (int, float) and -100_000_000 <= value <= 100_000_000
            and math.isfinite(value), "数が範囲外です")
    return value


def text(value, limit=4096):
    require(type(value) is str and len(value) <= limit, "文字列が範囲外です")
    try:
        value.encode("utf-8")
    except UnicodeEncodeError as exc:
        raise Invalid("文字の区切りが異なります") from exc
    return value


def read_frame(stream):
    header = stream.read(4)
    if not header:
        return None
    require(len(header) == 4, "長さの先頭が途中で切れました")
    size, = struct.unpack("<I", header)
    require(0 < size <= MAX_FRAME, "1 通の上限は 1 MiB です")
    body = stream.read(size)
    require(len(body) == size, "本文が途中で切れました")
    try:
        message = json.loads(body.decode("utf-8"))
    except (ValueError, RecursionError) as exc:
        raise Invalid("JSON が壊れています") from exc
    require(isinstance(message, dict), "JSON の最上位はオブジェクトです")
    return message


def write_frame(stream, obj):
    data = json_bytes(obj)
    stream.write(struct.pack("<I", len(data)))
    stream.write(data)
    stream.flush()


def json_bytes(obj):
    return json.dumps(obj, ensure_ascii=False, allow_nan=False).encode("utf-8")


def chunk(value):
    text(value, 4 * ((MAX_CHUNK + 2) // 3))
    try:
        data = base64.b64decode(value, validate=True)
    except (binascii.Error, ValueError) as exc:
        raise Invalid("音声または写真に壊れたデータがあります") from exc
    require(0 < len(data) <= MAX_CHUNK, "小分けの上限は 512 KiB です")
    return data


def page(obj):
    fields(obj, "url title")
    text(obj["url"], 8192)
    text(obj["title"], 500)


def viewport(obj):
    fields(obj, "width height dpr scroll_x scroll_y")
    integer(obj["width"], 1, 32768)
    integer(obj["height"], 1, 32768)
    require(0 < number(obj["dpr"]) <= 16, "表示倍率が範囲外です")
    number(obj["scroll_x"])
    number(obj["scroll_y"])


def rect(values):
    require(type(values) is list and len(values) == 4, "位置は 4 個の数です")
    for value in values:
        number(value)
    require(min(values[2:]) >= 0, "幅と高さが負です")


def pair(values):
    require(type(values) is list and len(values) == 2, "点には 2 個の座標が必要です")
    for value in values:
        number(value)


def element(obj, full=False):
    if full and type(obj) is dict and "context" in obj:
        fields(obj, FULL_KEYS + OPTIONAL_FULL_KEYS)
        text(obj["context"], 500)
    else:
        fields(obj, FULL_KEYS if full else BRIEF_KEYS)
    for key in ("text", "role", "tag", "selector", "source", "heading"):
        text(obj[key], 1000)
    rect(obj["rect"])
    if not full:
        return
    text(obj["html"], 1000)
    text(obj["label"], 500)
    fields(obj["style"], STYLE_KEYS)
    for value in obj["style"].values():
        text(value, 200)


def listed(values, limit, message):
    require(type(values) is list and len(values) <= limit, message)
    return values


def shape(obj, via):
    """囲んだ範囲 (rect)・なぞった線 (stroke) と、その中の行・図・線の上の文字。"""
    kind = SHAPE_VIA[via]
    fields(obj, "kind rect duration_ms lines items" + (" points traced" if kind == "stroke" else ""))
    require(obj["kind"] == kind, "囲み・なぞりの種類が異なります")
    rect(obj["rect"])
    integer(obj["duration_ms"], 0, 3_600_000)
    for line in listed(obj["lines"], SHAPE_LINES_MAX, "範囲の中の行が多すぎます"):
        fields(line, LINE_KEYS)
        text(line["text"], 300)
        rect(line["rect"])
        text(line["selector"], 1000)
        text(line["tag"], 40)
        text(line["source"], 400)
        text(line["indent"], 300)
        text(line["font_size"], 40)
    for item in listed(obj["items"], SHAPE_ITEMS_MAX, "範囲の中の図が多すぎます"):
        fields(item, ITEM_KEYS)
        text(item["tag"], 40)
        text(item["role"], 40)
        text(item["text"], 200)
        text(item["selector"], 1000)
        rect(item["rect"])
    if kind == "stroke":
        points = listed(obj["points"], STROKE_POINTS_MAX, "線の点が多すぎます")
        require(len(points) >= 2, "線には 2 個以上の点が必要です")
        for value in points:
            pair(value)
        for value in listed(obj["traced"], TRACED_MAX, "線の上の文字が多すぎます"):
            text(value, 300)


EVENT_FIELDS = {
    "point": "type time_ms number page target point viewport via",
    "hover": "type time_ms page target point",
    "undo": "type time_ms number",
    "navigation": "type time_ms page heading",
}


def event(obj):
    require(type(obj) is dict, "操作の型が異なります")
    kind = obj.get("type")
    require(type(kind) is str and kind in EVENT_FIELDS, "記録できない操作です")
    keys = EVENT_FIELDS[kind]
    if kind == "point":
        require(obj.get("via") in POINT_VIA, "指した操作の種類が異なります")
        if obj["via"] in SHAPE_VIA:
            keys += " shape"
    fields(obj, keys)
    integer(obj["time_ms"])
    if kind in ("point", "undo"):
        integer(obj["number"], 1, 100_000)
    if kind in ("point", "hover", "navigation"):
        page(obj["page"])
    if kind in ("point", "hover"):
        element(obj["target"], full=kind == "point")
        pair(obj["point"])
    if kind == "point":
        viewport(obj["viewport"])
        if obj["via"] in SHAPE_VIA:
            shape(obj["shape"], obj["via"])
    if kind == "navigation":
        text(obj["heading"], 500)


def local_file(directory: Path, name: str):
    require(Path(name).name == name and name not in ("", ".", ".."), "ファイル名が異なります")
    path = directory / name
    try:
        info = path.lstat()
    except FileNotFoundError:
        return path
    reparse = getattr(info, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0)
    require(not stat.S_ISLNK(info.st_mode) and not reparse, "保存先の外を指すファイルは使えません")
    require(not stat.S_ISREG(info.st_mode) or info.st_nlink == 1, "複数の名前を持つファイルは使えません")
    return path


def atomic_text(path, data):
    # 完成した本文をまとめて見えるようにする。
    from time import sleep
    from uuid import uuid4

    from host.storage import open_file

    pending = local_file(path.parent, "." + path.name + "." + uuid4().hex + ".part")
    with open_file(pending, "xb") as stream:
        stream.write(data.encode("utf-8") if isinstance(data, str) else data)
    for attempt in range(10):
        try:
            local_file(path.parent, path.name)
            pending.replace(path)
            return
        except PermissionError:
            if attempt == 9:
                raise
            # Windows で並行して記録を読む短い間だけ待つ。
            sleep(0.02)


def save_json(path, obj):
    atomic_text(path, json.dumps(obj, ensure_ascii=False, allow_nan=False, indent=2) + "\n")
