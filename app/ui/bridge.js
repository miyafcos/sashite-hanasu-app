"use strict";
// 画面からアプリの本体を呼ぶ入口 (拡張機能の chrome.runtime.sendMessage の代わり)。
const tauriCore = window.__TAURI__ && window.__TAURI__.core;
const tauriEvent = window.__TAURI__ && window.__TAURI__.event;

function call(command, args = {}) {
  if (!tauriCore) return Promise.reject(new Error("アプリの本体につながっていません"));
  return tauriCore.invoke(command, args);
}

function listen(name, handler) {
  if (!tauriEvent) return Promise.resolve(() => {});
  return tauriEvent.listen(name, event => handler(event.payload));
}

async function copyText(text) {
  await call("copy_text", {text});
}
