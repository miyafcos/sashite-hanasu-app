//! 窓: 画面ごとの透明な板・録音の帯・終わりのカード・記録の一覧・設定。
use crate::mark::Mon;
use serde_json::Value;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongPtrW, GetWindowRect, SetWindowDisplayAffinity, SetWindowLongPtrW, ShowWindow, GWL_EXSTYLE, SW_SHOWNOACTIVATE,
    SW_HIDE, WDA_EXCLUDEFROMCAPTURE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
};

pub fn display_at(x: i32, y: i32) -> isize {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::Graphics::Gdi::{MonitorFromPoint, MONITOR_DEFAULTTONULL};
    unsafe { MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONULL).0 as isize }
}

pub fn measured_monitors(app: &AppHandle) -> Option<Vec<Mon>> {
    let out: Vec<Mon> = app.available_monitors().ok()?.iter().map(|m| {
        let (x, y) = (m.position().x, m.position().y);
        Mon { x, y, w: m.size().width as i32, h: m.size().height as i32, scale: m.scale_factor(), display: display_at(x, y) }
    }).collect();
    (!out.is_empty() && out.iter().all(|m| m.display != 0 && m.w > 0 && m.h > 0)).then_some(out)
}

pub fn monitors(app: &AppHandle) -> Vec<Mon> {
    // エラーのカードと帯を配置するためだけの仮の領域。録音中の構成判定には使わない。
    measured_monitors(app).unwrap_or_else(|| vec![Mon { x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, display: 0 }])
}

pub fn primary(app: &AppHandle, mons: &[Mon]) -> Mon {
    app.primary_monitor()
        .ok()
        .flatten()
        .and_then(|p| mons.iter().find(|m| m.x == p.position().x && m.y == p.position().y).copied())
        .unwrap_or(mons[0])
}

/// 画面を外した直後は列に元の座標が残り得る。隣の画面には割り当てない。
pub fn monitor_of(mons: &[Mon], x: i32, y: i32) -> Option<usize> {
    mons.iter().position(|m| x >= m.x && x < m.x + m.w && y >= m.y && y < m.y + m.h)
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

fn fits(h: HWND, m: Mon) -> bool {
    let mut r = RECT::default();
    unsafe {
        GetWindowRect(h, &mut r).is_ok()
            && r == (RECT { left: m.x, top: m.y, right: m.x + m.w, bottom: m.y + m.h - 1 })
            && windows::Win32::UI::HiDpi::GetDpiForWindow(h) == (m.scale * 96.0).round() as u32
    }
}

/// 画面構成が変わって位置や倍率が狂った板は、録音側で作り直すまで非表示にする。
pub fn open_overlays(app: &AppHandle, gen: u64, mons: &[Mon]) -> Result<Arc<AtomicBool>, String> {
    let invalid = Arc::new(AtomicBool::new(false));
    for (i, &m) in mons.iter().enumerate() {
        let win = build(app, &overlay_label(gen, i), "overlay.html", "指して話す (印)").map_err(|e| format!("印の板を出せませんでした: {e}"))?;
        // 画面ちょうどの大きさだと全画面のアプリと見なされることがあるので、下を 1px 空ける。
        win.set_position(PhysicalPosition::new(m.x, m.y)).map_err(|e| e.to_string())?;
        win.set_size(PhysicalSize::new(m.w as u32, (m.h - 1).max(1) as u32)).map_err(|e| e.to_string())?;
        win.set_ignore_cursor_events(true).map_err(|e| e.to_string())?;
        let h = hwnd(&win).ok_or("印の板の位置を確認できません")?;
        let handle = h.0 as isize;
        let changed = invalid.clone();
        win.on_window_event(move |event| {
            use tauri::WindowEvent::*;
            if matches!(event, Moved(_) | Resized(_) | ScaleFactorChanged { .. }) {
                let h = HWND(handle as *mut c_void);
                if !fits(h, m) {
                    changed.store(true, Ordering::Release);
                    unsafe { let _ = ShowWindow(h, SW_HIDE); }
                }
            }
        });
        if fits(h, m) {
            passive(&win, false);
        } else {
            invalid.store(true, Ordering::Release);
        }
    }
    Ok(invalid)
}

/// 終わりのカードを閉じる (その回のパスは記録の一覧に残っている)。
pub fn close_cards(app: &AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("card-") {
            let _ = win.destroy();
        }
    }
}

/// 停止時は、声や最後の指摘の保存を待つ前に表示だけを片付ける。
pub fn hide_boards(app: &AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("overlay-") {
            // 表示にも Win32 の SW_SHOWNOACTIVATE を使うため、停止時も同じ窓を直接隠す。
            if let Some(h) = hwnd(&win) {
                unsafe { let _ = ShowWindow(h, SW_HIDE); }
            } else {
                let _ = win.hide();
            }
        }
    }
}

pub fn close_boards(app: &AppHandle) {
    for (label, win) in app.webview_windows() {
        if label.starts_with("overlay-") {
            let _ = win.hide();
            let _ = win.destroy();
        }
    }
}

pub fn close_overlays(app: &AppHandle) {
    close_boards(app);
    for (label, win) in app.webview_windows() {
        if label.starts_with("bar-") {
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
    let win = build(app, &bar_label(gen), "bar.html", "指して話す (録音中)").map_err(|e| format!("録音の帯を出せませんでした: {e}"))?;
    let rect = place_bar(&win, mon);
    passive(&win, false);
    Ok(rect)
}

pub fn move_bar(app: &AppHandle, gen: u64, mon: &Mon) -> Option<RECT> {
    app.get_webview_window(&bar_label(gen)).map(|win| place_bar(&win, mon))
}

fn place_bar(win: &WebviewWindow, mon: &Mon) -> RECT {
    let (w, h) = ((440.0 * mon.scale) as i32, (52.0 * mon.scale) as i32);
    let work = work_area(mon);
    let (x, y) = (work.right - w - (12.0 * mon.scale) as i32, work.bottom - h - (8.0 * mon.scale) as i32);
    let _ = win.set_position(PhysicalPosition::new(x, y));
    let _ = win.set_size(PhysicalSize::new(w as u32, h as u32));
    RECT { left: x, top: y, right: x + w, bottom: y + h }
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

/// 試験の入口用。実際の帯に収まって表示されている通知だけを読む。
pub fn bar_message(app: &AppHandle, gen: u64) -> Option<String> {
    let win = app.get_webview_window(&bar_label(gen))?;
    let (tx, rx) = std::sync::mpsc::channel();
    const PROBE: &str = r#"(() => {
        const el = document.getElementById("notice");
        if (!el || !el.innerText) return "";
        const r = el.getBoundingClientRect();
        return r.height > 0 && r.top >= 0 && r.bottom <= innerHeight && el.scrollWidth <= el.clientWidth
          ? el.innerText : null;
    })()"#;
    win.eval_with_callback(PROBE, move |s| { let _ = tx.send(s); }).ok()?;
    let text = rx.recv_timeout(std::time::Duration::from_secs(1)).ok()?;
    serde_json::from_str(&text).ok()
}

/// 記録の一覧に、回が増えた・変わったことを知らせる。
pub fn sessions_changed(app: &AppHandle) {
    let _ = app.emit_to("hub", "sessions_changed", ());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_point_from_a_disconnected_monitor_has_no_destination() {
        let main = Mon { x: 0, y: 0, w: 1920, h: 1080, scale: 1.0, display: 1 };
        let right = Mon { x: 1920, ..main };
        assert_eq!(monitor_of(&[main, right], 1922, 500), Some(1));
        assert_eq!(monitor_of(&[main], 1922, 500), None);
        assert_eq!(monitor_of(&[main], -1, 500), None);
    }
}
