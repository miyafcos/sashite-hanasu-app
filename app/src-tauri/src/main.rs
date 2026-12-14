// 指して話す (デスクトップ版)。タスクトレイに常駐し、呼び出しのキーで録音を始める・止める。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
mod host;
mod hotkey;
mod inspect;
mod mark;
mod mouse;
mod ocr;
mod os;
mod recorder;
mod settings;
mod testport;
mod tracking;
mod ui;

use recorder::Cmd;
use serde_json::{json, Value};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::image::Image;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, RunEvent, WebviewWindow};

struct AppState {
    tx: Mutex<Sender<Cmd>>,
    hotkeys: Arc<hotkey::Hotkeys>,
}

fn send(app: &AppHandle, cmd: Cmd) {
    if let Some(state) = app.try_state::<AppState>() {
        let _ = state.tx.lock().unwrap().send(cmd);
    }
}

const IDLE_ICON: &[u8] = include_bytes!("../icons/idle-32.png");
const REC_ICON: &[u8] = include_bytes!("../icons/rec-32.png");

pub fn tray_state(app: &AppHandle, recording: bool) {
    if let Some(tray) = app.tray_by_id("main") {
        if let Ok(icon) = Image::from_bytes(if recording { REC_ICON } else { IDLE_ICON }) {
            let _ = tray.set_icon(Some(icon));
        }
        let key = settings::load().hotkey;
        let _ = tray.set_tooltip(Some(if recording {
            format!("指して話す: 録音中 ({key} で止める)")
        } else {
            format!("指して話す: {key} で録音を始める")
        }));
    }
}

/// 命令を呼べる窓を絞る (どの窓からも何でも呼べると、窓の中の誤りがそのまま PC の操作になるため)。
fn only(window: &WebviewWindow, prefixes: &[&str]) -> Result<(), String> {
    let label = window.label();
    if prefixes.iter().any(|p| label == *p || label.starts_with(&format!("{p}-"))) {
        Ok(())
    } else {
        Err(format!("この画面 ({label}) からは使えない命令です"))
    }
}

#[tauri::command]
fn set_tool(window: WebviewWindow, app: AppHandle, tool: String) -> Result<(), String> {
    only(&window, &["bar"])?;
    let t = match tool.as_str() {
        "box" => mouse::BOX,
        "trace" => mouse::TRACE,
        "operate" => mouse::OPERATE,
        _ => mouse::POINT,
    };
    send(&app, Cmd::Tool(t));
    Ok(())
}

#[tauri::command]
fn undo(window: WebviewWindow, app: AppHandle) -> Result<(), String> {
    only(&window, &["bar"])?;
    send(&app, Cmd::Undo);
    Ok(())
}

#[tauri::command]
fn stop(window: WebviewWindow, app: AppHandle) -> Result<(), String> {
    only(&window, &["bar"])?;
    // 録音の流れが詰まっていても、左ボタンはすぐ返す
    mouse::release();
    send(&app, Cmd::Stop("manual"));
    Ok(())
}

#[tauri::command]
async fn wait_session(window: WebviewWindow, id: String) -> Result<Value, String> {
    only(&window, &["card"])?;
    tauri::async_runtime::spawn_blocking(move || {
        host::ask(&settings::load(), &json!({"type": "wait", "id": id, "timeout_s": 20}), Duration::from_secs(40))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
fn copy_text(window: WebviewWindow, text: String) -> Result<(), String> {
    only(&window, &["card", "hub"])?;
    os::copy_text(&text)
}

/// 保存先 (受け手の output_root) の中の物だけを開く。
fn open_inside_root(path: &str) -> Result<(), String> {
    let reply = host::ask(&settings::load(), &json!({"type": "ping"}), Duration::from_secs(20))?;
    let root = reply.get("root").and_then(Value::as_str).ok_or("保存先が分かりません")?;
    os::open_inside(path, root)
}

#[tauri::command]
async fn open_path(window: WebviewWindow, path: String) -> Result<(), String> {
    only(&window, &["card", "hub"])?;
    tauri::async_runtime::spawn_blocking(move || open_inside_root(&path)).await.map_err(|e| e.to_string())?
}

#[tauri::command]
async fn show_hub(app: AppHandle) -> Result<(), String> {
    ui::open_page(&app, "hub", "hub.html", "指して話す · 記録の一覧", (1040.0, 820.0))
}

#[tauri::command]
async fn show_settings(app: AppHandle) -> Result<(), String> {
    ui::open_page(&app, "settings", "settings.html", "指して話す · 設定", (640.0, 560.0))
}

#[tauri::command]
fn close_me(window: tauri::WebviewWindow) {
    let _ = window.destroy();
}

#[tauri::command]
fn get_settings(window: WebviewWindow, app: AppHandle) -> Result<Value, String> {
    only(&window, &["settings"])?;
    let s = settings::load();
    Ok(json!({"settings": s, "path": settings::path().to_string_lossy(), "recording": ui::is_recording(&app),
        "login": os::login_start()}))
}

#[tauri::command]
async fn save_settings(window: WebviewWindow, app: AppHandle, value: settings::Settings, login: bool) -> Result<Value, String> {
    only(&window, &["settings"])?;
    if ui::is_recording(&app) {
        return Err("録音中は設定を変えられません。止めてから保存してください。".into());
    }
    settings::check(&value)?;
    let combo = hotkey::parse(&value.hotkey)?;
    let label = hotkey::label(combo);
    let state = app.state::<AppState>();
    let hotkeys = state.hotkeys.clone();
    tauri::async_runtime::spawn_blocking(move || hotkeys.set_main(combo)).await.map_err(|e| e.to_string())??;
    let mut value = value;
    value.hotkey = label.clone();
    settings::save(&value)?;
    tray_state(&app, ui::is_recording(&app));
    // キーと設定は保存済み。起動時の登録は ✓ を変えたときだけ変える。失敗したときは、そのことを添えて返す
    let warning = os::set_login_start(login).err();
    Ok(json!({"label": label, "warning": warning, "login": os::login_start()}))
}

/// 記録の一覧の画面からの問い合わせ (拡張機能の一覧と同じ種類)。
#[tauri::command]
async fn hub(window: WebviewWindow, app: AppHandle, message: Value) -> Value {
    if let Err(e) = only(&window, &["hub", "settings"]) {
        return json!({"ok": false, "error": e});
    }
    let kind = message.get("kind").and_then(Value::as_str).unwrap_or("").to_string();
    if kind == "status" {
        let (tx, rx) = channel();
        send(&app, Cmd::Status(tx));
        let status = tauri::async_runtime::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)).ok()).await.ok().flatten();
        let recording = status.as_ref().and_then(|s| s.get("recording")).and_then(Value::as_bool).unwrap_or(false);
        return json!({"ok": true, "recording": recording, "processing": false});
    }
    if kind == "build" {
        return json!({"ok": true, "build": "app"});
    }
    let id = message.get("id").cloned().unwrap_or(Value::Null);
    let request = match kind.as_str() {
        "list" => json!({"type": "list"}),
        "ping" => json!({"type": "ping"}),
        "open" => json!({"type": "open", "id": id}),
        "openOutput" => json!({"type": "locate", "id": id, "what": message.get("what").cloned().unwrap_or(Value::Null)}),
        "reprocess" => json!({"type": "reprocess", "id": id}),
        "trash" => json!({"type": "trash", "id": id}),
        "label" => json!({"type": "label", "id": id, "name": message.get("name").cloned().unwrap_or(json!("")),
            "memo": message.get("memo").cloned().unwrap_or(json!(""))}),
        "fixesGet" => json!({"type": "fixes_get", "id": id}),
        "fixesSet" => json!({"type": "fixes_set", "id": id, "fixes": message.get("fixes").cloned().unwrap_or(json!([]))}),
        _ => return json!({"ok": false, "error": "受け取れない知らせです。"}),
    };
    let open_after = kind == "openOutput";
    let reply = tauri::async_runtime::spawn_blocking(move || {
        let reply = host::ask(&settings::load(), &request, Duration::from_secs(30))?;
        if open_after {
            let path = reply.get("path").and_then(Value::as_str).unwrap_or("").to_string();
            open_inside_root(&path)?;
        }
        Ok::<Value, String>(reply)
    })
    .await;
    match reply {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => json!({"ok": false, "error": e}),
        Err(e) => json!({"ok": false, "error": e.to_string()}),
    }
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let key = settings::load().hotkey;
    let toggle = MenuItem::with_id(app, "toggle", format!("録音を始める・止める ({key})"), true, None::<&str>)?;
    let hub = MenuItem::with_id(app, "hub", "記録の一覧", true, None::<&str>)?;
    let settings_item = MenuItem::with_id(app, "settings", "設定", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "終了", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&toggle, &hub, &settings_item, &sep, &quit])?;
    TrayIconBuilder::with_id("main")
        .icon(Image::from_bytes(IDLE_ICON)?)
        .tooltip(format!("指して話す: {key} で録音を始める"))
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "toggle" => send(app, Cmd::Toggle),
            "hub" => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = ui::open_page(&app, "hub", "hub.html", "指して話す · 記録の一覧", (1040.0, 820.0));
                });
            }
            "settings" => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = ui::open_page(&app, "settings", "settings.html", "指して話す · 設定", (640.0, 560.0));
                });
            }
            "quit" => {
                let app = app.clone();
                std::thread::spawn(move || {
                    // 録音中なら止めて (書き起こしは受け手が続ける) から終える
                    let (tx, rx) = channel();
                    send(&app, Cmd::Status(tx));
                    let recording = rx.recv_timeout(Duration::from_secs(3)).ok()
                        .and_then(|s| s.get("recording").and_then(Value::as_bool)).unwrap_or(false);
                    if recording {
                        send(&app, Cmd::Stop("app_quit"));
                        for _ in 0..60 {
                            std::thread::sleep(Duration::from_millis(500));
                            let (tx, rx) = channel();
                            send(&app, Cmd::Status(tx));
                            let still = rx.recv_timeout(Duration::from_secs(3)).ok()
                                .and_then(|s| s.get("recording").and_then(Value::as_bool)).unwrap_or(false);
                            if !still {
                                break;
                            }
                        }
                    }
                    app.exit(0);
                });
            }
            _ => {}
        })
        .build(app)?;
    Ok(())
}

fn main() {
    // 2 つ目は立ち上げない (呼び出しのキーとタスクトレイがぶつかるため)。試験の入口は別に動かせる。
    if std::env::var("SASHITE_TEST_PORT").is_err() && os::already_running() {
        use windows::core::HSTRING;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONINFORMATION, MB_OK};
        unsafe {
            MessageBoxW(None, &HSTRING::from("指して話す は、もう動いています。\n画面の右下 (タスクトレイ) のアイコンから使えます。"),
                &HSTRING::from("指して話す"), MB_OK | MB_ICONINFORMATION);
        }
        return;
    }
    tauri::Builder::default()
        .setup(|app| {
            let handle = app.handle().clone();
            let s = settings::load();
            let (combo, bad_setting) = match hotkey::parse(&s.hotkey) {
                Ok(c) => (c, None),
                Err(e) => (hotkey::parse("Alt+S").unwrap(), Some(e)),
            };
            let (tx, rx) = channel::<Cmd>();
            let key_tx = Mutex::new(tx.clone());
            let (hotkeys, registered) = hotkey::Hotkeys::start(combo, move |action| {
                let cmd = match action {
                    hotkey::Action::Toggle => {
                        // 止めるキーなら、録音の流れを待たずに左ボタンを返す
                        if mouse::is_active() {
                            mouse::release();
                        }
                        Cmd::Toggle
                    }
                    hotkey::Action::Tool(t) => Cmd::Tool(t),
                    hotkey::Action::Undo => Cmd::Undo,
                };
                let _ = key_tx.lock().unwrap().send(cmd);
            });
            let hotkeys = Arc::new(hotkeys);
            recorder::spawn(handle.clone(), hotkeys.clone(), tx.clone(), rx);
            testport::maybe_start(tx.clone());
            app.manage(AppState { tx: Mutex::new(tx), hotkeys });
            build_tray(app)?;
            if std::env::var("SASHITE_TEST_PORT").is_err() {
                // タスクトレイのアイコンを ^ の中に隠さない (Windows がアイコンの登録を作るまで少し待つ)
                std::thread::spawn(|| {
                    let Ok(exe) = std::env::current_exe() else { return };
                    let exe = exe.to_string_lossy().into_owned();
                    for _ in 0..20 {
                        match os::keep_tray_icon_visible(os::TRAY_KEY, &exe) {
                            Ok(false) => std::thread::sleep(Duration::from_millis(500)),
                            _ => break,
                        }
                    }
                });
            }
            let problem = bad_setting.or(registered.err());
            if let (Some(problem), true) = (&problem, std::env::var("SASHITE_TEST_PORT").is_ok()) {
                // 試験では、前面を奪う設定の窓を出さない
                eprintln!("呼び出しのキー: {problem}");
            } else if let Some(problem) = problem {
                let query = format!("error={}", recorder::urlencode(&problem));
                let app = handle.clone();
                tauri::async_runtime::spawn(async move {
                    let _ = ui::open_page(&app, "settings", &format!("settings.html?{query}"), "指して話す · 設定", (640.0, 560.0));
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            set_tool, undo, stop, wait_session, copy_text, open_path, show_hub, show_settings, close_me,
            get_settings, save_settings, hub
        ])
        .build(tauri::generate_context!())
        .expect("指して話す を起動できませんでした")
        .run(|_app, event| {
            // 窓を全部閉じても、タスクトレイに残る。「終了」(exit(0)) のときだけ終える。
            if let RunEvent::ExitRequested { api, code, .. } = event {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
        });
}
