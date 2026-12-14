//! 移動先を特定できないときだけ使う。48×48 px の元画像はこの場で捨てる。
//! 画面・録音のファイルやログに位置比較用のデータを出さない。
use super::{contains, visible, Point};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

const SIDE: i32 = 48;
const BLOCK: usize = 4;
const CELLS: usize = SIDE as usize / BLOCK;

/// 文字やキーの種類は取得せず、前面の窓で入力があった時刻だけを見る。
#[derive(Default)]
pub(super) struct Inputs {
    previous: Option<(u32, isize)>,
}

impl Inputs {
    pub fn changed(&mut self) -> Option<isize> {
        if !crate::mouse::is_active() {
            return None;
        }
        let mut input = LASTINPUTINFO { cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32, ..Default::default() };
        unsafe {
            GetLastInputInfo(&mut input).ok().ok()?;
        }
        let hwnd = unsafe { GetForegroundWindow() }.0 as isize;
        let (time, old) = self.previous.replace((input.dwTime, hwnd))?;
        // 単なるポインター移動で繰り返し画面を調べない。ホイールには別の通知がある。
        let other_input = time != input.dwTime && !crate::mouse::was_motion(input.dwTime);
        (hwnd != 0 && (other_input || old != hwnd)).then_some(hwnd)
    }
}

#[derive(Clone)]
pub(super) struct Summary([[u8; 3]; CELLS * CELLS]);

impl Summary {
    pub(super) fn of(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != SIDE as usize * SIDE as usize * 4 {
            return None;
        }
        let mut blocks = [[0u16; 3]; CELLS * CELLS];
        for (n, px) in bytes.chunks_exact(4).enumerate() {
            let cell = (n / SIDE as usize / BLOCK) * CELLS + (n % SIDE as usize / BLOCK);
            for k in 0..3 {
                blocks[cell][k] += px[k] as u16;
            }
        }
        Some(Self(blocks.map(|rgb| rgb.map(|n| (n / (BLOCK * BLOCK) as u16) as u8))))
    }

    fn differs(&self, other: &Self) -> bool {
        // まばたきするキャレットや色の丸めを除く。4×4 px の平均で 12 段階を超す差が8区画以上。
        self.0.iter().zip(&other.0).filter(|(a, b)| (0..3).any(|i| a[i].abs_diff(b[i]) > 12)).take(8).count() == 8
    }
}

fn sample(h: HWND, r: RECT, (x, y): Point, stats: &mut super::Meters) -> Option<Summary> {
    if r.right - r.left < SIDE || r.bottom - r.top < SIDE || !contains(r, (x, y)) {
        return None;
    }
    let l = (x - SIDE / 2).clamp(r.left, r.right - SIDE);
    let t = (y - SIDE / 2).clamp(r.top, r.bottom - SIDE);
    let corners = [(l, t), (l + SIDE - 1, t), (l, t + SIDE - 1), (l + SIDE - 1, t + SIDE - 1), (x, y)];
    if !corners.into_iter().all(|point| visible(h, point)) {
        return None;
    }
    stats.samples += 1;
    #[cfg(debug_assertions)]
    if stats.testing {
        // 入力先と別のデスクトップでは画面の BitBlt が拒否される。見本自身の canvas のみ使う。
        return stats.tiles.get(&(h.0 as isize, x, y)).cloned();
    }
    let px = crate::capture::capture(l, t, SIDE, SIDE).ok()?;
    Summary::of(&px.bgra)
}

#[derive(Default)]
pub(super) struct Comparison {
    original: Option<Summary>,
    until: Option<Instant>,
}

impl Comparison {
    pub fn start(h: HWND, r: RECT, point: Point, stats: &mut super::Meters) -> Self {
        Self { original: sample(h, r, point, stats), until: None }
    }

    pub fn changed(&mut self, h: HWND, r: RECT, point: Point, signal: bool, stats: &mut super::Meters) -> bool {
        let now = Instant::now();
        // 入力直後は描き直し前の場合もある。次の数回を含めて確認し、静止中には写さない。
        if signal && self.until.is_none() {
            self.until = Some(now + Duration::from_millis(630));
        }
        let Some(until) = self.until else { return false };
        let current = sample(h, r, point, stats);
        if let (Some(initial), Some(next)) = (&self.original, &current) {
            if initial.differs(next) {
                stats.differences += 1;
                return true;
            }
        }
        if now >= until {
            self.until = None;
            // 入力があり、照合自体ができない場合だけ、古い表示を残さない側に倒す。
            return current.is_none() || self.original.is_none();
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_blinking_caret_is_not_a_scroll() {
        let mut pixels = vec![0u8; 48 * 48 * 4];
        let a = Summary::of(&pixels).unwrap();
        for row in 0..18 {
            pixels[row * 48 * 4] = 255
        }
        assert!(!a.differs(&Summary::of(&pixels).unwrap()));
        pixels[..4 * 48 * 4].fill(80);
        assert!(a.differs(&Summary::of(&pixels).unwrap()));
    }
}
