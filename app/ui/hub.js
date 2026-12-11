"use strict";
// 記録の一覧 (デスクトップ版)。受け手から保存先の回を読み、AI に渡すパスをすぐコピーできるようにする。
// 拡張機能の hub.js から移した。受け手への問い合わせはアプリの本体 (hub コマンド) が取り次ぐ。

const STATUS = {
  complete: ["できました", "ok"],
  complete_with_gaps: ["欠けあり", "warn"],
  processing: ["書き起こし中", "busy"],
  recording: ["録音中", "busy"],
  captured: ["書き起こし待ち", "warn"],
  needs_processing: ["書き起こし待ち", "warn"],
  interrupted: ["途中で切れた", "warn"],
  needs_recovery: ["途中で切れた", "warn"],
  failed: ["失敗", "bad"],
  unreadable: ["読めない", "bad"],
};
const FRESH_MS = 15 * 60_000;
const REDO = ["failed", "needs_processing", "captured", "interrupted", "needs_recovery"];
const END_TEXT = {silence: "無音 5 分で自動停止", limit: "60 分で自動停止", error: "問題が起きて停止",
  tab_closed: "タブを閉じて停止", connection_closed: "接続が切れて停止", app_quit: "アプリを終えて停止"};
let sessions = [];
let refreshTimer;

const $ = selector => document.querySelector(selector);

function h(tag, props = {}, ...children) {
  const element = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (key === "class") element.className = value;
    else if (key.startsWith("on")) element.addEventListener(key.slice(2), value);
    else if (value === true) element.setAttribute(key, "");
    else if (value !== false && value != null) element.setAttribute(key, value);
  }
  element.append(...children.filter(child => child != null && child !== false));
  return element;
}

function ask(kind, extra = {}) {
  return call("hub", {message: {kind, ...extra}});
}

function when(ms) {
  if (!ms) return ["", ""];
  const date = new Date(ms);
  const pad = value => String(value).padStart(2, "0");
  const weekday = "日月火水木金土"[date.getDay()];
  // 年は今年でないときだけ出す。
  const year = date.getFullYear() === new Date().getFullYear() ? "" : `${date.getFullYear()}年`;
  return [`${date.getMonth() + 1}/${date.getDate()} (${weekday}) ${pad(date.getHours())}:${pad(date.getMinutes())}`, year];
}

function where(url) {
  return url.startsWith("app:") ? "アプリ: " + url.slice(4) : url;
}

function length(ms) {
  if (ms == null) return "";
  const seconds = Math.max(0, Math.round(ms / 1000));
  return seconds >= 60 ? `${Math.floor(seconds / 60)}分${String(seconds % 60).padStart(2, "0")}秒` : `${seconds}秒`;
}

async function copy(button, text) {
  const before = button.textContent;
  try {
    await copyText(text);
    button.textContent = "コピーしました ✓";
  } catch {
    button.textContent = "コピーできませんでした";
    showMessage("コピーできませんでした。行のパスを選んで Ctrl+C でコピーしてください。");
  }
  setTimeout(() => { button.textContent = before; }, 1600);
}

async function act(kind, extra, failure) {
  const reply = await ask(kind, extra).catch(error => ({ok: false, error: error.message}));
  if (!reply?.ok) showMessage(failure + (reply?.error ? ": " + reply.error : ""));
  return reply;
}

function row(session) {
  let [status, tone] = STATUS[session.status] || [session.status || "?", "warn"];
  if (session.stalled) [status, tone] = ["止まっています", "bad"];
  else if (session.queued) [status, tone] = ["順番待ち", "busy"];
  const [day, year] = when(session.started_ms);
  const fresh = session.started_ms && Date.now() - session.started_ms < FRESH_MS;
  const old = session.version === 1;
  const copyButton = h("button", {class: "primary", disabled: !session.md,
    title: session.md || "書き起こしが済むとコピーできます",
    onclick: event => copy(event.currentTarget, session.md)}, "パスをコピー");
  return h("li", {class: "item" + (fresh ? " fresh" : "")},
    h("div", {class: "when"}, h("strong", {}, day), h("span", {}, [year, length(session.duration_ms)].filter(Boolean).join("・"))),
    h("div", {class: "what"},
      h("p", {class: "title"}, session.name || session.title || "(題名なし)"),
      session.name && session.title ? h("p", {class: "url"}, session.title) : null,
      session.memo ? h("p", {class: "memo"}, session.memo) : null,
      session.url ? h("p", {class: "url", title: session.url}, where(session.url)) : null,
      session.first_text ? h("p", {class: "said"}, session.first_text) : null,
      h("p", {class: "path"}, session.md || session.folder || ""),
      session.transcribe_error || session.error
        ? h("p", {class: "problem", title: session.transcribe_error || session.error},
          "問題: " + (session.transcribe_error ? "声の文字起こしに失敗 (" + session.transcribe_error + ")" : session.error))
        : null,
      END_TEXT[session.end_reason] ? h("p", {class: "url"}, END_TEXT[session.end_reason]) : null),
    h("div", {class: "side"},
      h("div", {class: "chips"},
        old ? h("span", {class: "chip"}, "旧版") : null,
        h("span", {class: "chip " + tone}, status),
        h("span", {class: "points"}, `指した ${session.points ?? 0}`)),
      h("div", {class: "actions"},
        copyButton,
        session.review ? h("button", {onclick: () => act("openOutput", {id: session.id, what: "review"},
          "見返しを開けませんでした")}, "見返し") : null,
        canRedo(session) ? h("button", {onclick: async event => {
          event.currentTarget.disabled = true;
          event.currentTarget.textContent = "作り直しています…";
          if ((await act("reprocess", {id: session.id}, "作り直せませんでした"))?.ok) setTimeout(load, 800);
        }}, "書き起こしをやり直す") : null,
        h("button", {onclick: () => act("open", {id: session.id}, "フォルダを開けませんでした")}, "フォルダ"),
        more(session))),
    editing?.id === session.id ? (editing.kind === "label" ? labelEditor(session) : fixEditor(session)) : null);
}

function more(session) {
  const busy = ["recording", "processing"].includes(session.status) && !session.stalled;
  const done = ["complete", "complete_with_gaps"].includes(session.status);
  const open = kind => () => { editing = {id: session.id, kind}; render(); };
  return h("details", {class: "more"},
    h("summary", {title: "名前とメモ・聞き違いの直し・ごみ箱"}, "その他"),
    h("div", {class: "menu"},
      h("button", {onclick: open("label")}, "名前とメモ"),
      session.version === 2 && done ? h("button", {onclick: open("fix")}, "聞き違いを直す") : null,
      h("button", {class: "danger", disabled: busy, title: busy ? "録音中・書き起こし中は移せません" : "",
        onclick: event => trash(session, event.currentTarget)}, "ごみ箱へ移す")));
}

function canRedo(session) {
  if (session.version !== 2) return false;
  return Boolean(session.stalled || REDO.includes(session.status)
    || (session.status === "complete_with_gaps" && session.transcribe_error));
}

let loadError = null;   // 一覧を受け取れなかったとき (空の一覧と区別する)
let editing = null;     // 名前・聞き違いの欄を開いている回の id (開いている間は自動の見直しで描き直さない)

function closeEditor() {
  editing = null;
  render();
}

function labelEditor(session) {
  const name = h("input", {type: "text", maxlength: "60", value: session.name || "", placeholder: session.title || "名前",
    "aria-label": "名前"});
  const memo = h("textarea", {maxlength: "400", rows: "2", placeholder: "メモ (例: 4 月号の台割の裁定)", "aria-label": "メモ"});
  memo.value = session.memo || "";
  return h("div", {class: "editor"},
    h("label", {}, "名前", name),
    h("label", {}, "メモ", memo),
    h("div", {class: "actions"},
      h("button", {class: "primary", onclick: async event => {
        event.currentTarget.disabled = true;
        const reply = await act("label", {id: session.id, name: name.value, memo: memo.value}, "保存できませんでした");
        if (reply?.ok) { editing = null; await load(); }
        else event.currentTarget.disabled = false;
      }}, "保存"),
      h("button", {onclick: closeEditor}, "やめる")));
}

function fixPair(heard = "", right = "") {
  const remove = h("button", {class: "icon", title: "この行を消す"}, "×");
  const line = h("div", {class: "pair"},
    h("input", {type: "text", maxlength: "40", value: heard, placeholder: "聞こえた語", "aria-label": "聞こえた語"}),
    h("span", {}, "→"),
    h("input", {type: "text", maxlength: "40", value: right, placeholder: "正しい語", "aria-label": "正しい語"}),
    remove);
  remove.addEventListener("click", () => line.remove());
  return line;
}

function fixEditor(session) {
  const box = h("div", {class: "editor"}, h("p", {class: "url"}, "読み込み中…"));
  void (async () => {
    const reply = await act("fixesGet", {id: session.id}, "書き起こしを読めませんでした");
    if (!reply?.ok) { box.replaceChildren(h("button", {onclick: closeEditor}, "閉じる")); return; }
    const pairs = h("div", {class: "pairs"}, ...(reply.fixes.length ? reply.fixes : [["", ""]]).map(pair => fixPair(...pair)));
    const suggestions = reply.candidates.filter(([heard]) => !reply.fixes.some(([done]) => done === heard));
    box.replaceChildren(
      h("p", {class: "hint"}, "聞き違えた語と正しい語を組にして保存すると、書き起こしをし直さずに 指摘.md と見返しを作り直します。"),
      h("pre", {class: "transcript"}, reply.text || "(書き起こしは空です)"),
      suggestions.length ? h("p", {class: "hint"}, "候補: ", ...suggestions.map(([heard, right]) =>
        h("button", {class: "chip-button", onclick: event => {
          pairs.append(fixPair(heard, right));
          event.currentTarget.remove();
        }}, `${heard} → ${right}`))) : null,
      pairs,
      h("div", {class: "actions"},
        h("button", {onclick: () => pairs.append(fixPair())}, "＋ 行を足す"),
        h("button", {class: "primary", onclick: async event => {
          const fixes = [...pairs.querySelectorAll(".pair")].map(line =>
            [...line.querySelectorAll("input")].map(input => input.value.trim())).filter(([heard]) => heard);
          event.currentTarget.disabled = true;
          event.currentTarget.textContent = "作り直しています…";
          const saved = await act("fixesSet", {id: session.id, fixes}, "直せませんでした");
          if (saved?.ok) { editing = null; showMessage("聞き違いを直し、指摘.md と見返しを作り直しました。"); await load(); }
          else { event.currentTarget.disabled = false; event.currentTarget.textContent = "保存して作り直す"; }
        }}, "保存して作り直す"),
        h("button", {onclick: closeEditor}, "やめる")));
  })();
  return box;
}

async function trash(session, button) {
  const name = session.name || session.title || session.id;
  if (!confirm(`「${name}」の回を、フォルダごと Windows のごみ箱へ移します。ごみ箱から元に戻せます。`)) return;
  button.disabled = true;
  if ((await act("trash", {id: session.id}, "ごみ箱へ移せませんでした"))?.ok) {
    showMessage(`「${name}」の回をごみ箱へ移しました。戻すときは、Windows のごみ箱で「元に戻す」を選びます。`);
    await load();
  } else button.disabled = false;
}

function render() {
  const words = $("#filter").value.trim().toLowerCase().split(/\s+/).filter(Boolean);
  const shown = sessions.filter(session => {
    const haystack = [session.name, session.memo, session.title, session.url, session.first_text,
      session.search_text, session.id]
      .join(" ").toLowerCase();
    return words.every(word => haystack.includes(word));
  });
  const list = $("#list");
  if (loadError && !sessions.length) {
    list.replaceChildren(h("li", {class: "empty"}, "記録を読めませんでした。上の知らせを確かめてください。",
      " ", h("button", {type: "button", onclick: () => call("show_settings")}, "設定を開く")));
    return;
  }
  if (!sessions.length) {
    list.replaceChildren(h("li", {class: "empty"},
      "まだ記録がありません。指摘したい画面で Alt+S (設定で変えられます) を押すと録音が始まります。"));
    return;
  }
  list.replaceChildren(...(shown.length ? shown.map(row)
    : [h("li", {class: "empty"}, "絞り込みに合う記録がありません。")]));
}

function showMessage(text) {
  const message = $("#message");
  message.hidden = !text;
  message.textContent = text || "";
}

async function load() {
  clearTimeout(refreshTimer);
  try {
    const reply = await ask("list");
    if (!reply?.ok) throw Object.assign(new Error(reply?.error || "受け手から一覧を受け取れませんでした。"), {code: reply?.code});
    sessions = reply.sessions || [];
    loadError = null;
    $("#root").textContent = "保存先: " + reply.root;
    showMessage("");
  } catch (error) {
    loadError = error;
    if (!sessions.length) $("#root").textContent = "保存先: 読めませんでした";
    showMessage(error.code === "config"
      ? error.message + " 直したら「更新」を押します。"
      : error.message + " 「設定」で受け手 (Python と host.py) の場所を確かめてください。");
  }
  if (!editing) render();   // 名前や直しの欄を開いている間は、入力を消さないよう描き直さない
  // 書き起こし中の回があれば 3 秒ごとに見直す (止まった回は見直しても変わらないので除く)。
  if (sessions.some(session => ["processing", "recording"].includes(session.status) && !session.stalled)) {
    refreshTimer = setTimeout(load, 3000);
  }
}

$("#reload").addEventListener("click", load);
$("#settings").addEventListener("click", () => call("show_settings"));
$("#filter").addEventListener("input", render);
document.addEventListener("visibilitychange", () => {
  if (document.hidden) return;
  void load();
});
// 録音を止めたら、すぐ一覧に出す
void listen("sessions_changed", () => { if (!editing) void load(); });
void load();
