//! 窓: 画面ごとの透明な板・録音の帯・終わりのカード・記録の一覧・設定。
use crate::mark::Mon;
use serde_json::Value;
use std::ffi::c_void;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow, GWL_EXSTYLE, SW_SHOWNOACTIVATE,
    WDA_EXCLUDEFROMCAPTURE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

pub fn monitors(app: &AppHandle) -> Vec<Mon> {
    let mut out: Vec<Mon> = app
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|m| Mon { x: m.position().x, y: m.position().y, w: m.size().width as i32, h: m.size().height as i32,
            scale: m.scale_factor() })
        .collect();
    if out.is_empty() {
        out.push(Mon { x: 0, y: 0, w: 1920, h: 1080, scale: 1.0 });
    }
    out
}

pub fn primary(app: &AppHandle, mons: &[Mon]) -> Mon {
    app.primary_monitor()
        .ok()
        .flatten()
        .and_then(|p| mons.iter().find(|m| m.x == p.position().x && m.y == p.position().y).copied())
        .unwrap_or(mons[0])
}

pub fn monitor_of(mons: &[Mon], x: i32, y: i32) -> usize {
    mons.iter()
        .position(|m| x >= m.x && x < m.x + m.w && y >= m.y && y < m.y + m.h)
        .unwrap_or_else(|| {
            // 画面の外なら、いちばん近い画面
            let dist = |m: &Mon| {
                let dx = (m.x - x).max(0).max(x - (m.x + m.w - 1));
                let dy = (m.y - y).max(0).max(y - (m.y + m.h - 1));
                dx as i64 * dx as i64 + dy as i64 * dy as i64
            };
            (0..mons.len()).min_by_key(|&i| dist(&mons[i])).unwrap_or(0)
        })
}

fn hwnd(win: &WebviewWindow) -> Option<HWND> {
    win.hwnd().ok().map(|h| HWND(h.0 as *mut c_void))
}

/// 前面を奪わない窓にする。写真に写さない (capture = false) こともできる。
fn passive(win: &WebviewWindow, capture: bool) {
    if let Some(h) = hwnd(win) {
        unsafe {
            let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
            SetWindowLongPtrW(h, GWL_EXSTYLE, ex | (WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0) as isize);
            if !capture {
                let _ = SetWindowDisplayAffinity(h, WDA_EXCLUDEFROMCAPTURE);
            }
            let _ = ShowWindow(h, SW_SHOWNOACTIVATE);
        }
    }
}

fn build(app: &AppHandle, label: &str, page: &str, title: &str) -> tauri::Result<WebviewWindow> {
    WebviewWindowBuilder::new(app, label, WebviewUrl::App(page.into()))
        .title(title)
        .transparent(true)
        .decorations(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .shadow(false)
        .resizable(false)
        .visible(false)
        .build()
}

// 窓の名前には録音の回の番号を入れる。窓を閉じる知らせは後から処理されるので、
// 止めた直後に同じ名前で作ると「その名前はある」で失敗するため。
pub fn overlay_label(gen: u64, index: usize) -> String {
    format!("overlay-{gen}-{index}")
}

fn bar_label(gen: u64) -> String {
    format!("bar-{gen}")
}

/// 録音の帯が出ているか (録音中か)。
pub fn is_recording(app: &AppHandle) -> bool {
    app.webview_windows().keys().any(|label| label.starts_with("bar-"))
}

pub fn open_overlays(app: &AppHandle, gen: u64, mons: &[Mon]) -> Result<(), String> {
    for (i, m) in mons.iter().enumerate() {
        let win = build(app, &overlay_label(gen, i), "overlay.html", "指して話す (印)").map_err(|e| format!("印の板を出せませんでした: {e}"))?;
        // 画面ちょうどの大きさだと全画面のアプリと見なされることがあるので、下を 1px 空ける。
        let _ = win.set_position(PhysicalPosition::new(m.x, m.y));
        let _ = win.set_size(PhysicalSize::new(m.w as u32, (m.h - 1).max(1) as u32));
        let _ = win.set_ignore_cursor_events(true);
        passive(&win, false);
    }
    Ok(())
}

/// 終わりのカードを閉じる (その回のパスは記録の一覧に残っている)。
pub fn close_cards(app: &AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("card-") {
            let _ = win.destroy();
        }
    }
}

pub fn close_overlays(app: &AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("overlay-") || label.starts_with("bar-") {
            let _ = win.destroy();
        }
    }
}

/// 画面のうち、タスクバーを除いた範囲 (物理 px)。分からなければ画面全体。
pub fn work_area(mon: &Mon) -> RECT {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    let whole = RECT { left: mon.x, top: mon.y, right: mon.x + mon.w, bottom: mon.y + mon.h };
    unsafe {
        let handle = MonitorFromPoint(POINT { x: mon.x + mon.w / 2, y: mon.y + mon.h / 2 }, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        if GetMonitorInfoW(handle, &mut info).as_bool() && info.rcMonitor == whole {
            info.rcWork
        } else {
            whole
        }
    }
}

/// 録音の帯を、その画面の右下 (タスクトレイのアイコンのすぐ上) に出す。返すのは帯の範囲 (物理 px)。
pub fn open_bar(app: &AppHandle, gen: u64, mon: &Mon) -> Result<RECT, String> {
    let (w, h) = ((440.0 * mon.scale) as i32, (52.0 * mon.scale) as i32);
    let work = work_area(mon);
    let (x, y) = (work.right - w - (12.0 * mon.scale) as i32, work.bottom - h - (8.0 * mon.scale) as i32);
    let win = build(app, &bar_label(gen), "bar.html", "指して話す (録音中)").map_err(|e| format!("録音の帯を出せませんでした: {e}"))?;
    let _ = win.set_position(PhysicalPosition::new(x, y));
    let _ = win.set_size(PhysicalSize::new(w as u32, h as u32));
    passive(&win, false);
    Ok(RECT { left: x, top: y, right: x + w, bottom: y + h })
}

pub fn open_card(app: &AppHandle, mon: &Mon, query: &str) -> Result<(), String> {
    static CARDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // 前のカードは閉じる (その回のパスは記録の一覧に残っている)
    for (old, win) in app.webview_windows() {
        if old.starts_with("card-") {
            let _ = win.destroy();
        }
    }
    let label = format!("card-{}", CARDS.fetch_add(1, std::sync::atomic::Ordering::SeqCst));
    let label = label.as_str();
    let (w, h) = ((440.0 * mon.scale) as i32, (190.0 * mon.scale) as i32);
    let work = work_area(mon);
    let (x, y) = (work.right - w - (12.0 * mon.scale) as i32, work.bottom - h - (8.0 * mon.scale) as i32);
    let win = build(app, label, &format!("card.html?{query}"), "指して話す").map_err(|e| format!("カードを出せませんでした: {e}"))?;
    let _ = win.set_position(PhysicalPosition::new(x, y));
    let _ = win.set_size(PhysicalSize::new(w as u32, h as u32));
    passive(&win, true);
    Ok(())
}

/// 記録の一覧・設定 (ふつうの窓)。開いていれば前に出す。
pub fn open_page(app: &AppHandle, label: &str, page: &str, title: &str, size: (f64, f64)) -> Result<(), String> {
    if let Some(win) = app.get_webview_window(label) {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return Ok(());
    }
    WebviewWindowBuilder::new(app, label, WebviewUrl::App(page.into()))
        .title(title)
        .inner_size(size.0, size.1)
        .center()
        .build()
        .map(|_| ())
        .map_err(|e| format!("{title} を開けませんでした: {e}"))
}

pub fn to_overlay(app: &AppHandle, gen: u64, index: usize, payload: Value) {
    let _ = app.emit_to(overlay_label(gen, index).as_str(), "overlay", payload);
}

pub fn to_all_overlays(app: &AppHandle, gen: u64, count: usize, payload: Value) {
    for i in 0..count {
        to_overlay(app, gen, i, payload.clone());
    }
}

pub fn to_bar(app: &AppHandle, gen: u64, payload: Value) {
    let _ = app.emit_to(bar_label(gen).as_str(), "bar", payload);
}

/// 記録の一覧に、回が増えた・変わったことを知らせる。
pub fn sessions_changed(app: &AppHandle) {
    let _ = app.emit_to("hub", "sessions_changed", ());
}
