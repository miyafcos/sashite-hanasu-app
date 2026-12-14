//! 試験の入口。環境変数 SASHITE_TEST_PORT があるときだけ、127.0.0.1 のその番号で 1 行ずつの JSON の命令を受ける。
//! ふだん (変数なし) は開かない。利用者のマウスとキーを使わずに、指す・囲む・なぞるを試すため。
use crate::recorder::Cmd;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc::{channel, Sender};
use std::time::Duration;

pub fn maybe_start(tx: Sender<Cmd>) {
    let Ok(port) = std::env::var("SASHITE_TEST_PORT") else { return };
    let Ok(port) = port.parse::<u16>() else { return };
    std::thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else { return };
        for stream in listener.incoming().flatten() {
            let mut writer = match stream.try_clone() {
                Ok(w) => w,
                Err(_) => continue,
            };
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let answer = match serde_json::from_str::<Value>(&line) {
                    Ok(cmd) => {
                        let (reply_tx, reply_rx) = channel();
                        if tx.send(Cmd::Test(cmd, reply_tx)).is_err() {
                            return;
                        }
                        reply_rx.recv_timeout(Duration::from_secs(90)).unwrap_or(json!({"ok": false, "error": "答えがありません"}))
                    }
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                };
                if writeln!(writer, "{answer}").is_err() {
                    break;
                }
            }
        }
    });
}

/// 座標だけを調べる試験では、利用者の窓を調べたり写したりしない。
pub fn geometry_only() -> bool {
    std::env::var_os("SASHITE_TEST_GEOMETRY").is_some()
}

/// 試験の入口専用。各 WebView で最後に描いた座標を記録する。画像や任意の JS は受け渡さない。
pub fn overlays(app: &tauri::AppHandle, gen: u64, mons: &[crate::mark::Mon]) -> Value {
    use tauri::Manager;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowDisplayAffinity, GetWindowRect, IsWindowVisible};
    const PROBE: &str = r#"(() => {
      if (!ctx.probe) {
        ctx.probe = [];
        for (const op of ["clearRect", "arc", "strokeRect", "moveTo", "lineTo", "fillText"]) {
          const fn = ctx[op];
          ctx[op] = function(...args) {
            if (op === "clearRect") this.probe = [];
            else this.probe.push([op, ...args]);
            return fn.apply(this, args);
          };
        }
      }
      return { marks, live, hover, drawn: ctx.probe, dpr: devicePixelRatio,
        size: [canvas.width, canvas.height], inner: [innerWidth, innerHeight] };
    })()"#;
    let mut boards = vec![];
    for (i, m) in mons.iter().enumerate() {
        let label = crate::ui::overlay_label(gen, i);
        let Some(win) = app.get_webview_window(&label) else { continue };
        let Ok(handle) = win.hwnd() else { continue };
        let h = HWND(handle.0);
        let mut rect = RECT::default();
        let mut affinity = 0;
        let (dpi, visible) = unsafe {
            let _ = GetWindowDisplayAffinity(h, &mut affinity);
            let _ = GetWindowRect(h, &mut rect);
            (GetDpiForWindow(h), IsWindowVisible(h).as_bool())
        };
        let (tx, rx) = channel();
        let _ = win.eval_with_callback(PROBE, move |s| { let _ = tx.send(s); });
        let state = rx.recv_timeout(Duration::from_secs(2)).ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok());
        boards.push(json!({"label": label, "hwnd": h.0 as isize, "dpi": dpi, "visible": visible, "affinity": affinity,
            "monitor": [m.x,m.y,m.x+m.w,m.y+m.h], "rect": [rect.left,rect.top,rect.right,rect.bottom], "state": state}));
    }
    json!({"boards": boards})
}

/// 入力先と分けたデスクトップでは画面全体の BitBlt が拒否される。
/// 通し試験で指定した見本 1 窓だけに、メモリ上の同じ位置へ描いてもらう。
#[cfg(debug_assertions)]
pub fn draw_fixture(dc: windows::Win32::Graphics::Gdi::HDC, x: i32, y: i32) -> Option<windows::core::Result<()>> {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, SelectObject, SRCCOPY,
    };
    use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    std::env::var_os("SASHITE_TEST_PORT")?;
    let raw = std::env::var("SASHITE_TEST_FIXTURE").ok()?;
    let h = HWND(raw.parse::<isize>().unwrap_or_default() as *mut _);
    let mut r = RECT::default();
    let mut run = || unsafe {
        GetWindowRect(h, &mut r)?;
        if !crate::inspect::title_of(h).starts_with("SASHITE-PROBE-HTML") {
            return Err(windows::core::Error::from_hresult(windows::Win32::Foundation::E_INVALIDARG));
        }
        // PrintWindow は DC の原点を窓の左上に戻すので、窓だけ別の DC に描いてから置く。
        let (w, height) = (r.right - r.left, r.bottom - r.top);
        let local = CreateCompatibleDC(Some(dc));
        let bmp = CreateCompatibleBitmap(dc, w, height);
        let old = SelectObject(local, bmp.into());
        let result = PrintWindow(h, local, PRINT_WINDOW_FLAGS(2)).ok()
            .and_then(|_| BitBlt(dc, r.left - x, r.top - y, w, height, Some(local), 0, 0, SRCCOPY));
        SelectObject(local, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(local);
        result
    };
    Some(run())
}

/// 保存した写真を開かず、見本の 1 番の印の左右端 (各 5×5px) の赤の数だけを出す。
#[cfg(debug_assertions)]
pub fn count_red(number: u32, img: &crate::capture::Image) {
    if number > 2 || std::env::var_os("SASHITE_TEST_PORT").is_none() {
        return;
    }
    let Ok(coords) = std::env::var("SASHITE_TEST_RED") else { return };
    let Ok([x, y]) = serde_json::from_str::<[i32; 2]>(&coords) else { return };
    if !(20..img.width-20).contains(&x) || !(2..img.height-2).contains(&y) {
        return;
    }
    let mut count = 0;
    for cx in [x - 18, x + 18] {
        for iy in y - 2..=y + 2 {
            for ix in cx - 2..=cx + 2 {
                let i = ((iy * img.width + ix) * 4) as usize;
                if img.bgra[i + 2] > 180 && img.bgra[i + 1] < 90 && img.bgra[i] < 90 {
                    count += 1;
                }
            }
        }
    }
    eprintln!("test-red {number} {count}");
}
