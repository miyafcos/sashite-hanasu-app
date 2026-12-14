//! 録音中のマウスの見張り (WH_MOUSE_LL)。
//! 指す・囲む・なぞるの間は、左ボタンを下のアプリに渡さずに印にする。動き・ホイール・右ボタンは渡す。
//! 操作もの間は全部渡して、クリックの位置だけ記録する。録音の帯 (PASS の範囲) の上は常に渡す。
//! 操作もの写真は、クリックをアプリに渡す前に写し始める (押した後の画面ではなく、押した時の画面を残すため)。
use crate::capture::{self, Image};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, MSG,
    MSLLHOOKSTRUCT, WH_MOUSE_LL, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_MOUSEHWHEEL, WM_QUIT,
};

pub const POINT: u8 = 0;
pub const BOX: u8 = 1;
pub const TRACE: u8 = 2;
pub const OPERATE: u8 = 3;

pub fn tool_name(tool: u8) -> &'static str {
    match tool {
        BOX => "box",
        TRACE => "trace",
        OPERATE => "operate",
        _ => "point",
    }
}

#[derive(Clone)]
pub enum Input {
    Down(i32, i32),
    Move(i32, i32),
    Up(i32, i32),
    Wheel(i32, i32),
    /// 操作もの間のクリック (下のアプリにも渡した)。写真はアプリに渡す前に写し始めた物。
    Click(i32, i32, Option<Arc<Shot>>),
}

/// クリックの前に写し始めた画面の写真 (写し終わるのを待てる)。
pub struct Shot {
    /// 写した範囲 (画面の物理 px)。
    pub rect: RECT,
    slot: Mutex<ShotState>,
    ready: Condvar,
}

#[derive(Default)]
struct ShotState {
    /// 画面の中身が決まった (このあとクリックを渡してよい)。
    fixed: bool,
    result: Option<Result<Image, String>>,
}

impl Shot {
    /// 別のスレッドで写し始める。
    pub fn start(rect: RECT) -> Arc<Shot> {
        let shot = Arc::new(Shot { rect, slot: Mutex::new(ShotState::default()), ready: Condvar::new() });
        let s = shot.clone();
        std::thread::spawn(move || {
            let r = s.rect;
            let mark_fixed = || {
                if let Ok(mut st) = s.slot.lock() {
                    st.fixed = true;
                }
                s.ready.notify_all();
            };
            let result = capture::capture_then(r.left, r.top, r.right - r.left, r.bottom - r.top, mark_fixed);
            if let Ok(mut st) = s.slot.lock() {
                st.fixed = true;
                st.result = Some(result);
            }
            s.ready.notify_all();
        });
        shot
    }

    /// 画面の中身が決まるまで待つ (limit まで)。決まったら true。
    pub fn wait(&self, limit: Duration) -> bool {
        let Ok(st) = self.slot.lock() else { return false };
        match self.ready.wait_timeout_while(st, limit, |st| !st.fixed) {
            Ok((st, _)) => st.fixed,
            Err(_) => false,
        }
    }

    /// 写した物を受け取る (limit まで待つ)。受け取れるのは 1 回だけ。
    pub fn take(&self, limit: Duration) -> Option<Result<Image, String>> {
        let st = self.slot.lock().ok()?;
        let (mut st, _) = self.ready.wait_timeout_while(st, limit, |st| st.result.is_none()).ok()?;
        st.result.take()
    }
}

/// クリックをアプリに渡す前に写し終わるのを待つ長さ。これを過ぎたら待たずに渡す
/// (見張りが長く止まると、Windows が見張りを外すため。写真は写し始めた物をそのまま使う)。
const SHOT_HOLD: Duration = Duration::from_millis(80);

/// 操作もで最後に写し始めた写真 (ボタンを上げるときにも、画面の中身が決まるのを待つため)。
static LAST_SHOT: Mutex<Option<Arc<Shot>>> = Mutex::new(None);

/// 押した画面を写し始め、少しだけ待つ (見張りの中と試験の入口から呼ぶ)。
pub fn shot_before_click(x: i32, y: i32) -> Option<Arc<Shot>> {
    let rect = monitor_at(x, y)?;
    let shot = Shot::start(rect);
    shot.wait(SHOT_HOLD);
    if let Ok(mut last) = LAST_SHOT.lock() {
        // 待っている間に止められたら、写真を持ち越さない (止めたあとは上げる操作を見ないため)
        *last = if is_active() { Some(shot.clone()) } else { None };
    }
    Some(shot)
}

/// 多くのボタンやリンクは、ボタンを上げたときに動く。上げる前に、画面の中身が決まるのをもう一度だけ待つ。
fn settle_before_release() {
    let shot = LAST_SHOT.lock().ok().and_then(|mut s| s.take());
    if let Some(shot) = shot {
        shot.wait(SHOT_HOLD);
    }
}

// キーの内容は扱わない。最後の入力時刻が単なるポインター移動かを区別する。
static MOTION_TIME: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn was_motion(time: u32) -> bool {
    MOTION_TIME.load(Ordering::Relaxed) == time
}

static TOOL: AtomicU8 = AtomicU8::new(POINT);
static PRESSED: AtomicBool = AtomicBool::new(false);
/// 見張りが左ボタンを預かってよいか。止めるキー・止めるボタンで、録音の流れを待たずにすぐ下ろす。
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// 左ボタンをすぐ全部アプリに返す (録音の流れが詰まっていても効く)。
pub fn release() {
    ACTIVE.store(false, Ordering::SeqCst);
    PRESSED.store(false, Ordering::SeqCst);
    if let Ok(mut last) = LAST_SHOT.lock() {
        *last = None;
    }
}

pub fn is_active() -> bool {
    ACTIVE.load(Ordering::SeqCst)
}
static PASS: Mutex<Vec<RECT>> = Mutex::new(Vec::new());
static SINK: Mutex<Option<Sender<(Input, Option<isize>)>>> = Mutex::new(None);
/// 画面ごとの範囲 (操作もの写真で、押した画面を写すため)。
static MONITORS: Mutex<Vec<RECT>> = Mutex::new(Vec::new());

pub fn set_monitors(rects: Vec<RECT>) {
    *MONITORS.lock().unwrap() = rects;
}

fn monitor_at(x: i32, y: i32) -> Option<RECT> {
    MONITORS.lock().ok()?.iter().find(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom).copied()
}

pub fn set_tool(tool: u8) {
    TOOL.store(tool.min(OPERATE), Ordering::SeqCst);
}

pub fn tool() -> u8 {
    TOOL.load(Ordering::SeqCst)
}

/// 帯やカードの範囲 (画面の物理 px)。この上のクリックは常にアプリに渡す。
pub fn set_pass(rects: Vec<RECT>) {
    *PASS.lock().unwrap() = rects;
}

fn passes(x: i32, y: i32) -> bool {
    PASS.lock().map(|r| r.iter().any(|r| x >= r.left && x < r.right && y >= r.top && y < r.bottom)).unwrap_or(false)
}

fn send(input: Input, display: Option<isize>) {
    if let Ok(sink) = SINK.lock() {
        if let Some(tx) = sink.as_ref() {
            let _ = tx.send((input, display));
        }
    }
}

/// 録音中もふつうに押せる窓。タスクバーと、そこから開く物 (隠れたアイコンの一覧・サムネイル)。
/// ほかのアプリのメニュー (#32768) は入れない (メニューの項目にも印を付けられるように)。
/// このアプリのメニュー (タスクトレイのアイコンのメニュー) は、このアプリの窓として渡す。
const SYSTEM_UI: &[&str] = &["Shell_TrayWnd", "Shell_SecondaryTrayWnd", "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland", "TaskListThumbnailWnd"];
/// タスクバーから開く、Windows の画面 (スタート・検索・通知・クイック設定) の持ち主。
const SHELL_HOSTS: &[&str] = &["startmenuexperiencehost.exe", "searchhost.exe", "shellexperiencehost.exe", "shellhost.exe"];

/// 窓の持ち主の exe の名前 (小文字)。カーネルに聞くだけで、窓にはメッセージを送らない。
fn process_name(pid: u32) -> String {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 520];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..len as usize]);
        path.rsplit('\\').next().unwrap_or("").to_ascii_lowercase()
    }
}

/// 録音中もふつうに押せる窓か (クラスの名前と持ち主から)。
fn is_system_ui(class: &str, pid: u32) -> bool {
    if SYSTEM_UI.contains(&class) {
        return true;
    }
    // タスクバーの右クリックのメニュー (Windows 11) は、エクスプローラーの XAML の吹き出し
    let shell_popup = class == "Xaml_WindowedPopupClass" || class == "Windows.UI.Core.CoreWindow";
    shell_popup && {
        let name = process_name(pid);
        SHELL_HOSTS.contains(&name.as_str()) || (class == "Xaml_WindowedPopupClass" && name == "explorer.exe")
    }
}

/// 押した所のいちばん手前の窓が、タスクバー・メニュー・このアプリの窓 (帯・一覧・設定) なら true。
/// 見張りの中で呼ぶので、ほかのアプリに知らせ (メッセージ) を送る関数は使わない (相手が固まっていると見張りも止まるため)。
/// 窓は手前から順に見て、透けている窓 (印の板など)・隠れた窓・最小化した窓は飛ばす。
pub fn over_ui(x: i32, y: i32) -> bool {
    use windows::core::BOOL;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetClassNameW, GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        GWL_EXSTYLE, WS_EX_TRANSPARENT,
    };
    struct Find {
        x: i32,
        y: i32,
        own: u32,
        hit: Option<bool>,
    }
    unsafe extern "system" fn each(hwnd: HWND, lp: LPARAM) -> BOOL {
        let f = &mut *(lp.0 as *mut Find);
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0 {
            return BOOL(1);
        }
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() || !(f.x >= r.left && f.x < r.right && f.y >= r.top && f.y < r.bottom) {
            return BOOL(1);
        }
        let mut cloaked = 0u32;
        let _ = DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut std::ffi::c_void, 4);
        if cloaked != 0 {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut buf).max(0) as usize;
        let class = String::from_utf16_lossy(&buf[..n]);
        f.hit = Some(pid == f.own || is_system_ui(&class, pid));
        BOOL(0)
    }
    let mut f = Find { x, y, own: std::process::id(), hit: None };
    unsafe {
        let _ = EnumWindows(Some(each), LPARAM(&mut f as *mut Find as isize));
    }
    f.hit.unwrap_or(false)
}

/// 見張りの判断 (試験のため、フックの外に出してある)。true = 下のアプリに渡さない。
pub fn decide(kind: u32, x: i32, y: i32, tool: u8, pressed: &AtomicBool) -> (bool, Option<Input>) {
    decide_over(kind, x, y, tool, pressed, false)
}

/// ui: 押した所が、録音中もふつうに押せる窓 (over_ui) か。
pub fn decide_over(kind: u32, x: i32, y: i32, tool: u8, pressed: &AtomicBool, ui: bool) -> (bool, Option<Input>) {
    match kind {
        WM_LBUTTONDOWN => {
            if ui || passes(x, y) {
                pressed.store(false, Ordering::SeqCst);
                (false, None)
            } else if tool == OPERATE {
                pressed.store(false, Ordering::SeqCst);
                (false, Some(Input::Click(x, y, None)))
            } else {
                pressed.store(true, Ordering::SeqCst);
                (true, Some(Input::Down(x, y)))
            }
        }
        WM_LBUTTONUP => {
            if pressed.swap(false, Ordering::SeqCst) {
                (true, Some(Input::Up(x, y)))
            } else {
                (false, None)
            }
        }
        WM_MOUSEMOVE => (false, Some(Input::Move(x, y))),
        // そのまま下へ渡す。部品や窓の問い合わせはフックでは行わない。
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => (false, Some(Input::Wheel(x, y))),
        _ => (false, None),
    }
}

unsafe extern "system" fn hook(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 && ACTIVE.load(Ordering::SeqCst) {
        let info = &*(lparam.0 as *const MSLLHOOKSTRUCT);
        let kind = wparam.0 as u32;
        if kind == WM_MOUSEMOVE {
            MOTION_TIME.store(info.time, Ordering::Relaxed);
        }
        let ui = kind == WM_LBUTTONDOWN && over_ui(info.pt.x, info.pt.y);
        let (swallow, mut input) = decide_over(kind, info.pt.x, info.pt.y, tool(), &PRESSED, ui);
        // 押した画面の情報は、写真待ちやキュー待ちの前に取る。部品の照会はしない。
        let display = matches!(input, Some(Input::Down(..) | Input::Up(..) | Input::Click(..)))
            .then(|| crate::ui::display_at(info.pt.x, info.pt.y));
        if let Some(Input::Click(x, y, shot)) = input.as_mut() {
            *shot = shot_before_click(*x, *y);
        } else if wparam.0 as u32 == WM_LBUTTONUP && !swallow {
            settle_before_release();
        }
        if let Some(input) = input {
            send(input, display);
        }
        if swallow {
            return LRESULT(1);
        }
    }
    CallNextHookEx(None, code, wparam, lparam)
}

pub struct Hook {
    thread: u32,
}

impl Hook {
    pub fn install(sink: Sender<(Input, Option<isize>)>) -> Result<Hook, String> {
        *SINK.lock().unwrap() = Some(sink);
        PRESSED.store(false, Ordering::SeqCst);
        ACTIVE.store(true, Ordering::SeqCst);
        let (tx, rx) = channel();
        std::thread::spawn(move || unsafe {
            let module = GetModuleHandleW(None).ok();
            let handle = SetWindowsHookExW(WH_MOUSE_LL, Some(hook), module.map(|m| m.into()), 0);
            match handle {
                Ok(h) => {
                    let _ = tx.send(Ok(GetCurrentThreadId()));
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                    let _ = UnhookWindowsHookEx(h);
                }
                Err(e) => {
                    let _ = tx.send(Err(format!("マウスの見張りを始められませんでした: {}", e.message())));
                }
            }
        });
        let thread = match rx.recv().map_err(|_| "マウスの見張りが始まりません".to_string()).and_then(|r| r) {
            Ok(t) => t,
            Err(e) => {
                release();
                return Err(e);
            }
        };
        Ok(Hook { thread })
    }
}

impl Drop for Hook {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        *SINK.lock().unwrap() = None;
        release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn point_tools_keep_the_left_button_and_operate_passes_it() {
        let pressed = AtomicBool::new(false);
        let (swallow, input) = decide(WM_LBUTTONDOWN, 10, 10, POINT, &pressed);
        assert!(swallow && matches!(input, Some(Input::Down(10, 10))));
        let (swallow, input) = decide(WM_LBUTTONUP, 12, 10, POINT, &pressed);
        assert!(swallow && matches!(input, Some(Input::Up(12, 10))));
        // 押していない上げは渡す (録音の前に押したボタンなど)
        assert!(!decide(WM_LBUTTONUP, 12, 10, POINT, &pressed).0);
        let (swallow, input) = decide(WM_LBUTTONDOWN, 5, 5, OPERATE, &pressed);
        assert!(!swallow && matches!(input, Some(Input::Click(5, 5, None))));
        assert!(!decide(WM_LBUTTONUP, 5, 5, OPERATE, &pressed).0);
        // 動きは渡す (止めるとマウスが動かなくなる)
        assert!(!decide(WM_MOUSEMOVE, 1, 1, BOX, &pressed).0);
        for msg in [WM_MOUSEWHEEL, WM_MOUSEHWHEEL] {
            assert!(matches!(decide(msg, 7, 8, TRACE, &pressed), (false, Some(Input::Wheel(7, 8)))));
        }
    }

    #[test]
    fn shot_started_before_the_click_can_be_taken_later() {
        // 写すのは左上の 4x4 px だけ (メモリの中だけで、保存しない)
        let shot = Shot::start(RECT { left: 0, top: 0, right: 4, bottom: 4 });
        let image = shot.take(Duration::from_secs(5)).expect("写し終わらない").expect("写せない");
        assert_eq!((image.width, image.height), (4, 4));
        assert!(shot.take(Duration::from_millis(1)).is_none(), "受け取りは 1 回だけ");
    }

    /// 画面 1 枚を写す時間 (クリックを止めておく長さの見当)。cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn time_a_full_screen_shot() {
        use windows::Win32::Foundation::{LPARAM, TRUE};
        use windows::Win32::Graphics::Gdi::{EnumDisplayMonitors, HDC, HMONITOR};
        use windows::Win32::UI::HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2};
        unsafe extern "system" fn each(_: HMONITOR, _: HDC, r: *mut RECT, list: LPARAM) -> windows::core::BOOL {
            (*(list.0 as *mut Vec<RECT>)).push(*r);
            TRUE
        }
        let mut rects: Vec<RECT> = vec![];
        unsafe {
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let _ = EnumDisplayMonitors(None, None, Some(each), LPARAM(&mut rects as *mut _ as isize));
        }
        for r in rects.iter().copied().flat_map(|r| std::iter::repeat(r).take(4)) {
            let (w, h) = (r.right - r.left, r.bottom - r.top);
            let started = std::time::Instant::now();
            let shot = Shot::start(r);
            let held = shot.wait(SHOT_HOLD);
            let fixed_at = started.elapsed();
            let ok = shot.take(Duration::from_secs(5)).map(|r| r.is_ok()).unwrap_or(false);
            println!("{w}x{h}: 80ms 以内={held} 中身が決まる={fixed_at:?} 写せた={ok} 写し終わり={:?}", started.elapsed());
        }
    }

    #[test]
    fn clicks_on_the_taskbar_and_own_windows_pass() {
        let pressed = AtomicBool::new(false);
        let (swallow, input) = decide_over(WM_LBUTTONDOWN, 10, 10, POINT, &pressed, true);
        assert!(!swallow && input.is_none());
        assert!(!decide_over(WM_LBUTTONUP, 10, 10, POINT, &pressed, false).0);
        // 操作もでも、タスクバーのクリックは印にしない
        let (swallow, input) = decide_over(WM_LBUTTONDOWN, 10, 10, OPERATE, &pressed, true);
        assert!(!swallow && input.is_none());
    }

    /// タスクバーの上は「押せる窓」と判断する (主の画面の下の端。タスクバーを自動で隠す設定では飛ばす)
    #[test]
    fn taskbar_is_found_as_system_ui() {
        use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetWindowRect};
        let tray = unsafe { FindWindowW(&windows::core::HSTRING::from("Shell_TrayWnd"), None) };
        let Ok(tray) = tray else { return };
        let mut r = RECT::default();
        unsafe {
            let _ = GetWindowRect(tray, &mut r);
        }
        if r.bottom - r.top < 8 {
            return;
        }
        let started = std::time::Instant::now();
        let found = over_ui(r.right - 4, r.bottom - 4);
        assert!(found, "タスクバー {r:?}");
        assert!(started.elapsed() < Duration::from_millis(20), "{:?}", started.elapsed());
    }

    #[test]
    fn clicks_on_the_bar_always_pass() {
        let pressed = AtomicBool::new(false);
        set_pass(vec![RECT { left: 100, top: 0, right: 300, bottom: 40 }]);
        let (swallow, input) = decide(WM_LBUTTONDOWN, 150, 20, BOX, &pressed);
        assert!(!swallow && input.is_none());
        assert!(!decide(WM_LBUTTONUP, 150, 20, BOX, &pressed).0);
        set_pass(vec![]);
    }
}
