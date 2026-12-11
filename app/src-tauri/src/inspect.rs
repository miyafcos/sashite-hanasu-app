//! 指した所の部品を OS (UI Automation) に問う。呼ぶスレッドで COM を MTA で初期化しておくこと。
use std::ffi::c_void;
use windows::core::BSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER, SAFEARRAY};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetLBound, SafeArrayGetUBound, SafeArrayUnaccessData,
};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::{VariantClear, VariantToDouble, VariantToStringAlloc, VARIANT, VT_EMPTY, VT_UNKNOWN};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId, WindowFromPoint, GA_ROOT,
};

#[derive(Clone, Debug, Default)]
pub struct Window {
    pub hwnd: isize,
    pub exe: String,
    pub title: String,
    pub pid: u32,
}

#[derive(Clone, Debug, Default)]
pub struct TextLine {
    pub text: String,
    /// 画面の物理 px (左・上・幅・高さ)。
    pub rect: [f64; 4],
    pub font_size: Option<f64>,
    pub font_weight: Option<f64>,
    pub font_name: String,
    pub indent_leading: Option<f64>,
    pub indent_first: Option<f64>,
}

#[derive(Clone, Debug, Default)]
pub struct Part {
    pub name: String,
    pub kind: String,
    pub class: String,
    pub value: String,
    pub rect: [f64; 4],
    /// 外側から内側への部品の名前 (アプリの窓は含めない)。
    pub path: Vec<String>,
    pub line: Option<TextLine>,
}

fn title_of(h: HWND) -> String {
    let mut buf = [0u16; 512];
    let n = unsafe { GetWindowTextW(h, &mut buf) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

pub fn exe_of(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else { return String::new() };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, windows::core::PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize]).rsplit('\\').next().unwrap_or("").to_string()
    }
}

fn window_info(root: HWND) -> Window {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(root, Some(&mut pid)) };
    Window { hwnd: root.0 as isize, exe: exe_of(pid), title: title_of(root), pid }
}

/// その点の一番上のアプリの窓 (板はクリックを通すので、板の下の窓が返る)。
pub fn window_at(x: i32, y: i32) -> Window {
    let h = unsafe { WindowFromPoint(POINT { x, y }) };
    window_info(unsafe { GetAncestor(h, GA_ROOT) })
}

pub fn foreground() -> Window {
    window_info(unsafe { GetForegroundWindow() })
}

pub struct Inspector {
    uia: IUIAutomation,
}

fn rect4(r: RECT) -> [f64; 4] {
    [r.left as f64, r.top as f64, (r.right - r.left) as f64, (r.bottom - r.top) as f64]
}

fn number(v: &mut VARIANT) -> Option<f64> {
    unsafe {
        let vt = v.Anonymous.Anonymous.vt;
        let out = if vt == VT_UNKNOWN || vt == VT_EMPTY { None } else { VariantToDouble(v).ok() };
        let _ = VariantClear(v);
        out
    }
}

fn string(v: &mut VARIANT) -> String {
    unsafe {
        let vt = v.Anonymous.Anonymous.vt;
        let mut out = String::new();
        if vt != VT_UNKNOWN && vt != VT_EMPTY {
            if let Ok(p) = VariantToStringAlloc(v) {
                out = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const c_void));
            }
        }
        let _ = VariantClear(v);
        out
    }
}

fn doubles(sa: *mut SAFEARRAY) -> Vec<f64> {
    if sa.is_null() {
        return vec![];
    }
    unsafe {
        let lo = SafeArrayGetLBound(sa, 1).unwrap_or(0);
        let hi = SafeArrayGetUBound(sa, 1).unwrap_or(-1);
        let n = (hi - lo + 1).max(0) as usize;
        let mut p: *mut c_void = std::ptr::null_mut();
        let mut out = vec![];
        if SafeArrayAccessData(sa, &mut p).is_ok() && !p.is_null() {
            out = std::slice::from_raw_parts(p as *const f64, n).to_vec();
            let _ = SafeArrayUnaccessData(sa);
        }
        let _ = SafeArrayDestroy(sa);
        out
    }
}

fn text_of(b: windows::core::Result<BSTR>) -> String {
    b.map(|b| b.to_string()).unwrap_or_default()
}

impl Inspector {
    pub fn new() -> Result<Inspector, String> {
        let uia: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("部品の情報を問えません: {}", e.message()))?;
        Ok(Inspector { uia })
    }

    fn line_of(&self, range: &IUIAutomationTextRange) -> Option<TextLine> {
        unsafe {
            let _ = range.ExpandToEnclosingUnit(TextUnit_Line);
            let text = text_of(range.GetText(300)).trim_end_matches(['\r', '\n']).to_string();
            if text.trim().is_empty() || text.chars().all(|c| c == '\u{fffc}') {
                return None;
            }
            let boxes = range.GetBoundingRectangles().map(doubles).unwrap_or_default();
            let quads: Vec<&[f64]> = boxes.chunks(4).filter(|c| c.len() == 4 && c[2] > 0.0).collect();
            if quads.is_empty() {
                return None;
            }
            let left = quads.iter().map(|c| c[0]).fold(f64::MAX, f64::min);
            let top = quads.iter().map(|c| c[1]).fold(f64::MAX, f64::min);
            let right = quads.iter().map(|c| c[0] + c[2]).fold(f64::MIN, f64::max);
            let bottom = quads.iter().map(|c| c[1] + c[3]).fold(f64::MIN, f64::max);
            let attr = |id| range.GetAttributeValue(id).ok();
            Some(TextLine {
                text,
                rect: [left, top, right - left, bottom - top],
                font_size: attr(UIA_FontSizeAttributeId).as_mut().and_then(number),
                font_weight: attr(UIA_FontWeightAttributeId).as_mut().and_then(number),
                font_name: attr(UIA_FontNameAttributeId).as_mut().map(string).unwrap_or_default(),
                indent_leading: attr(UIA_IndentationLeadingAttributeId).as_mut().and_then(number),
                indent_first: attr(UIA_IndentationFirstLineAttributeId).as_mut().and_then(number),
            })
        }
    }

    fn element_at(&self, x: i32, y: i32) -> Option<IUIAutomationElement> {
        unsafe { self.uia.ElementFromPoint(POINT { x, y }).ok() }
    }

    /// Chromium 系は、最初の問い合わせで中身の無い窓を返す (段 0)。そのときは 1 回問い直す。
    fn element_warm(&self, x: i32, y: i32) -> Option<IUIAutomationElement> {
        let first = self.element_at(x, y)?;
        let bare = unsafe {
            text_of(first.CurrentClassName()).starts_with("Chrome_WidgetWin") && text_of(first.CurrentName()).is_empty()
        };
        if bare {
            std::thread::sleep(std::time::Duration::from_millis(150));
            return self.element_at(x, y).or(Some(first));
        }
        Some(first)
    }

    /// 最初の 1 回 (Chromium に部品の情報を出させる)。
    pub fn warm_up(&self, x: i32, y: i32) {
        let _ = self.element_at(x, y);
    }

    fn text_pattern(&self, el: &IUIAutomationElement) -> Option<IUIAutomationTextPattern> {
        unsafe {
            let walker = self.uia.ControlViewWalker().ok()?;
            let mut cur = Some(el.clone());
            for _ in 0..12 {
                let e = cur?;
                if let Ok(tp) = e.GetCurrentPatternAs::<IUIAutomationTextPattern>(UIA_TextPatternId) {
                    return Some(tp);
                }
                cur = walker.GetParentElement(&e).ok();
            }
            None
        }
    }

    /// その点の行 (文字の層がある部品だけ)。
    pub fn line_at(&self, x: i32, y: i32) -> Option<TextLine> {
        let el = self.element_warm(x, y)?;
        let tp = self.text_pattern(&el)?;
        let range = unsafe { tp.RangeFromPoint(POINT { x, y }).ok()? };
        let line = self.line_of(&range)?;
        // 点から大きく外れた行 (いちばん近い行を返すアプリがある) は使わない。
        let [l, t, w, h] = line.rect;
        let (fx, fy) = (x as f64, y as f64);
        if fy < t - 4.0 || fy > t + h + 4.0 || fx < l - 40.0 || fx > l + w + 40.0 {
            return None;
        }
        Some(line)
    }

    pub fn part_at(&self, x: i32, y: i32) -> Option<Part> {
        let el = self.element_warm(x, y)?;
        unsafe {
            let mut path = vec![];
            if let Ok(walker) = self.uia.ControlViewWalker() {
                let mut cur = walker.GetParentElement(&el).ok();
                for _ in 0..6 {
                    let Some(e) = cur else { break };
                    let ctype = e.CurrentControlType().map(|c| c.0).unwrap_or(0);
                    if ctype == UIA_WindowControlTypeId.0 && walker.GetParentElement(&e).map(|p| {
                        p.CurrentControlType().map(|c| c.0).unwrap_or(0) == UIA_PaneControlTypeId.0
                            && text_of(p.CurrentClassName()) == "#32769"
                    }).unwrap_or(false) {
                        break; // アプリの窓の外 (デスクトップ) まで来た
                    }
                    let name = text_of(e.CurrentName());
                    let kind = text_of(e.CurrentLocalizedControlType());
                    if !name.is_empty() || !kind.is_empty() {
                        path.push(if name.is_empty() { kind } else { format!("{kind}「{}」", short(&name, 30)) });
                    }
                    cur = walker.GetParentElement(&e).ok();
                }
            }
            path.reverse();
            let value = el
                .GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                .and_then(|p| p.CurrentValue())
                .map(|b| b.to_string())
                .unwrap_or_default();
            Some(Part {
                name: text_of(el.CurrentName()),
                kind: text_of(el.CurrentLocalizedControlType()),
                class: text_of(el.CurrentClassName()),
                value,
                rect: el.CurrentBoundingRectangle().map(rect4).unwrap_or_default(),
                path,
                line: self.line_at(x, y),
            })
        }
    }
}

pub fn short(text: &str, limit: usize) -> String {
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= limit {
        flat
    } else {
        flat.chars().take(limit).collect::<String>() + "…"
    }
}
