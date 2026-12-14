//! 指した所の部品を OS (UI Automation) に問う。呼ぶスレッドで COM を MTA で初期化しておくこと。
use std::cell::OnceCell;
use std::ffi::c_void;
use windows::core::BSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, POINT, RECT};
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER, SAFEARRAY};
use windows::Win32::System::Ole::{
    SafeArrayAccessData, SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize, SafeArrayGetLBound,
    SafeArrayGetUBound, SafeArrayUnaccessData,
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

pub(crate) fn title_of(h: HWND) -> String {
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
pub fn root_at(x: i32, y: i32) -> HWND {
    unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) }
}

pub fn window_at(x: i32, y: i32) -> Window {
    window_info(root_at(x, y))
}

pub fn foreground() -> Window {
    window_info(unsafe { GetForegroundWindow() })
}

pub struct Inspector {
    uia: IUIAutomation,
    // 追跡スレッドで初めて位置を調べる時にだけ作る。値は毎回更新する。
    bounds_request: OnceCell<IUIAutomationCacheRequest>,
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

/// スクロールできない内側の部品がパターンを持っていても、外側を探す。
fn scrollable_ancestor<E, P>(
    mut element: E,
    mut pattern: impl FnMut(&E) -> Option<(P, f64, f64)>,
    mut parent: impl FnMut(&E) -> Option<E>,
) -> Option<(E, P)> {
    for _ in 0..12 {
        if let Some((scroll, x, y)) = pattern(&element) {
            if x >= 0.0 || y >= 0.0 {
                return Some((element, scroll));
            }
        }
        element = parent(&element)?;
    }
    None
}

/// 追跡中に同じ親のスクロール率を共有するための ID。取得できなければ個別に調べる。
fn runtime_id(el: &IUIAutomationElement) -> Option<Vec<i32>> {
    unsafe {
        let array = el.GetRuntimeId().ok()?;
        if array.is_null() {
            return None;
        }
        // SAFEARRAY は呼び出し側の所有。途中で取得に失敗しても解放する。
        let read = || {
            if SafeArrayGetDim(array) != 1 || SafeArrayGetElemsize(array) as usize != std::mem::size_of::<i32>() {
                return None;
            }
            let lo = SafeArrayGetLBound(array, 1).ok()?;
            let hi = SafeArrayGetUBound(array, 1).ok()?;
            if !(0..256).contains(&hi.checked_sub(lo)?) {
                return None;
            }
            let mut id = Vec::new();
            for index in lo..=hi {
                let mut value = 0i32;
                SafeArrayGetElement(array, &index, std::ptr::addr_of_mut!(value).cast()).ok()?;
                id.push(value);
            }
            Some(id)
        };
        let id = read();
        let _ = SafeArrayDestroy(array);
        id
    }
}

impl Inspector {
    pub fn new() -> Result<Inspector, String> {
        let uia: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
            .map_err(|e| format!("部品の情報を問えません: {}", e.message()))?;
        Ok(Inspector { uia, bounds_request: OnceCell::new() })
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

    /// 追跡専用の接続。応答が遅いアプリでほかの印まで古いままにしない。
    pub fn for_tracking() -> Option<Self> {
        use windows::core::Interface;
        unsafe {
            let uia: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER).ok()?;
            let _ = uia.SetConnectionTimeout(250);
            let _ = uia.SetTransactionTimeout(250);
            Some(Self { uia: uia.cast().ok()?, bounds_request: OnceCell::new() })
        }
    }

    /// 画面外かどうかと範囲を一度に取得する。空の矩形と UIA の失敗は区別する。
    pub fn tracked_rect(&self, el: &IUIAutomationElement) -> windows::core::Result<(bool, RECT)> {
        unsafe {
            let request = if let Some(request) = self.bounds_request.get() {
                request
            } else {
                let request = self.uia.CreateCacheRequest()?;
                request.SetTreeScope(TreeScope_Element)?;
                request.SetAutomationElementMode(AutomationElementMode_None)?;
                request.AddProperty(UIA_IsOffscreenPropertyId)?;
                request.AddProperty(UIA_BoundingRectanglePropertyId)?;
                self.bounds_request.get_or_init(|| request)
            };
            let cached = el.BuildUpdatedCache(request)?;
            Ok((cached.CachedIsOffscreen()?.as_bool(), cached.CachedBoundingRectangle()?))
        }
    }

    /// 初回照会の一時エラーを「部品がない」に変換せず、追跡側で再試行できるようにする。
    pub fn tracking_at(&self, x: i32, y: i32) -> windows::core::Result<IUIAutomationElement> {
        let first = unsafe { self.uia.ElementFromPoint(POINT { x, y })? };
        let bare = unsafe {
            text_of(first.CurrentClassName()).starts_with("Chrome_WidgetWin") && text_of(first.CurrentName()).is_empty()
        };
        if bare {
            std::thread::sleep(std::time::Duration::from_millis(150));
            return unsafe { self.uia.ElementFromPoint(POINT { x, y }) };
        }
        Ok(first)
    }

    pub fn same_at(&self, el: &IUIAutomationElement, x: i32, y: i32) -> windows::core::Result<bool> {
        unsafe {
            let now = self.uia.ElementFromPoint(POINT { x, y })?;
            Ok(self.uia.CompareElements(el, &now)?.as_bool())
        }
    }

    pub fn tracked_scroll_parent(
        &self,
        el: &IUIAutomationElement,
    ) -> Option<(IUIAutomationScrollPattern, Option<Vec<i32>>)> {
        unsafe {
            let walker = self.uia.ControlViewWalker().ok()?;
            let (owner, pattern) = scrollable_ancestor(
                el.clone(),
                |e| {
                    let scroll = e.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).ok()?;
                    let x = scroll.CurrentHorizontalScrollPercent().ok()?;
                    let y = scroll.CurrentVerticalScrollPercent().ok()?;
                    Some((scroll, x, y))
                },
                |e| {
                    if e.CurrentControlType().ok()? == UIA_WindowControlTypeId {
                        return None;
                    }
                    walker.GetParentElement(e).ok()
                },
            )?;
            Some((pattern, runtime_id(&owner)))
        }
    }

    fn element_at(&self, x: i32, y: i32) -> Option<IUIAutomationElement> {
        unsafe { self.uia.ElementFromPoint(POINT { x, y }).ok() }
    }

    /// Chromium 系は、最初の問い合わせで中身の無い窓を返す (段 0)。そのときは 1 回問い直す。
    pub(crate) fn element_warm(&self, x: i32, y: i32) -> Option<IUIAutomationElement> {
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

#[cfg(test)]
mod tests {
    use super::scrollable_ancestor;

    #[test]
    fn scroll_pattern_skips_both_disabled_axes_and_uses_nearest_movable_parent() {
        let levels = [None, Some((-1.0, -1.0)), Some((-1.0, 0.0)), Some((75.0, -1.0))];
        let parent = |&n: &usize| (n + 1 < levels.len()).then_some(n + 1);
        let found = scrollable_ancestor(0usize, |&n| levels[n].map(|(x, y)| (n, x, y)), parent);
        assert_eq!(found, Some((2, 2)));
        assert_eq!(scrollable_ancestor(0usize, |_| Some(((), -1.0, -1.0)), parent), None);
    }
}
