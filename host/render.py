"""1 回分の記録から、AI に渡す 指摘.md と人が見る 見返し.html を作る (第 2 版)。"""
import base64
import hashlib
import json
import re
from datetime import datetime, timezone
from functools import lru_cache
from html import escape
from pathlib import Path
from urllib.parse import unquote, urlsplit
from urllib.request import url2pathname

from host.transcribe import homophones, text_hits

ROLES = {
    "button": "ボタン", "link": "リンク", "heading": "見出し", "row": "行", "columnheader": "列の見出し",
    "rowheader": "行の見出し", "cell": "セル", "table": "表", "tab": "タブ", "textbox": "入力欄",
    "searchbox": "検索欄", "img": "画像", "checkbox": "チェック欄", "radio": "選択肢", "combobox": "選択欄",
    "listbox": "選択欄", "option": "選択肢", "listitem": "項目", "list": "一覧", "menuitem": "メニュー",
    "menu": "メニュー", "navigation": "ナビ", "dialog": "ダイアログ", "paragraph": "段落", "figure": "図",
    "switch": "切り替え", "slider": "つまみ", "progressbar": "進み具合", "status": "状態の表示",
    "banner": "上部", "contentinfo": "下部", "main": "本文", "region": "区画", "article": "記事",
}
TAGS = {"div": "枠", "span": "文字", "p": "段落", "section": "区画", "svg": "図", "canvas": "図",
        "label": "ラベル", "pre": "コード", "code": "コード", "body": "ページ全体", "html": "ページ全体"}
DEICTIC = ("ここ", "これ", "この", "こっち", "こちら", "そこ", "あそこ")
# 「ここ」「これ」で始まっても、物を指していない言い方。
NOT_POINTING = ("これから", "これまで", "このあと", "この後", "この前", "このまま", "このように", "この間",
                "そこで", "そこから", "こちらこそ", "これより")
END_REASONS = {"silence": "無音が 5 分続いたため、自動で止めました。", "limit": "60 分たったため、自動で止めました。",
               "tab_closed": "録音中のタブを閉じたため止めました。", "error": "録音の途中で問題が起きたため止めました。",
               "connection_closed": "受け手との接続が切れたため止まりました。"}
POINT_BEFORE_MS = 2_500   # クリックしてから「ここ」と言うまで (5 秒に広げると、次の話題の「ここ」を前のクリックへ誤って結ぶ)
POINT_AFTER_MS = 2_000
HOVER_AFTER_MS = 500
HOVER_BEFORE_MS = 8_000
SPEECH_BEFORE_MS = 3_000
SPEECH_AFTER_MS = 12_000
SENTENCE_END = ("。", "？", "！", "?", "!")
SOURCE_SUFFIXES = (".html", ".htm", ".xhtml", ".svg")
SOURCE_MAX_BYTES = 8 * 1024 * 1024


def mark(number):
    return chr(0x245F + number) if 1 <= number <= 20 else f"({number})"


def clock(ms, start):
    delta = max(0, ms - start)
    seconds = delta // 1000
    return f"{seconds // 60:02d}:{seconds % 60:02d}"


def plain(value, limit=None):
    result = " ".join(str(value or "").split())
    if limit and len(result) > limit:
        result = result[:limit - 1] + "…"
    return result


def md(value, limit=None):
    """Markdown の書式として読まれないよう、記号を逃がす。"""
    result = plain(value, limit)
    for char in ("\\", "`", "*", "_", "[", "]", "<", ">", "|"):
        result = result.replace(char, "\\" + char)
    return result


def code(value, limit=None):
    result = plain(value, limit).replace("`", "'")
    return f"`{result}`" if result else ""


def role_name(target):
    role = target.get("role") or ""
    return ROLES.get(role) or TAGS.get(target.get("tag") or "", "") or role or target.get("tag") or "部品"


def describe(target, limit=40):
    name = plain(target.get("text") or target.get("label"), limit)
    kind = role_name(target)
    return f"「{name}」{kind}" if name else kind


VERBS = {"alt_click": "指した (Alt+クリック)", "point": "指した", "box": "囲んだ", "trace": "なぞった"}


def point_name(point, limit=40):
    """指摘の呼び名。クリックは部品の名前、囲み・なぞりは範囲の中身から付ける。"""
    shape = point.get("shape")
    if not shape:
        return describe(point["target"], limit)
    if shape["kind"] == "rect":
        lines = shape["lines"]
        first = plain(lines[0]["text"], limit) if lines else ""
        name = f"囲んだ範囲 ({len(lines)} 行)" if lines else "囲んだ範囲"
        return name + (f"「{first}」から" if first else "")
    traced = plain(" ".join(shape["traced"]), limit)
    return f"なぞった所「{traced}」" if traced else "なぞった線"


def point_span(point):
    """指していた間。囲み・なぞりは、押してから離すまで。"""
    shape = point.get("shape")
    return point["time_ms"], point["time_ms"] + (shape["duration_ms"] if shape else 0)


def away(point, when):
    """その時刻が、指していた間からどれだけ離れているか (間の中なら 0)。"""
    start, end = point_span(point)
    return start - when if when < start else when - end if when > end else 0


def is_near(point, when):
    start, end = point_span(point)
    return start - POINT_AFTER_MS <= when <= end + POINT_BEFORE_MS


# 「ここと、ここ」のように指示語を並べるつなぎ。並べた指示語は、近い指摘へ時刻の順に割り当てる。
# 読点だけでつないだときは、同じ指示語を繰り返したとき (「ここ、ここ」) だけを並べたとみる。
# 「ここ、この見出し」のような言い直しは、並べたとみない。
JOINERS = ("と", "とか", "や", "と、", "とか、", "や、")
COMMAS = ("、", ",")


def stroke_text(points):
    xs = [value[0] for value in points]
    ys = [value[1] for value in points]
    width, height = max(xs) - min(xs), max(ys) - min(ys)
    length = sum(((b[0] - a[0]) ** 2 + (b[1] - a[1]) ** 2) ** 0.5 for a, b in zip(points, points[1:]))
    shape = "縦の線" if height > 3 * width else "横の線" if width > 3 * height else "曲がった線・囲み"
    start, end = points[0], points[-1]
    return (f"{shape}・長さ {round(length)}px・{round(start[0])}, {round(start[1])} から "
            f"{round(end[0])}, {round(end[1])} へ")


def local_path(url):
    """file:/// の URL なら、この PC のファイルのパスを返す (種類を問わない)。"""
    try:
        parts = urlsplit(url or "")
    except ValueError:
        return None
    if parts.scheme != "file" or parts.netloc not in ("", "localhost"):
        return None
    return Path(url2pathname(unquote(parts.path)))


def app_name(page):
    """デスクトップのアプリで録った画面なら、アプリの名前 (app:WINWORD.EXE の WINWORD.EXE) を返す。"""
    url = page.get("url") or ""
    return url[4:] if url.startswith("app:") else ""


def is_app(point):
    return bool(app_name(point["page"]))


def where_text(page, limit=200):
    """画面の行の、URL かアプリの名前の部分。"""
    app = app_name(page)
    return f"(アプリ {code(app, 80)})" if app else code(page["url"], limit)


def local_file(url):
    """file:/// の URL で、元の行を照らせる種類 (HTML など) のファイルなら、そのパスを返す。"""
    path = local_path(url)
    return path if path and path.suffix.lower() in SOURCE_SUFFIXES else None


@lru_cache(maxsize=16)
def source_lines(path: Path):
    try:
        if not path.is_file() or path.stat().st_size > SOURCE_MAX_BYTES:
            return None
        return path.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return None


def source_place(page_url, target):
    """AI が出した HTML (file:///) で、指した部品が元のファイルの何行目かを探す。
    id が書いてあれば id で、なければ部品の文字で照らす。見つからなければ None。"""
    path = local_file(page_url)
    lines = source_lines(path) if path else None
    if not lines:
        return None
    found = re.match(r"#([A-Za-z][\w-]*)$", target.get("selector") or "")
    if found:
        pattern = re.compile(r"""\bid\s*=\s*["']?""" + re.escape(found.group(1)) + r"""(?:["'\s/>]|$)""")
        hits = [index + 1 for index, line in enumerate(lines) if pattern.search(line)]
        if len(hits) == 1:
            return {"file": str(path), "line": hits[0], "how": "id"}
    text = plain(target.get("text"))
    if 0 < len(text) < 4:
        # 短い文字 (「台割」など) は、タグに挟まれた形だけを探す。
        pattern = re.compile(r">\s*" + re.escape(text) + r"\s*<")
        hits = [index + 1 for index, line in enumerate(lines) if pattern.search(line)]
        if hits:
            return {"file": str(path), "line": hits[0], "how": "text", "others": hits[1:4]}
    elif len(text) >= 4:
        needle = text[:40]
        hits = [index + 1 for index, line in enumerate(lines) if needle in plain(line)]
        if not hits and len(needle) > 12:
            needle = needle[:12]
            hits = [index + 1 for index, line in enumerate(lines) if needle in plain(line)]
        if hits:
            return {"file": str(path), "line": hits[0], "how": "text", "others": hits[1:4]}
    return {"file": str(path), "line": None, "how": None}


def source_text(place):
    if not place:
        return ""
    if place["line"] is None:
        return f"{code(place['file'])} (該当の行は見つかりませんでした)"
    how = "id で照合" if place["how"] == "id" else "部品の文字で照合・推定"
    others = place.get("others") or []
    more = f"・ほかの候補 {'・'.join(str(line) for line in others)} 行目" if others else ""
    return f"{code(place['file'])} の {place['line']} 行目 ({how}{more})"


def started_text(session):
    started = datetime.fromtimestamp(session["started_ms"] / 1000, timezone.utc).astimezone()
    return started.strftime("%Y-%m-%d %H:%M")


def duration_text(session):
    ended = session.get("ended_ms") or session["started_ms"]
    seconds = max(0, ended - session["started_ms"]) // 1000
    return f"{seconds // 60}分{seconds % 60:02d}秒" if seconds >= 60 else f"{seconds}秒"


def load_fixes(folder: Path) -> list:
    """記録の一覧で直した聞き違い ([聞こえた語, 正しい語] の組)。読めない・形が違うときは無し。"""
    try:
        data = json.loads((Path(folder) / "fixes.json").read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return []
    if not isinstance(data, list):
        return []
    return [[heard, right] for pair in data if isinstance(pair, list) and len(pair) == 2
            for heard, right in [pair] if isinstance(heard, str) and isinstance(right, str) and heard]


class Record:
    """events.jsonl の行を、指した物・カーソル・画面の移動に分けて持つ。"""

    def __init__(self, folder: Path, session: dict, rows: list, transcript: dict, zooms: dict):
        self.folder = folder
        self.session = session
        self.start = session["started_ms"]
        self.transcript = transcript
        self.zooms = zooms
        undone = {row["number"] for row in rows if row["type"] == "undo"}
        self.points = [row for row in rows if row["type"] == "point" and row["number"] not in undone]
        self.undos = [row for row in rows if row["type"] == "undo"]
        self.hovers = [row for row in rows if row["type"] == "hover"]
        self.navigations = [row for row in rows if row["type"] == "navigation"]
        self.shots = {row["number"]: row for row in rows if row["type"] in ("shot_saved", "shot_error")}
        self.limit_reached = any(row["type"] == "recording_limit" for row in rows)
        self.fixes = load_fixes(folder)

    def fix(self, text: str) -> str:
        """一覧で直した聞き違いを当てる (書き起こしのファイルはそのまま残す)。
        〔→①〕〔カーソル: …〕の注記の中は書き換えない (指し先の印を壊さないため)。"""
        if not self.fixes:
            return text
        parts = re.split(r"(〔[^〔〕]*〕)", text)
        for index in range(0, len(parts), 2):
            for heard, right in self.fixes:
                parts[index] = parts[index].replace(heard, right)
        return "".join(parts)

    def shot_path(self, number):
        row = self.shots.get(number)
        if row and row["type"] == "shot_saved" and (self.folder / Path(row["file"])).is_file():
            return self.folder / Path(row["file"])
        return None

    def shot_problem(self, number):
        row = self.shots.get(number)
        if row is None:
            return "写真の記録がありません。"
        if row["type"] == "shot_saved" and not (self.folder / Path(row["file"])).is_file():
            return "写真のファイルが見つかりません。"
        return row["detail"] if row["type"] == "shot_error" else None

    def shot_delay(self, point):
        """押してから (囲み・なぞりは離してから) 写真を撮るまでの秒数。遅れたときは、画面が変わった後の写真のことがある。"""
        row = self.shots.get(point["number"])
        if not row or row["type"] != "shot_saved":
            return None
        return max(0, row["capture_ms"] - point_span(point)[1]) / 1000

    def pointer_at(self, when):
        """その時刻に指していた物。近いクリックを先に、なければ止めていたカーソルを返す。
        囲み・なぞりは、描いている間ずっと指していたものとして扱う。"""
        near = [point for point in self.points if is_near(point, when)]
        if near:
            point = min(near, key=lambda item: away(item, when))
            return "point", point
        resting = [hover for hover in self.hovers
                   if when - HOVER_BEFORE_MS <= hover["time_ms"] <= when + HOVER_AFTER_MS]
        clicked_after = [point["time_ms"] for point in self.points if point["time_ms"] <= when + HOVER_AFTER_MS]
        if resting:
            hover = max(resting, key=lambda item: item["time_ms"])
            # カーソルを止めた後にクリックしていれば、カーソルの記録は古い。
            if not clicked_after or max(clicked_after) < hover["time_ms"]:
                return "hover", hover
        return None

    @staticmethod
    def deictic_indices(words):
        found = []
        for index, word in enumerate(words):
            token = plain(word["text"])
            if not token.startswith(DEICTIC) or not isinstance(word.get("start_ms"), int):
                continue
            ahead = plain("".join(item["text"] for item in words[index:index + 3]))
            if not ahead.startswith(NOT_POINTING):
                found.append(index)
        return found

    def enumerations(self, words, indices):
        """「ここと、ここ」のように並べた指示語を、近い指摘へ時刻の順に割り当てる (比べる指摘のため)。
        近い指摘が指示語の数より少ないときは割り当てず、ふつうの結び方 (いちばん近い物) に任せる。"""
        def stem_of(value):
            return next((item for item in sorted(DEICTIC, key=len, reverse=True) if value.startswith(item)), "")

        chains, chain = [], indices[:1]
        for previous, current in zip(indices, indices[1:]):
            between = plain("".join(word["text"] for word in words[previous:current]))
            stem = stem_of(between)
            rest = between[len(stem):].strip()
            if rest in JOINERS or (rest in COMMAS and stem_of(plain(words[current]["text"])) == stem):
                chain.append(current)
            else:
                chains.append(chain)
                chain = [current]
        chains.append(chain)
        chosen = {}
        for chain in chains:
            if len(chain) < 2:
                continue
            times = [words[index]["start_ms"] for index in chain]
            near = sorted({point["number"]: point for when in times for point in self.points
                           if is_near(point, when)}.values(), key=lambda point: point["time_ms"])
            if len(near) < len(chain):
                continue
            size = len(chain)
            best = min(range(len(near) - size + 1),
                       key=lambda first: sum(away(near[first + k], times[k]) for k in range(size)))
            for k, index in enumerate(chain):
                chosen[index] = near[best + k]
        return chosen

    def annotate(self, segment):
        """「ここ」「これ」などの直後に、そのとき指していた物を書き添える。
        結べなかった指示語は ("loose", None) として used に入れる (どの指摘の話か分からない印)。"""
        words = segment.get("words") or []
        if not words:
            return self.fix(plain(segment["text"])), []
        indices = self.deictic_indices(words)
        listed = self.enumerations(words, indices) if len(indices) > 1 else {}
        pieces, used, last = [], [], None
        for index, word in enumerate(words):
            pieces.append(word["text"])
            if index not in indices:
                continue
            found = ("point", listed[index]) if index in listed else self.pointer_at(word["start_ms"])
            if not found:
                used.append(("loose", None))
                continue
            kind, row = found
            key = (kind, row.get("number") or row["time_ms"])
            if key == last:
                continue
            last = key
            used.append(found)
            if kind == "point":
                pieces.append(f"〔→{mark(row['number'])}〕")
            else:
                pieces.append(f"〔カーソル: {describe(row['target'], 24)}〕")
        return self.fix(plain("".join(pieces))), used

    def sentences(self):
        """書き起こしを文に分ける。文ごとに、始まりの時刻・指示語の注記つきの文・注記で結んだ番号を持つ。"""
        found = []
        for segment in self.transcript.get("segments", []):
            words = segment.get("words") or []
            chunks = []
            if words:
                chunk = []
                for word in words:
                    chunk.append(word)
                    if plain(word["text"]).endswith(SENTENCE_END):
                        chunks.append(chunk)
                        chunk = []
                if chunk:
                    chunks.append(chunk)
            for chunk in chunks or [None]:
                part = segment if chunk is None else {
                    "text": "".join(word["text"] for word in chunk), "words": chunk,
                    "start_ms": next((word["start_ms"] for word in chunk if isinstance(word.get("start_ms"), int)),
                                     segment["start_ms"])}
                text, used = self.annotate(part)
                if text:
                    found.append({"start_ms": part["start_ms"], "text": text,
                                  "points": [row["number"] for kind, row in used if kind == "point"],
                                  "elsewhere": any(kind in ("hover", "loose") for kind, _ in used)})
        return found

    def speech_by_point(self):
        """指摘ごとの「そのとき言ったこと」。文の単位で分け、語の途中で切らない。
        「ここ」「これ」で指した文はその番号へ、指示語の無い文は時間の範囲で近い指摘へ入れる。
        クリック以外 (カーソル・結べない物) を「ここ」と指した文は、どの指摘にも入れず「流れ」にだけ残す。"""
        ranges = list(self.windows())
        result = {point["number"]: [] for point, _ in ranges}
        for sentence in self.sentences():
            targets = [number for number in sentence["points"] if number in result]
            if not targets and not sentence["elsewhere"]:
                targets = [point["number"] for point, (lower, upper) in ranges
                           if lower <= sentence["start_ms"] < upper][:1]
            for number in dict.fromkeys(targets):
                result[number].append(sentence["text"])
        return {number: " ".join(texts) for number, texts in result.items()}

    def windows(self):
        """指摘ごとの声の範囲。指す少し前から、次に指す少し前まで (前後の指摘と重ねない)。"""
        ordered = sorted(self.points, key=lambda row: row["time_ms"])
        lowers = []
        for index, point in enumerate(ordered):
            when = point["time_ms"]
            before = SPEECH_BEFORE_MS if not index else min(SPEECH_BEFORE_MS, (when - ordered[index - 1]["time_ms"]) // 3)
            lowers.append(when - before)
        for index, point in enumerate(ordered):
            upper = lowers[index + 1] if index + 1 < len(ordered) else point["time_ms"] + SPEECH_AFTER_MS
            yield point, (lowers[index], upper)

    def notes(self):
        """欠けや失敗を、読む人が気づけるように並べる。"""
        session = self.session
        found = []
        if session.get("end_reason") == "connection_closed":
            found.append("録音が途中で切れました。保存できた所までで作っています。")
        if session.get("transcribe_error"):
            found.append("書き起こしに失敗しました: " + plain(session["transcribe_error"], 200))
        if not session.get("audio_bytes_found"):
            found.append("声が保存されていません。")
        if session.get("audio_problem"):
            found.append("声の最後の部分を保存できなかった見込みがあります: " + plain(session["audio_problem"], 200))
        if session.get("audio_bytes") not in (None, session.get("audio_bytes_found")):
            found.append(f"声の量が受領の記録と違います (記録 {session.get('audio_bytes')} バイト・"
                         f"実物 {session.get('audio_bytes_found')} バイト)。")
        for point in self.points:
            problem = self.shot_problem(point["number"])
            if problem:
                found.append(f"{mark(point['number'])} の写真: {plain(problem, 120)}")
        for issue in session.get("event_read_issues", []):
            found.append(f"操作記録の {issue['line']} 行目を読めませんでした: {plain(issue['detail'], 120)}")
        if self.limit_reached:
            found.append("操作記録が上限に達しました。それ以降の声は保存されています。")
        return found


def timeline_rows(record: Record):
    start = record.start
    items = []
    for segment in record.transcript.get("segments", []):
        text, _ = record.annotate(segment)
        if text:
            items.append((segment["start_ms"], 1, f"{clock(segment['start_ms'], start)}　{md(text)}"))
    for point in record.points:
        shot = record.shot_path(point["number"])
        photo = f" — 写真 {code(shot)}" if shot else ""
        verb = VERBS.get(point["via"], "クリック")
        items.append((point["time_ms"], 0, f"**{mark(point['number'])} {clock(point['time_ms'], start)} {verb}**"
                                           f" {md(point_name(point))}{photo}"))
    for row in record.undos:
        items.append((row["time_ms"], 0, f"（{clock(row['time_ms'], start)} {mark(row['number'])} を取り消し）"))
    for row in record.navigations:
        heading = f"「{md(row['heading'], 60)}」" if row["heading"] else ""
        title = md(row["page"]["title"], 60)
        items.append((row["time_ms"], 0, f"— {clock(row['time_ms'], start)} 画面: {heading or title}"
                                         f" {where_text(row['page'], 160)}"))
    return [text for _, _, text in sorted(items, key=lambda item: (item[0], item[1]))]


STYLE_DEFAULTS = {"0px", "0px 0px", "0px 0px 0px 0px", "normal", "none", "rgba(0, 0, 0, 0)", "transparent"}


def style_text(style):
    """見た目の値。初期値のままの項目 (余白 0・角の丸み 0・太さ 400 など) は省く。"""
    labels = (("fontSize", "文字"), ("fontWeight", "太さ"), ("color", "色"), ("backgroundColor", "背景"),
              ("padding", "内側の余白"), ("margin", "外側の余白"), ("borderRadius", "角の丸み"),
              ("lineHeight", "行の高さ"))
    shown = []
    for key, label in labels:
        value = style.get(key)
        if not value or value in STYLE_DEFAULTS or (key == "fontWeight" and value == "400"):
            continue
        shown.append(f"{label} {value}")
    return "・".join(shown)


def point_details(record: Record):
    start = record.start
    blocks = []
    speech_of = record.speech_by_point()
    for point, _ in record.windows():
        target = point["target"]
        number = point["number"]
        lines = [f"### {mark(number)} {md(point_name(point, 60))} — {clock(point['time_ms'], start)}", ""]
        shot = record.shot_path(number)
        zoom = record.zooms.get(number)
        if shot:
            delay = record.shot_delay(point)
            pressed = "離してから" if point.get("shape") else "押してから"
            late = f"（{pressed} {delay:.1f} 秒後の画面）" if delay is not None and delay >= 1.0 else ""
            lines.append(f"- 写真: {code(shot)}" + (f"（拡大: {code(zoom)}）" if zoom else "") + late)
        else:
            lines.append(f"- 写真: なし ({md(record.shot_problem(number) or '', 120)})")
        heading = f"・見出し「{md(target['heading'], 60)}」" if target["heading"] else ""
        lines.append(f"- 画面: {md(point['page']['title'], 80)}{heading} {where_text(point['page'])}")
        if point.get("shape"):
            lines += shape_details(point)
            speech = speech_of.get(number, "")
            lines.append(f"- そのとき言ったこと: {md(speech) if speech else '(声なし)'}")
            blocks.append("\n".join(lines))
            continue
        where = f"- 場所: {code(target['selector'], 300)}"
        if target["source"]:
            where += f" ／ 元のファイル: {code(target['source'], 200)}"
        lines.append(where)
        place = source_place(point["page"]["url"], target)
        if place:
            lines.append(f"- 元のファイル: {source_text(place)}")
        if target["html"]:
            lines.append(f"- HTML: {code(target['html'], 300)}")
        if target["text"] and len(plain(target["text"])) > 40:
            lines.append(f"- 文字: {md(target['text'], 300)}")
        if target.get("label"):
            lines.append(f"- ラベル: {md(target['label'], 200)}")
        if target.get("context"):
            lines.append(f"- 同じ行・カードの文字: {md(target['context'], 200)}")
        style = style_text(target["style"])
        if style:
            lines.append(f"- 見た目: {md(style)}")
        x, y, w, h = (round(value) for value in target["rect"])
        scrolled = round(point["viewport"].get("scroll_y") or 0)
        page_top = f"・ページの上端から {scrolled + y}px" if scrolled > 0 else ""
        lines.append(f"- 大きさと位置: 幅 {w}・高さ {h}・左 {x}・上 {y}{page_top} (画面 {point['viewport']['width']}×"
                     f"{point['viewport']['height']}・押した点 {round(point['point'][0])}, {round(point['point'][1])})")
        speech = speech_of.get(number, "")
        lines.append(f"- そのとき言ったこと: {md(speech) if speech else '(声なし)'}")
        blocks.append("\n".join(lines))
    return blocks


def cell(value, limit):
    """表の 1 マス。| と改行で表が崩れないようにする。"""
    return md(value, limit) or "—"


def cell_code(value, limit):
    result = code(value, limit).replace("|", "\\|")
    return result or "—"


PDF_LEFT = re.compile(r"^PDF \d+ ページ・左から (-?[\d.]+) mm")


def line_lefts(point):
    """範囲の中の行の左端 (ページの左からの位置) と、いちばん左の行との差を、表に書く字で返す。
    PDF の行は、表示の倍率で px が変わるので、PDF のページの左からの mm で書く。"""
    rows = point["shape"]["lines"]
    found = [PDF_LEFT.match(row["indent"]) for row in rows]
    if is_pdf(point):
        lefts = [float(match.group(1)) for match in found]
        base = min(lefts)
        return [(f"{left:.1f} mm", f"{left - base:.1f}" if left - base >= 0.05 else "") for left in lefts]
    scroll_x = point["viewport"].get("scroll_x") or 0
    lefts = [round(row["rect"][0] + scroll_x) for row in rows]
    base = min(lefts) if lefts else 0
    return [(str(left), str(left - base) if left != base else "") for left in lefts]


def is_pdf(point):
    """PDF の画面で囲んだ行か (行があれば、すべての行が PDF の位置の書き方のとき。表の左端を mm で書く)。"""
    rows = point.get("shape", {}).get("lines") or []
    if rows:
        return all(PDF_LEFT.match(row["indent"]) for row in rows)
    path = local_path(point["page"]["url"])
    return bool(path and path.suffix.lower() == ".pdf")


def shape_details(point):
    """囲んだ範囲・なぞった線の、指摘.md の行。行の左端と余白の内訳を表で出す (インデントのずれを見るため)。"""
    shape = point["shape"]
    view = point["viewport"]
    x, y, w, h = (round(value) for value in shape["rect"])
    scrolled = round(view.get("scroll_y") or 0)
    page_top = f"・ページの上端から {scrolled + y}px" if scrolled > 0 else ""
    name = "囲んだ範囲" if shape["kind"] == "rect" else "なぞった線の範囲"
    lines = [f"- {name}: 幅 {w}・高さ {h}・左 {x}・上 {y}{page_top} (画面 {view['width']}×{view['height']})"]
    if shape["kind"] == "stroke":
        lines.append(f"- 線: {stroke_text(shape['points'])}")
        if shape["traced"]:
            lines.append("- 線の上の文字: " + "・".join(f"「{md(value, 80)}」" for value in shape["traced"]))
    rows = shape["lines"]
    if rows:
        more = f"。上限の {len(rows)} 行までです" if len(rows) >= 80 else ""
        where = ("PDF のページの左からの位置 (mm) で、() はいちばん左の行との差です。差のある行が、インデントのずれの候補です。"
                 "右の欄には、ページの左上からの位置と文字の高さが入ります" if is_pdf(point) else
                 "画面の左からの位置 (px・画面の実際の画素) で、() はいちばん左の行との差です。差のある行が、インデントのずれの候補です。"
                 "右の欄には、アプリが知らせた字下げと、行を読んだ方法が入ります" if is_app(point) else
                 "ページの左からの位置 (px) で、() はいちばん左の行との差です。差のある行が、インデントのずれの候補です。"
                 "左の余白は、行を含む部品から外側へ順に並べます")
        lines += [f"- 範囲にかかる行: 左端は{where}{more}。",
                  "",
                  f"| 行 | 左端 | 文字 | 部品 | {'ページの中の位置' if is_pdf(point) else '字下げ・読み方' if is_app(point) else '左の余白 (内側から外側へ)'} | 文字の大きさ | 元のファイル |",
                  "|---|---|---|---|---|---|---|"]
        for index, (row, (left, diff)) in enumerate(zip(rows, line_lefts(point)), 1):
            place = source_place(point["page"]["url"], {"text": row["text"], "selector": row["selector"]})
            source = f"{place['line']} 行目" if place and place["line"] else (row["source"] or "")
            lines.append(f"| {index} | {left}{f' (+{diff})' if diff else ''} | {cell(row['text'], 60)} | "
                         f"{cell_code(row['selector'], 90)} | {cell(row['indent'], 160)} | {cell(row['font_size'], 12)} | "
                         f"{cell(source, 60)} |")
        source_file = local_file(point["page"]["url"])
        pdf_file = local_path(point["page"]["url"]) if is_pdf(point) else None
        if pdf_file:
            lines += ["", f"元のファイル: {code(pdf_file)}"]
        elif source_file:
            lines += ["", f"元のファイル: {code(source_file)} (行の番号は、行の文字で照らした推定です)"]
        lines.append("")
    elif shape["kind"] == "rect":
        lines.append("- 範囲にかかる行: なし (文字のない所を囲みました)")
    if shape["items"]:
        items = []
        for item in shape["items"]:
            label = f"「{md(item['text'], 40)}」" if item["text"] else ""
            ix, iy, iw, ih = (round(value) for value in item["rect"])
            items.append(f"{label}{TAGS.get(item['tag'], item['tag'])} {code(item['selector'], 120)} "
                         f"(幅 {iw}・高さ {ih}・左 {ix}・上 {iy})")
        lines.append("- 範囲にかかる図・画像: " + "／".join(items))
    return lines


def homophone_hits(record: Record):
    found = []
    fixed = {heard for heard, _ in record.fixes}
    for heard, candidate in homophones():
        if heard in fixed:
            continue
        for segment in record.transcript.get("segments", []):
            for hit in text_hits(segment, heard):
                found.append((hit.get("start_ms", segment["start_ms"]), heard, candidate))
    return sorted(found)


def hover_details(record: Record):
    """「ここ」「これ」と言ったときに、クリックせずカーソルを止めていた部品 (写真なし)。"""
    used = {}
    for segment in record.transcript.get("segments", []):
        _, found = record.annotate(segment)
        for kind, row in found:
            if kind == "hover":
                used[(row["time_ms"], row["target"].get("selector"))] = row
    blocks = []
    for row in sorted(used.values(), key=lambda item: item["time_ms"]):
        target = row["target"]
        lines = [f"### カーソル {md(describe(target, 60))} — {clock(row['time_ms'], record.start)}", ""]
        heading = f"・見出し「{md(target['heading'], 60)}」" if target.get("heading") else ""
        lines.append(f"- 画面: {md(row['page']['title'], 80)}{heading} {where_text(row['page'])}")
        lines.append(f"- 場所: {code(target.get('selector'), 300)}")
        place = source_place(row["page"]["url"], target)
        if place:
            lines.append(f"- 元のファイル: {source_text(place)}")
        if target.get("text") and len(plain(target["text"])) > 40:
            lines.append(f"- 文字: {md(target['text'], 300)}")
        blocks.append("\n".join(lines))
    return blocks


def extra_sections(record: Record):
    start = record.start
    body = ""
    hovers = hover_details(record)
    if hovers:
        body += ("\n## カーソルで指した部品 (写真なし)\n\nクリックせず、カーソルを止めて「ここ」「これ」と言った部品です。\n\n"
                 + "\n\n".join(hovers) + "\n")
    candidates = homophone_hits(record)
    if candidates:
        body += "\n## 聞き違いの候補\n\n本文は聞こえたとおりです。音が同じ別の語の見込みを挙げます。\n\n"
        body += "".join(f"- {clock(when, start)}　「{md(heard)}」→「{md(candidate)}」\n"
                        for when, heard, candidate in sorted(candidates))
    excluded = record.transcript.get("excluded", [])
    if excluded:
        body += "\n## 除外した発言\n\n書き起こしの誤りとして多い決まり文句に当たったため、本文から外しました。\n\n"
        for unit in sorted(excluded, key=lambda item: item["start_ms"]):
            body += f"- {clock(unit['start_ms'], start)}　{md(unit['text'])}\n"
    notes = record.notes()
    if notes:
        body += "\n## 欠けていること\n\n" + "".join(f"- {md(note)}\n" for note in notes)
    return body


def markdown(record: Record):
    session = record.session
    page = session["page"]
    count = len(record.points)
    header = [
        f"# 指して話す {started_text(session)}（{duration_text(session)}・指した {count} 件）",
        "",
        f"- 画面: {md(page['title'], 100)} {where_text(page, 300)}",
        f"- 記録のフォルダ: {code(record.folder)}",
        f"- 見返し: {code(record.folder / '見返し.html')}",
    ]
    if END_REASONS.get(session.get("end_reason")):
        header.append(f"- 止まった理由: {END_REASONS[session['end_reason']]}")
    header += [
        "",
        "読み方: 画面を見ながら話した指摘の記録です。①②… は録音中にクリックした部品・囲んだ範囲・なぞった線で、"
        "写真のパスを開くとそのときの画面 (赤い枠・線と番号つき) が見えます。囲んだ範囲となぞった線には、"
        "範囲にかかる行の左端と左の余白の内訳を表にしてあります (インデントや揃えのずれを見るため)。"
        "「ここ」「これ」の直後の〔→①〕〔カーソル: …〕は、その語を言った時刻に近いクリック・囲み・なぞりか、"
        "止めていたカーソルから機械で結んだ指し先です。書き起こしも機械なので、同じ音の別の語の場合があります。",
    ]
    rows = timeline_rows(record)
    body = "\n".join(header) + "\n\n## 流れ\n\n" + ("\n\n".join(rows) if rows else "(記録がありません)") + "\n"
    details = point_details(record)
    if details:
        body += "\n## 指した部品と範囲\n\n" + "\n\n".join(details) + "\n"
    return body + extra_sections(record)


REVIEW_SCRIPT = """document.querySelectorAll("[data-copy]").forEach(button => {
  button.addEventListener("click", async () => {
    const value = button.getAttribute("data-copy");
    let copied = true;
    try { await navigator.clipboard.writeText(value); }
    catch {
      const area = document.createElement("textarea");
      area.value = value; document.body.append(area); area.select();
      copied = document.execCommand("copy"); area.remove();
    }
    const before = button.textContent;
    button.textContent = copied ? "コピーしました" : "コピーできませんでした (左のパスを選んで Ctrl+C)";
    setTimeout(() => { button.textContent = before; }, 1600);
  });
});"""

REVIEW_STYLE = """
:root { color-scheme: light; --ink:#1f2328; --muted:#59636e; --line:#d8dee4; --accent:#c62828; --bg:#f6f7f9 }
* { box-sizing: border-box }
body { margin: 0; background: var(--bg); color: var(--ink); font: 15px/1.65 system-ui, "Segoe UI", "Yu Gothic UI", sans-serif }
main { width: min(1180px, 100%); margin: auto; padding: clamp(14px, 3vw, 32px) }
h1 { margin: 0 0 .3rem; font-size: 1.5rem }
h2 { margin: 2rem 0 .8rem; font-size: 1.15rem }
.meta { color: var(--muted); margin: 0 0 .8rem }
.path { display: flex; gap: .5rem; align-items: center; flex-wrap: wrap; padding: .7rem .9rem; background: #fff;
        border: 1px solid var(--line); border-radius: 8px }
.path code { flex: 1 1 24rem; font: 13px/1.5 ui-monospace, Consolas, monospace; overflow-wrap: anywhere }
button { padding: .4rem .8rem; border: 1px solid #1f6feb; border-radius: 6px; background: #1f6feb; color: #fff;
         font: inherit; cursor: pointer }
article { padding: 16px; margin: 0 0 14px; background: #fff; border: 1px solid var(--line); border-radius: 10px }
article h3 { margin: 0 0 .2rem; font-size: 1.05rem }
article .sub { margin: 0 0 .8rem; color: var(--muted); font-size: .9rem; overflow-wrap: anywhere }
.contents { display: grid; grid-template-columns: minmax(0, 1.5fr) minmax(0, 1fr); gap: 16px; align-items: start }
figure { margin: 0 }
figure img { display: block; width: 100%; height: auto; border: 1px solid var(--line); border-radius: 6px }
figcaption { color: var(--muted); font-size: .8rem }
figcaption code { font: 12px/1.5 ui-monospace, Consolas, monospace; overflow-wrap: anywhere }
.zoom { margin-top: 10px }
.speech { margin: 0; padding: .6rem .8rem; background: #fff8e1; border-radius: 6px }
.missing { color: var(--accent) }
details { margin-top: 10px }
pre { white-space: pre-wrap; background: #f3f4f6; padding: .7rem; font-size: .82rem; border-radius: 6px }
ol.flow { list-style: none; padding: 0; margin: 0; background: #fff; border: 1px solid var(--line); border-radius: 10px }
ol.flow li { padding: .45rem .9rem; border-top: 1px solid #eef1f4 }
ol.flow li:first-child { border-top: 0 }
ol.flow li.point { background: #fdecea; font-weight: 600 }
ol.flow li.nav { color: var(--muted) }
time { font-variant-numeric: tabular-nums; color: var(--muted); margin-right: .5em }
ul.plain { list-style: none; padding: .4rem .9rem; margin: 0; background: #fff; border: 1px solid var(--line); border-radius: 10px }
table.lines { width: 100%; margin-top: 12px; border-collapse: collapse; font-size: .85rem }
table.lines caption { text-align: left; color: var(--muted); padding-bottom: 4px }
table.lines th, table.lines td { border-top: 1px solid #eef1f4; padding: .3rem .5rem; text-align: left; vertical-align: top }
table.lines td:nth-child(2) { font-variant-numeric: tabular-nums; white-space: nowrap }
@media (max-width: 760px) { .contents { grid-template-columns: minmax(0, 1fr) } }
"""


def shape_table_html(point):
    """見返しの、範囲にかかる行の表 (左端の差と余白の内訳)。"""
    rows = point["shape"]["lines"]
    if not rows:
        return ""
    body = "".join(
        f"<tr><td>{index}</td><td>{left}{f' (+{diff})' if diff else ''}</td><td>{escape(plain(row['text'], 60))}</td>"
        f"<td>{escape(plain(row['indent'], 160))}</td></tr>"
        for index, (row, (left, diff)) in enumerate(zip(rows, line_lefts(point)), 1))
    unit, column = ("PDF のページの左から mm", "ページの中の位置・文字の高さ") if is_pdf(point) else (
        "ページの左から px", "左の余白 (内側から外側へ)")
    return (f'<table class="lines"><caption>範囲にかかる行 (左端は{unit}・() はいちばん左の行との差)</caption>'
            f'<thead><tr><th>行</th><th>左端</th><th>文字</th><th>{column}</th></tr></thead>'
            f'<tbody>{body}</tbody></table>')


def image_src(path: Path, folder: Path):
    return escape(path.relative_to(folder).as_posix())


def review_html(record: Record):
    session = record.session
    folder = record.folder
    start = record.start
    md_path = folder / "指摘.md"
    cards = []
    speech_of = record.speech_by_point()
    for point, _ in record.windows():
        number = point["number"]
        target = point["target"]
        shot = record.shot_path(number)
        zoom = record.zooms.get(number)
        if shot:
            figure = (f'<figure><img src="{image_src(shot, folder)}" alt="{escape(mark(number))} を指したときの画面">'
                      f'<figcaption><code>{escape(str(shot))}</code></figcaption></figure>')
        else:
            figure = f'<p class="missing">写真なし: {escape(record.shot_problem(number) or "")}</p>'
        shape = point.get("shape")
        what = "指した範囲" if shape else "指した部品"
        zoomed = (f'<figure class="zoom"><img src="{image_src(zoom, folder)}" alt="{what}の拡大">'
                  f'<figcaption>{what}の拡大</figcaption></figure>') if zoom else ""
        speech = speech_of.get(number, "")
        if shape:
            data = {"範囲": shape["rect"], "線の上の文字": shape.get("traced") or None, "線の点": shape.get("points"),
                    "範囲にかかる行": shape["lines"] or None, "範囲にかかる図・画像": shape["items"] or None,
                    "範囲を含む部品": target["selector"], "画面": point["page"], "表示": point["viewport"]}
        else:
            place = source_place(point["page"]["url"], target)
            data = {"場所": target["selector"], "元のファイル": target["source"] or place, "HTML": target["html"],
                    "同じ行・カードの文字": target.get("context") or None,
                    "見た目": target["style"], "大きさと位置": target["rect"], "押した点": point["point"],
                    "画面": point["page"], "表示": point["viewport"]}
        data = {key: value for key, value in data.items() if value not in (None, "")}
        sub_line = (plain(stroke_text(shape["points"]), 160) if shape and shape["kind"] == "stroke"
                    else f"範囲 幅 {round(shape['rect'][2])}・高さ {round(shape['rect'][3])}" if shape
                    else plain(target["selector"], 160))
        cards.append(
            f'<article id="p{number}"><h3>{escape(mark(number))} {escape(point_name(point, 60))}</h3>'
            f'<p class="sub"><time>{clock(point["time_ms"], start)}</time>{escape(plain(point["page"]["title"], 80))}'
            f' · {escape(sub_line)}</p>'
            f'<div class="contents"><div>{figure}</div><div><h4>そのとき言ったこと</h4>'
            f'<p class="speech">{escape(speech) if speech else "(声なし)"}</p>{zoomed}</div></div>'
            + (shape_table_html(point) if shape else "")
            + f'<details><summary>{"範囲" if shape else "部品"}の記録</summary>'
            f'<pre>{escape(json.dumps(data, ensure_ascii=False, indent=2))}</pre></details></article>')
    flow = []
    for segment in record.transcript.get("segments", []):
        text, _ = record.annotate(segment)
        if text:
            flow.append((segment["start_ms"], 1, f'<li><time>{clock(segment["start_ms"], start)}</time>{escape(text)}</li>'))
    for point in record.points:
        flow.append((point["time_ms"], 0, f'<li class="point"><time>{clock(point["time_ms"], start)}</time>'
                                          f'<a href="#p{point["number"]}">{escape(mark(point["number"]))}</a> '
                                          f'{escape(point_name(point))}</li>'))
    for row in record.navigations:
        label = row["heading"] or row["page"]["title"] or row["page"]["url"]
        flow.append((row["time_ms"], 0, f'<li class="nav"><time>{clock(row["time_ms"], start)}</time>'
                                        f'画面: {escape(plain(label, 80))}</li>'))
    flow_html = "".join(item[2] for item in sorted(flow, key=lambda item: (item[0], item[1])))
    notes = "".join(f"<li>{escape(note)}</li>" for note in record.notes())
    heard = "".join(f"<li><time>{clock(when, start)}</time>「{escape(word)}」→「{escape(guess)}」</li>"
                    for when, word, guess in homophone_hits(record))
    excluded = "".join(f"<li><time>{clock(unit['start_ms'], start)}</time>{escape(plain(unit['text']))}</li>"
                       for unit in sorted(record.transcript.get("excluded", []), key=lambda item: item["start_ms"]))
    stop_reason = END_REASONS.get(session.get("end_reason"), "")
    script_hash = base64.b64encode(hashlib.sha256(REVIEW_SCRIPT.encode("utf-8")).digest()).decode("ascii")
    page = session["page"]
    return (
        "<!doctype html>\n<html lang=\"ja\">\n<meta charset=\"utf-8\">\n"
        "<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n"
        "<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; img-src 'self' file:; "
        f"style-src 'unsafe-inline'; script-src 'sha256-{script_hash}'\">\n"
        f"<title>見返し · {escape(started_text(session))}</title>\n<style>{REVIEW_STYLE}</style>\n<main>\n"
        f"<h1>指して話す · 見返し</h1>\n"
        f"<p class=\"meta\">{escape(started_text(session))}・{escape(duration_text(session))}・指した {len(record.points)} 件・"
        f"{escape(plain(page['title'], 80))} {escape(plain(page['url'], 160))}</p>\n"
        f"<div class=\"path\"><code>{escape(str(md_path))}</code>"
        f"<button type=\"button\" data-copy=\"{escape(str(md_path))}\">AI に渡すパスをコピー</button></div>\n"
        + (f"<p class=\"meta\">止まった理由: {escape(stop_reason)}</p>\n" if stop_reason else "")
        + (f"<h2>欠けていること</h2><ul>{notes}</ul>\n" if notes else "")
        + "<h2>指した部品と範囲</h2>\n" + ("\n".join(cards) if cards else "<p>この回は指した部品も範囲もありません。</p>")
        + "\n<h2>流れ</h2>\n" + (f"<ol class=\"flow\">{flow_html}</ol>" if flow_html else "<p>記録がありません。</p>")
        + (f"\n<h2>聞き違いの候補</h2>\n<p class=\"meta\">本文は聞こえたとおりです。音が同じ別の語の見込みです。</p>"
           f"<ul class=\"plain\">{heard}</ul>" if heard else "")
        + (f"\n<h2>除外した発言</h2>\n<p class=\"meta\">書き起こしの誤りとして多い決まり文句のため、本文から外しました。</p>"
           f"<ul class=\"plain\">{excluded}</ul>" if excluded else "")
        + f"\n</main>\n<script>{REVIEW_SCRIPT}</script>\n"
    )
