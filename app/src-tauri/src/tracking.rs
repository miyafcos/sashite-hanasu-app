//! 表示だけの追跡。UIA オブジェクトは専用の MTA 内に閉じ込め、録音には差分だけを返す。
//! 記録用の Job、写真、受け手への通知には触れない。
mod motion;
mod probe;

use crate::inspect::{self, Inspector, Window};
use crate::mark::Mon;
use crate::recorder::Cmd;
use crate::ui;
use probe::Meters;
use serde_json::json;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};
use tauri::AppHandle;
use windows::core::Result;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible};

const INTERVAL: Duration = Duration::from_millis(160);
const IDENTITY_INTERVAL: Duration = Duration::from_millis(500);
const HOVER_LIFE: Duration = Duration::from_millis(2500);
type Point = (i32, i32);

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Key {
    Mark(u32),
    Hover(Instant),
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum State {
    At(i32, i32), // 指した時点からの物理 px。移動量を足し続ける丸め誤差を避ける。
    Hidden,       // 同じ部品が戻ったと確認できれば再表示する
    Gone,         // 追跡の根拠を失った。再表示しない
}

pub struct Update(Key, State);

struct Seed {
    key: Key,
    window: Window,
    frame: Option<RECT>,
    point: Point,
    center: Point,
    made: Instant,
}

enum Request {
    Watch(Seed),
    Forget(Key),
    Wheel(isize),
    #[cfg(debug_assertions)]
    Test(serde_json::Value, Sender<serde_json::Value>),
}

struct Drawing {
    via: &'static str,
    points: Vec<Point>,
    board: Option<usize>,
    state: State,
}

pub struct Tracker {
    tx: Sender<Request>,
    marks: HashMap<u32, Drawing>,
    hover: Option<(Key, usize)>,
}

fn center(points: &[Point]) -> Point {
    let (mut left, mut top) = points[0];
    let (mut right, mut bottom) = points[0];
    for &(x, y) in points {
        left = left.min(x);
        top = top.min(y);
        right = right.max(x);
        bottom = bottom.max(y);
    }
    (left + (right - left) / 2, top + (bottom - top) / 2)
}

fn shifted(points: &[Point], dx: i32, dy: i32, m: Mon) -> Vec<[i32; 2]> {
    points.iter().map(|&(x, y)| [x + dx - m.x, y + dy - m.y]).collect()
}

impl Tracker {
    pub fn new(gen: u64, output: Sender<Cmd>) -> Self {
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_ok();
            run(gen, output, rx);
            if initialized {
                unsafe { CoUninitialize() };
            }
        });
        Self { tx, marks: HashMap::new(), hover: None }
    }

    fn watch(&self, key: Key, window: &Window, point: Point, center: Point) {
        let _ = self.tx.send(Request::Watch(Seed {
            key,
            point,
            center,
            window: window.clone(),
            made: Instant::now(),
            frame: frame(HWND(window.hwnd as *mut c_void)),
        }));
    }

    pub fn mark(&mut self, number: u32, window: &Window, via: &'static str, points: &[Point], board: usize) {
        // 囲みの始点が別の窓にあるとき、追跡だけは中央の窓を使う。記録用の窓は変更しない。
        let middle = center(points);
        if matches!(via, "box" | "trace") && inspect::root_at(middle.0, middle.1).0 as isize != window.hwnd {
            let content = inspect::window_at(middle.0, middle.1);
            self.watch(Key::Mark(number), &content, middle, middle);
        } else {
            self.watch(Key::Mark(number), window, points[0], middle);
        }
        self.marks.insert(number, Drawing { via, points: points.to_vec(), board: Some(board), state: State::At(0, 0) });
    }

    pub fn suspend_boards(&mut self) {
        self.clear_hover();
        for mark in self.marks.values_mut() {
            mark.board = None;
        }
    }

    pub fn redraw(&mut self, app: &AppHandle, gen: u64, mons: &[Mon]) {
        let current: Vec<_> = self.marks.iter().map(|(&n, m)| (n, m.state)).collect();
        for (n, state) in current {
            self.apply(app, gen, mons, Update(Key::Mark(n), state));
        }
    }

    pub fn test(&self, cmd: &serde_json::Value) -> serde_json::Value {
        #[cfg(debug_assertions)]
        if std::env::var_os("SASHITE_TEST_PORT").is_some() {
            let (tx, rx) = channel();
            let _ = self.tx.send(Request::Test(cmd.clone(), tx));
            return rx.recv_timeout(Duration::from_secs(6)).unwrap_or_default();
        }
        let _ = cmd;
        serde_json::Value::Null
    }

    pub fn forget(&mut self, number: u32) {
        self.marks.remove(&number);
        let _ = self.tx.send(Request::Forget(Key::Mark(number)));
    }

    pub fn hover(&mut self, window: &Window, point: Point, board: usize) {
        self.clear_hover();
        let key = Key::Hover(Instant::now());
        self.hover = Some((key, board));
        self.watch(key, window, point, point);
    }

    pub fn hovering(&self) -> bool {
        self.hover.is_some()
    }

    pub fn clear_hover(&mut self) {
        if let Some((key, _)) = self.hover.take() {
            let _ = self.tx.send(Request::Forget(key));
        }
    }

    pub fn wheel(&self, x: i32, y: i32) {
        let _ = self.tx.send(Request::Wheel(inspect::root_at(x, y).0 as isize));
    }

    pub fn apply(&mut self, app: &AppHandle, gen: u64, mons: &[Mon], Update(key, state): Update) {
        let Key::Mark(number) = key else {
            if let Some((active, board)) = self.hover {
                if key == active {
                    self.hover = None;
                    ui::to_overlay(app, gen, board, json!({"kind":"clear_hover"}));
                }
            }
            return;
        };
        // 取り消し、受け手による拒否、時間切れの後から届いた移動で復活させない。
        let Some(mark) = self.marks.get_mut(&number) else { return };
        let (x, y) = mark.points[0];
        let next = match state {
            State::At(dx, dy) => ui::monitor_of(mons, x + dx, y + dy),
            _ => None,
        };
        if let Some(prev) = mark.board.filter(|&i| Some(i) != next) {
            let kind = if state == State::Gone { "fade" } else { "undo" };
            ui::to_overlay(app, gen, prev, json!({"kind":kind,"number":number}));
        }
        mark.state = state;
        mark.board = next;
        if let (Some(i), State::At(dx, dy)) = (next, state) {
            let points = shifted(&mark.points, dx, dy, mons[i]);
            ui::to_overlay(app, gen, i, json!({"kind":"mark","number":number,"via":mark.via,"points":points}));
        }
        if state == State::Gone {
            self.marks.remove(&number);
        }
    }
}

fn frame(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { GetWindowRect(h, &mut r).ok()? };
    Some(r)
}

fn contains(r: RECT, (x, y): Point) -> bool {
    (r.left..r.right).contains(&x) && (r.top..r.bottom).contains(&y)
}

fn offset((x, y): Point, (dx, dy): Point) -> Point {
    (x + dx, y + dy)
}

fn visible(h: HWND, (x, y): Point) -> bool {
    inspect::root_at(x, y) == h
}

fn container(kind: UIA_CONTROLTYPE_ID) -> bool {
    [
        UIA_DocumentControlTypeId,
        UIA_WindowControlTypeId,
        UIA_PaneControlTypeId,
        UIA_ScrollBarControlTypeId,
        UIA_GroupControlTypeId,
        UIA_ListControlTypeId,
        UIA_DataGridControlTypeId,
        UIA_TreeControlTypeId,
    ]
    .contains(&kind)
}

struct Anchor {
    el: IUIAutomationElement,
    original: RECT,
    probe: Point,
}

fn reliable(kind: UIA_CONTROLTYPE_ID, part: RECT, window: RECT) -> bool {
    // 画像・カスタム・表は同じ外枠の中を描き替えられる。画面を大きく覆う領域も同じ扱い。
    if container(kind) || [UIA_ImageControlTypeId, UIA_CustomControlTypeId, UIA_TableControlTypeId].contains(&kind) {
        return false;
    }
    let area = |r: RECT| i64::from(r.right - r.left) * i64::from(r.bottom - r.top);
    area(part) * 2 < area(window)
}

impl Anchor {
    fn new(el: &IUIAutomationElement, probe: Point, window: RECT) -> Result<Option<Self>> {
        unsafe {
            let kind = el.CurrentControlType()?;
            let original = el.CurrentBoundingRectangle()?;
            if !reliable(kind, original, window) || !contains(original, probe) || el.CurrentIsOffscreen()?.as_bool() {
                return Ok(None);
            }
            if kind == UIA_EditControlTypeId && el.GetCurrentPatternAs::<IUIAutomationScrollPattern>(UIA_ScrollPatternId).is_ok()
            {
                return Ok(None);
            }
            Ok(Some(Self { el: el.clone(), original, probe }))
        }
    }
}

type Position = (f64, f64);
type Owner = (isize, Vec<i32>);

struct Scroll {
    pattern: IUIAutomationScrollPattern,
    owner: Option<Owner>,
    start: Position,
}

impl Scroll {
    fn new((pattern, id): (IUIAutomationScrollPattern, Option<Vec<i32>>), hwnd: isize) -> Option<Self> {
        let start = unsafe { (pattern.CurrentHorizontalScrollPercent().ok()?, pattern.CurrentVerticalScrollPercent().ok()?) };
        (start.0 >= 0.0 || start.1 >= 0.0).then_some(Self { pattern, owner: id.map(|id| (hwnd, id)), start })
    }
}

// 同じ見回りで同じ窓・同じスクロール元に問い合わせるのは一度だけ。
// 別の入れ子や別タブとは共有しない。識別子を取れない場合は各部品で調べる。
#[derive(Default)]
struct Round {
    positions: HashMap<Owner, std::result::Result<Position, windows::core::HRESULT>>,
    early: Option<Owner>,
    windows: HashMap<isize, View>,
    refreshed: std::collections::HashSet<isize>,
}

struct View {
    pid: u32,
    frame: Option<RECT>,
    shown: bool,
    title: String,
}

impl Round {
    fn view(&mut self, h: HWND) -> &View {
        self.windows.entry(h.0 as isize).or_insert_with(|| {
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(h, Some(&mut pid)) };
            View {
                pid,
                frame: frame(h),
                shown: unsafe { IsWindowVisible(h).as_bool() && !IsIconic(h).as_bool() },
                title: inspect::title_of(h),
            }
        })
    }

    // 隠れた印が多数あっても、期限前のスクロール率監視は共有できる親1件まで。
    // 監視に選ばれなかった親と ID が無い親は各印の再試行間隔に従う。
    fn checks_early(&mut self, scroll: &Scroll) -> bool {
        let Some(id) = &scroll.owner else { return false };
        self.positions.contains_key(id) || self.early.get_or_insert_with(|| id.clone()) == id
    }

    fn scroll(&mut self, scroll: &Scroll, key: Key, stats: &mut Meters) -> Result<Position> {
        stats.check(key, "scroll")?;
        if let Some(v) = scroll.owner.as_ref().and_then(|owner| self.positions.get(owner)) {
            return (*v).map_err(windows::core::Error::from_hresult);
        }
        let value = (|| -> Result<Position> {
            stats.scroll += 1;
            let x = unsafe { scroll.pattern.CurrentHorizontalScrollPercent()? };
            stats.scroll += 1;
            let y = unsafe { scroll.pattern.CurrentVerticalScrollPercent()? };
            Ok((x, y))
        })();
        if let Some(owner) = &scroll.owner {
            // 一時障害で同じ親の応答を全件分待たない。次の見回りで再試行する。
            self.positions.insert(owner.clone(), value.as_ref().copied().map_err(|e| e.code()));
        }
        value
    }
}

struct Target {
    seed: Seed,
    anchor: Option<Anchor>,
    scroll: Option<Scroll>,
    state: State,
    signal: bool,
    deferred: bool,
    verified: Instant,
    failures: u8,
    last_frame: Option<RECT>,
    last_title: String,
    last_scroll: Option<Position>,
    was_hidden: bool,
    covered: Option<Point>,
    retry: Option<Instant>,
    delay: Duration,
    comparison: motion::Comparison,
}

impl Target {
    fn new(seed: Seed, inspector: Option<&Inspector>, stats: &mut Meters) -> Self {
        let h = HWND(seed.window.hwnd as *mut c_void);
        let mut anchor = None;
        let mut scroll = None;
        // 600 ms は別の部品を拾わないための上限。表示の期限には使わない。
        if let (Some(i), Some(r)) = (inspector, seed.frame) {
            if frame(h) == Some(r) && seed.made.elapsed() < Duration::from_millis(600) {
                for p in [seed.center, seed.point] {
                    for attempt in 0..3 {
                        if seed.made.elapsed() >= Duration::from_millis(600) || !visible(h, p) || frame(h) != Some(r) {
                            break;
                        }
                        let found = stats
                            .check(seed.key, "initial")
                            .and_then(|_| i.tracking_at(p.0, p.1))
                            .and_then(|el| Anchor::new(&el, p, r).map(|a| (el, a)));
                        match found {
                            Ok((el, part)) => {
                                anchor = part;
                                // 中央で見つかった移動元を、始点の None で消さない。
                                keep_first(&mut scroll, || {
                                    i.tracked_scroll_parent(&el).and_then(|s| Scroll::new(s, seed.window.hwnd))
                                });
                                break;
                            }
                            Err(e) if e.code().0 as u32 == 0x80040201 || attempt == 2 => break,
                            Err(_) => std::thread::sleep(Duration::from_millis(35)),
                        }
                    }
                    if anchor.is_some() || seed.center == seed.point {
                        break;
                    }
                }
            }
        }
        let comparison = if anchor.is_none() {
            seed.frame.map(|r| motion::Comparison::start(h, r, seed.center, stats)).unwrap_or_default()
        } else {
            motion::Comparison::default()
        };
        Self {
            last_title: seed.window.title.clone(),
            last_frame: seed.frame,
            last_scroll: scroll.as_ref().map(|v| v.start),
            seed,
            anchor,
            scroll,
            state: State::At(0, 0),
            signal: false,
            deferred: false,
            verified: Instant::now(),
            failures: 0,
            was_hidden: false,
            covered: None,
            retry: None,
            delay: Duration::from_millis(500),
            comparison,
        }
    }

    fn poll(&mut self, inspector: Option<&Inspector>, round: &mut Round, stats: &mut Meters) -> State {
        match self.observe(inspector, round, stats) {
            Ok(next) => {
                self.failures = 0;
                self.signal = false;
                if next == State::Hidden {
                    if self.retry.is_none() {
                        self.retry = Some(Instant::now() + self.delay);
                        self.delay = (self.delay * 2).min(Duration::from_secs(4));
                    }
                } else {
                    self.delay = Duration::from_millis(500);
                    self.retry = None;
                }
                next
            }
            Err(e) => {
                self.failures += 1;
                self.retry = None;
                // UIA_E_ELEMENTNOTAVAILABLE。タイムアウトや一時的な COM の失敗は現状維持で再照会。
                if e.code().0 as u32 == 0x80040201 || self.failures >= 3 {
                    State::Gone
                } else {
                    self.state
                }
            }
        }
    }

    fn observe(&mut self, inspector: Option<&Inspector>, round: &mut Round, stats: &mut Meters) -> Result<State> {
        let s = &self.seed;
        let hover = matches!(s.key, Key::Hover(_));
        if hover && s.made.elapsed() >= HOVER_LIFE {
            return Ok(State::Gone);
        }
        let h = HWND(s.window.hwnd as *mut c_void);
        let view = round.view(h);
        if view.pid == 0 || view.pid != s.window.pid {
            return Ok(State::Gone);
        }
        // 覆いの下で届いた操作も、見える位置に戻るまで比較を保留する。
        self.deferred |= self.anchor.is_none() && self.signal;
        if !view.shown {
            self.was_hidden = true;
            return Ok(State::Hidden);
        }
        let Some(now) = view.frame else { return Ok(State::Hidden) };
        let title_changed = self.last_title != view.title;
        if title_changed {
            self.last_title.clone_from(&view.title);
        }
        let frame_changed = self.last_frame != Some(now);
        self.last_frame = Some(now);
        let uncover = self.covered.is_some_and(|p| visible(h, p));
        let restored = std::mem::take(&mut self.was_hidden);
        let mut wake = self.signal || title_changed || frame_changed || uncover || restored;
        let hidden = self.state == State::Hidden;
        // 位置を持つ表示中の部品はスクロール率を読まない。隠れたら共通の親だけ監視する。
        let early = hidden && !wake && self.failures == 0 && self.retry.is_some_and(|t| t > Instant::now());
        if self.anchor.is_none() || hidden {
            if let Some(scroll) = &self.scroll {
                if early && !round.checks_early(scroll) {
                    return Ok(State::Hidden);
                }
                let pos = round.scroll(scroll, s.key, stats)?;
                wake |= self.last_scroll != Some(pos);
                self.last_scroll = Some(pos);
            }
        }
        if wake {
            self.delay = Duration::from_millis(500);
        }
        if early && !wake {
            return Ok(State::Hidden);
        }
        self.retry = None;
        self.covered = None;
        let Some(a) = &self.anchor else {
            if self.scroll.as_ref().is_some_and(|scroll| self.last_scroll != Some(scroll.start)) {
                return Ok(State::Gone);
            }
            let Some(first) = s.frame else { return Ok(if self.signal { State::Gone } else { self.state }) };
            let delta = (now.left - first.left, now.top - first.top);
            let probe = offset(s.center, delta);
            if !visible(h, probe) {
                self.covered = Some(probe);
                return Ok(State::Hidden);
            }
            if self.last_title != s.window.title {
                return Ok(State::Hidden);
            }
            // 遮蔽だけでは失効させない。元の窓が動いた場合は移動先で照合する。
            let compare = std::mem::take(&mut self.deferred) || frame_changed || title_changed;
            if self.comparison.changed(h, now, probe, compare, stats) {
                return Ok(State::Gone);
            }
            return Ok(State::At(delta.0, delta.1));
        };
        let Some(i) = inspector else { return Ok(self.state) };
        stats.check(s.key, "bounds")?;
        stats.bounds += 1;
        let (offscreen, rect) = i.tracked_rect(&a.el)?;
        if rect.left >= rect.right || rect.top >= rect.bottom {
            return Ok(State::Hidden);
        }
        let delta = (rect.left - a.original.left, rect.top - a.original.top);
        let probe = offset(a.probe, delta);
        let point = offset(s.point, delta);
        if !contains(rect, probe) || !contains(now, probe) || !contains(now, point) {
            // 画面外へ送った直後に戻すと Chromium の矩形とスクロール率がともに
            // 古いままのことがある。再試行時だけ、窓ごとに一度ヒットテストして更新を促す。
            if hidden && offscreen {
                if let Some(first) = s.frame {
                    let p = offset(a.probe, (now.left - first.left, now.top - first.top));
                    if visible(h, p) && round.refreshed.insert(s.window.hwnd) {
                        stats.same += 1;
                        let _ = i.same_at(&a.el, p.0, p.1)?;
                    }
                }
            }
            return Ok(State::Hidden);
        }
        for p in [point, probe] {
            if !visible(h, p) {
                self.covered = Some(p);
                return Ok(State::Hidden);
            }
            if point == probe {
                break;
            }
        }
        let next = State::At(delta.0, delta.1);
        // 題名の変化は再照合のきっかけ。Chromium では復帰後も IsOffscreen が真のことがある。
        // 別タブ・固定ヘッダー・文書内のクリップは実際にその場所にある部品で区別する。
        if offscreen || wake || self.failures > 0 || self.state != next || self.verified.elapsed() >= IDENTITY_INTERVAL {
            stats.check(s.key, "same")?;
            stats.same += 1;
            if !i.same_at(&a.el, probe.0, probe.1)? {
                return Ok(State::Hidden);
            }
            self.verified = Instant::now();
        }
        Ok(next)
    }
}

fn keep_first<T>(current: &mut Option<T>, read: impl FnOnce() -> Option<T>) {
    if current.is_none() {
        *current = read();
    }
}

fn notify(targets: &mut HashMap<Key, Target>, hwnd: isize) {
    for t in targets.values_mut().filter(|t| t.seed.window.hwnd == hwnd) {
        t.signal = true;
    }
}

fn run(gen: u64, output: Sender<Cmd>, rx: Receiver<Request>) {
    let inspector = Inspector::for_tracking().or_else(|| Inspector::new().ok());
    let mut targets = HashMap::<Key, Target>::new();
    let mut stats = Meters::new();
    let mut inputs = motion::Inputs::default();
    let mut due = Instant::now() + INTERVAL;
    loop {
        let request = if targets.is_empty() {
            due = Instant::now() + INTERVAL;
            let _ = inputs.changed();
            match rx.recv() {
                Ok(v) => Some(v),
                Err(_) => break,
            }
        } else {
            match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                Ok(v) => Some(v),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        };
        // 見回り途中に届いた新しい指示を、次の見回りの前に順番を保ってまとめて受け取る。
        for request in request.into_iter().chain(rx.try_iter()).take(256) {
            match request {
                Request::Watch(seed) => {
                    #[cfg(debug_assertions)]
                    stats.delay(&seed);
                    targets.insert(seed.key, Target::new(seed, inspector.as_ref(), &mut stats));
                }
                Request::Forget(key) => {
                    targets.remove(&key);
                }
                Request::Wheel(hwnd) => notify(&mut targets, hwnd),
                #[cfg(debug_assertions)]
                Request::Test(cmd, reply) => {
                    let _ = reply.send(stats.query(&cmd, &mut targets));
                }
            }
        }
        if Instant::now() < due {
            continue;
        }
        if let Some(hwnd) = inputs.changed() {
            notify(&mut targets, hwnd);
        }
        let mut round = Round::default();
        let mut changes = vec![];
        targets.retain(|&key, t| {
            let mut next = t.poll(inspector.as_ref(), &mut round, &mut stats);
            if t.state != next {
                if matches!(key, Key::Hover(_)) {
                    next = State::Gone;
                }
                t.state = next;
                changes.push(Update(key, next));
            }
            next != State::Gone
        });
        if !changes.is_empty() && output.send(Cmd::Tracked(gen, changes)).is_err() {
            break;
        }
        due = Instant::now() + INTERVAL;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_is_absolute_and_keeps_every_vertex() {
        let left = Mon { x: -2560, y: -520, w: 2560, h: 1600, scale: 1.25, display: 1 };
        let points = [(-2010, 130), (-1910, 150), (-1970, 160)];
        assert_eq!(center(&points), (-1960, 145));
        assert_eq!(shifted(&points, 23, -100, left), [[573, 550], [673, 570], [613, 580]]);
        assert_eq!(shifted(&points, 0, 0, left)[0], [550, 650]);
    }

    #[test]
    fn document_and_container_geometry_is_not_a_content_anchor() {
        assert!(container(UIA_DocumentControlTypeId));
        assert!(container(UIA_PaneControlTypeId));
        assert!(container(UIA_ListControlTypeId));
        assert!(!container(UIA_ButtonControlTypeId));
        assert!(!container(UIA_TextControlTypeId));
    }

    #[test]
    fn borders_belong_to_only_one_screen() {
        let rect = RECT { left: -2560, top: -520, right: 0, bottom: 1080 };
        assert!(contains(rect, (-2560, -520)));
        assert!(!contains(rect, (0, 200)));
        assert!(!contains(rect, (-1, 1080)));
    }

    #[test]
    fn an_empty_second_point_cannot_replace_the_scroll_parent() {
        let mut first = None;
        keep_first(&mut first, || Some(42));
        keep_first(&mut first, || None);
        assert_eq!(first, Some(42));
        keep_first(&mut first, || Some(27));
        assert_eq!(first, Some(42));
    }

    #[test]
    fn a_large_surface_cannot_show_that_its_contents_are_stationary() {
        let frame = RECT { left: 0, top: 0, right: 800, bottom: 600 };
        let row = RECT { left: 30, top: 20, right: 560, bottom: 80 };
        assert!(reliable(UIA_TextControlTypeId, row, frame));
        assert!(!reliable(UIA_TextControlTypeId, frame, frame));
        for kind in [UIA_ImageControlTypeId, UIA_CustomControlTypeId, UIA_TableControlTypeId] {
            assert!(!reliable(kind, row, frame));
        }
    }
}
