//! 録音の流れ。1 本のスレッドが、キー・マウス・声・調べ終えた印を順に受けて、受け手に送る。
//! 印は調べ終えた順ではなく番号の順に送る (受け手は番号が増えることと、最後の 1 件だけの取り消しを求める)。
//! 番号は飛んでもよいので、調べるのに時間がかかりすぎた印は外して、後の印を先に進める。
//! 受け手は 1 通ごとに 1 つ、送った順に答えるので、送った知らせの種類を列に積んで返事と照らし合わせる。
use crate::host::Conn;
use crate::hotkey::Hotkeys;
use crate::mark::{self, Mon};
use crate::{audio, capture, inspect, mouse, settings, ui};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::AppHandle;
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// 印を調べるのを待つ長さ。これを過ぎた印は外す (後の印を止めないため)。
const MARK_TIMEOUT: Duration = Duration::from_secs(15);
/// 1 回の録音の長さの上限 (拡張機能と同じ 60 分)。
const SESSION_LIMIT: Duration = Duration::from_secs(60 * 60);
/// 声の小分けが続けて断られたら、声の記録をあきらめる回数。
const AUDIO_RETRIES: u32 = 3;
/// 無音がこれだけ続いたら止める (拡張機能と同じ 5 分)。印を付けたら数え直す。
const SILENCE_LIMIT_MS: u64 = 5 * 60_000;
/// 声とみなす大きさ (拡張機能と同じ。1024 標本ごとの RMS)。
const VOICE_RMS: f32 = 0.012;
/// 自動停止の前に帯で知らせ始める長さ。
const WARN_MS: u64 = 60_000;

/// 声の小分け (16kHz・16bit) に声が入っているかと、その長さ (ms)。最初の小分けの WAV の頭は飛ばす。
fn loudness(bytes: &[u8]) -> (bool, u64) {
    let body = if bytes.starts_with(b"RIFF") && bytes.len() >= 44 { &bytes[44..] } else { bytes };
    let samples: Vec<f32> = body.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0).collect();
    let voiced = samples.chunks(1024).any(|w| (w.iter().map(|v| v * v).sum::<f32>() / w.len() as f32).sqrt() >= VOICE_RMS);
    (voiced, samples.len() as u64 * 1000 / audio::RATE as u64)
}

pub enum Cmd {
    Toggle,
    Stop(&'static str),
    Tool(u8),
    Undo,
    Mouse(mouse::Input),
    Audio(Vec<u8>),
    AudioProblem(String),
    Inspected(mark::Done),
    Hovered(u64, Option<(Value, usize, Value)>),
    Status(Sender<Value>),
    Test(Value, Sender<Value>),
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

struct Drag {
    tool: u8,
    points: Vec<(i32, i32)>,
    started: Instant,
    time_ms: u64,
    mon: usize,
    drawn: Instant,
}

struct Slot {
    since: Instant,
    done: Option<mark::Done>,
}

/// 送った知らせの種類 (返事と照らし合わせる)。
enum Sent {
    Point(u32),
    Audio(u64),
    Other,
}

struct Active {
    gen: u64,
    conn: Conn,
    id: String,
    folder: String,
    started_ms: u64,
    started: Instant,
    mons: Vec<Mon>,
    bar: windows::Win32::Foundation::RECT,
    next: u32,
    pending: BTreeMap<u32, Slot>,
    /// 送った印 (受け手に断られた物は除く)。取り消しの的。
    sent: Vec<u32>,
    skip: HashSet<u32>,
    inflight: VecDeque<Sent>,
    audio_next: u64,
    /// 受け手がまだ受け取ったと答えていない声の小分け (断られたら、ここから送り直す)。
    audio_buf: VecDeque<(u64, Vec<u8>)>,
    audio_hold: bool,
    audio_resend_from: Option<u64>,
    audio_failures: u32,
    audio_lost: bool,
    drag: Option<Drag>,
    cursor: Option<(i32, i32)>,
    moved_at: Instant,
    hovered: bool,
    hover_busy: bool,
    fg: isize,
    fg_checked: Instant,
    audio: Option<audio::Recording>,
    hook: Option<mouse::Hook>,
    errors: Vec<String>,
    /// 試験の入口から動かしているとき。本物のマウスとキーを横取りせず、前の窓の移り変わりも記録しない。
    test_mode: bool,
    /// 続いている無音の長さ (受け取った声で数える。声が届かない間は数えない)。
    quiet_ms: u64,
    silence_limit_ms: u64,
    /// started_ms から数えた、60 分の上限で止まるまでの長さ (受け手との始まりの手間の分だけ長い)。
    limit_ms: u64,
    /// 帯に出している「止まるまでの秒」。
    warn_shown: Option<u64>,
}

pub struct Recorder {
    app: AppHandle,
    hotkeys: Arc<Hotkeys>,
    tx: Sender<Cmd>,
    rx: Receiver<Cmd>,
    active: Option<Active>,
    gen: u64,
    last_done: Value,
    /// 試験の入口で縮めた無音の上限 (次の回から)。
    test_silence_ms: Option<u64>,
}

pub fn spawn(app: AppHandle, hotkeys: Arc<Hotkeys>, tx: Sender<Cmd>, rx: Receiver<Cmd>) {
    std::thread::spawn(move || {
        unsafe {
            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        }
        let mut r = Recorder { app, hotkeys, tx, rx, active: None, gen: 0, last_done: Value::Null, test_silence_ms: None };
        loop {
            match r.rx.recv_timeout(Duration::from_millis(100)) {
                Ok(cmd) => r.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => break,
            }
            r.tick();
            r.collect();
        }
    });
}

fn cursor() -> (i32, i32) {
    let mut p = POINT::default();
    unsafe {
        let _ = GetCursorPos(&mut p);
    }
    (p.x, p.y)
}

fn push_error(a: &mut Active, e: String) {
    if !a.errors.contains(&e) && a.errors.len() < 50 {
        a.errors.push(e);
    }
}

fn reply_error(reply: &Value) -> String {
    format!("受け手: {}", reply.get("error").and_then(Value::as_str).unwrap_or("断られました"))
}

/// 無音で止まるまでの秒 (知らせ始める長さに入ったら)。
fn silence_left_s(a: &Active) -> Option<u64> {
    let warn = WARN_MS.min(a.silence_limit_ms / 5);
    (a.quiet_ms + warn >= a.silence_limit_ms).then(|| a.silence_limit_ms.saturating_sub(a.quiet_ms).div_ceil(1000))
}

fn monitor_rects(mons: &[Mon]) -> Vec<windows::Win32::Foundation::RECT> {
    mons.iter()
        .map(|m| windows::Win32::Foundation::RECT { left: m.x, top: m.y, right: m.x + m.w, bottom: m.y + m.h })
        .collect()
}

impl Recorder {
    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Toggle => {
                if self.active.is_some() {
                    self.stop("manual");
                } else {
                    self.start();
                }
            }
            Cmd::Stop(reason) => {
                if self.active.is_some() {
                    self.stop(reason);
                }
            }
            Cmd::Tool(tool) => self.set_tool(tool),
            Cmd::Undo => self.undo(),
            Cmd::Mouse(input) => self.on_mouse(input),
            Cmd::Audio(bytes) => {
                if let Some(a) = self.active.as_mut() {
                    let (voiced, ms) = loudness(&bytes);
                    a.quiet_ms = if voiced { 0 } else { a.quiet_ms + ms };
                }
                self.send_audio(bytes)
            }
            Cmd::AudioProblem(e) => {
                if let Some(a) = self.active.as_mut() {
                    push_error(a, e);
                }
                self.bar_state();
            }
            Cmd::Inspected(done) => self.accept(done),
            Cmd::Hovered(gen, found) => {
                let Some(a) = self.active.as_mut() else { return };
                if gen != a.gen {
                    return;
                }
                a.hover_busy = false;
                if let Some((event, mon, rect)) = found {
                    ui::to_overlay(&self.app, gen, mon, json!({"kind": "hover", "rect": rect}));
                    self.send(json!({"type": "event", "event": event}), Sent::Other);
                }
            }
            Cmd::Status(reply) => {
                let _ = reply.send(self.status());
            }
            Cmd::Test(cmd, reply) => {
                let answer = self.test(cmd);
                let _ = reply.send(answer);
            }
        }
    }

    fn status(&self) -> Value {
        match &self.active {
            Some(a) => json!({"recording": true, "id": a.id, "folder": a.folder, "next": a.next, "tool": mouse::tool_name(mouse::tool()),
                "pending": a.pending.len(), "sent": a.sent, "errors": a.errors, "inflight": a.inflight.len(),
                "audio_unacked": a.audio_buf.len(), "quiet_ms": a.quiet_ms, "silence_limit_ms": a.silence_limit_ms}),
            None => json!({"recording": false, "last": self.last_done}),
        }
    }

    fn bar_state(&self) {
        if let Some(a) = &self.active {
            let hotkey = settings::load().hotkey;
            ui::to_bar(&self.app, a.gen, json!({"started_ms": a.started_ms, "tool": mouse::tool_name(mouse::tool()),
                "count": a.sent.len() + a.pending.keys().filter(|n| !a.skip.contains(n)).count(),
                "error": a.errors.last(), "hotkey": hotkey, "limit_ms": a.limit_ms,
                "silence_left_s": silence_left_s(a)}));
        }
    }

    fn fail_start(&mut self, error: String) {
        mouse::release();
        ui::close_overlays(&self.app);
        mouse::set_pass(vec![]);
        mouse::set_monitors(vec![]);
        let mons = ui::monitors(&self.app);
        let query = format!("error={}", urlencode(&error));
        let _ = ui::open_card(&self.app, &ui::primary(&self.app, &mons), &query);
    }

    fn start(&mut self) {
        let settings = settings::load();
        let mons = ui::monitors(&self.app);
        let primary = ui::primary(&self.app, &mons);
        let test_mode = std::env::var("SASHITE_TEST_PORT").is_ok();
        // 試験では、利用者が使っている前の窓の名前を記録しない
        let fg = if test_mode {
            inspect::Window { exe: "sashite-test".into(), title: "試験の回".into(), ..Default::default() }
        } else {
            inspect::foreground()
        };
        let mut conn = match Conn::open(&settings) {
            Ok(c) => c,
            Err(e) => return self.fail_start(e),
        };
        let started_ms = now_ms();
        let start = json!({"type": "start", "started_ms": started_ms, "page": mark::page(&fg),
            "viewport": {"width": primary.w, "height": primary.h, "dpr": 1, "scroll_x": 0, "scroll_y": 0},
            "guarded": false, "audio": "wav"});
        let reply = conn.send(&start).and_then(|_| conn.recv(Duration::from_secs(20)));
        let reply = match reply {
            Ok(r) if r.get("ok").and_then(Value::as_bool) == Some(true) => r,
            Ok(r) => {
                conn.close();
                return self.fail_start(r.get("error").and_then(Value::as_str).unwrap_or("受け手が録音を断りました").to_string());
            }
            Err(e) => {
                conn.close();
                return self.fail_start(e);
            }
        };
        self.gen += 1;
        let gen = self.gen;
        // 帯は前の回のカードと同じ右下に出るので、カードは閉じる (その回は記録の一覧に残る)
        ui::close_cards(&self.app);
        if let Err(e) = ui::open_overlays(&self.app, gen, &mons) {
            conn.close();
            return self.fail_start(e);
        }
        let (cx, cy) = cursor();
        let bar = match ui::open_bar(&self.app, gen, &primary) {
            Ok(r) => r,
            Err(e) => {
                conn.close();
                return self.fail_start(e);
            }
        };
        mouse::set_pass(vec![bar]);
        mouse::set_monitors(monitor_rects(&mons));
        let (mtx, mrx) = channel();
        let forward = self.tx.clone();
        std::thread::spawn(move || {
            for input in mrx {
                if forward.send(Cmd::Mouse(input)).is_err() {
                    break;
                }
            }
        });
        let hook = if test_mode {
            None
        } else {
            match mouse::Hook::install(mtx) {
                Ok(h) => Some(h),
                Err(e) => {
                    conn.close();
                    return self.fail_start(e);
                }
            }
        };
        let audio_tx = self.tx.clone();
        let problem_tx = self.tx.clone();
        let audio = audio::start(
            std::env::var("SASHITE_TEST_AUDIO").ok(),
            move |chunk| {
                let _ = audio_tx.send(Cmd::Audio(chunk));
            },
            move |problem| {
                let _ = problem_tx.send(Cmd::AudioProblem(problem));
            },
        );
        if !test_mode {
            self.hotkeys.recording(true);
        }
        std::thread::spawn(move || {
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            if let Ok(i) = inspect::Inspector::new() {
                i.warm_up(cx, cy);
            }
        });
        crate::tray_state(&self.app, true);
        self.active = Some(Active {
            gen,
            conn,
            id: reply.get("id").and_then(Value::as_str).unwrap_or("").to_string(),
            folder: reply.get("folder").and_then(Value::as_str).unwrap_or("").to_string(),
            started_ms,
            started: Instant::now(),
            mons,
            bar,
            next: 1,
            pending: BTreeMap::new(),
            sent: vec![],
            skip: HashSet::new(),
            inflight: VecDeque::new(),
            audio_next: 0,
            audio_buf: VecDeque::new(),
            audio_hold: false,
            audio_resend_from: None,
            audio_failures: 0,
            audio_lost: false,
            drag: None,
            cursor: None,
            moved_at: Instant::now(),
            hovered: true,
            hover_busy: false,
            fg: fg.hwnd,
            fg_checked: Instant::now(),
            audio: Some(audio),
            hook,
            errors: vec![],
            test_mode,
            quiet_ms: 0,
            silence_limit_ms: if test_mode { self.test_silence_ms.unwrap_or(SILENCE_LIMIT_MS) } else { SILENCE_LIMIT_MS },
            warn_shown: None,
            limit_ms: now_ms().saturating_sub(started_ms) + SESSION_LIMIT.as_millis() as u64,
        });
        // 帯の画面が読み込まれるのを少し待ってから、状態を知らせる
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(600));
            let _ = tx.send(Cmd::Tool(mouse::tool()));
        });
    }

    /// 送る列に入れる (待たない)。返事は collect で受け取る。
    fn send(&mut self, msg: Value, kind: Sent) {
        let Some(a) = self.active.as_mut() else { return };
        match a.conn.send(&msg) {
            Ok(()) => a.inflight.push_back(kind),
            Err(e) => push_error(a, e),
        }
    }

    /// 届いた返事を、送った順の種類と照らし合わせる。
    fn collect(&mut self) {
        let replies = match self.active.as_ref() {
            Some(a) => a.conn.drain(),
            None => return,
        };
        let had = !replies.is_empty();
        for reply in replies {
            self.on_reply(reply);
        }
        self.resend_audio();
        if had {
            self.bar_state();
        }
    }

    fn on_reply(&mut self, reply: Value) {
        let Some(a) = self.active.as_mut() else { return };
        let gen = a.gen;
        let kind = a.inflight.pop_front().unwrap_or(Sent::Other);
        let ok = reply.get("ok").and_then(Value::as_bool) == Some(true);
        match kind {
            Sent::Audio(index) => {
                if ok {
                    while a.audio_buf.front().map(|(i, _)| *i <= index).unwrap_or(false) {
                        a.audio_buf.pop_front();
                    }
                    a.audio_failures = 0;
                } else if a.audio_resend_from.is_none() && !a.audio_lost {
                    // この後に送った小分けも「順序が異なる」で断られるので、返事が出そろってから、ここから送り直す
                    a.audio_failures += 1;
                    a.audio_hold = true;
                    if a.audio_failures > AUDIO_RETRIES {
                        a.audio_lost = true;
                        a.audio_buf.clear();
                        push_error(a, format!("声の保存に失敗が続いたので、声の記録をやめました ({})", reply_error(&reply)));
                    } else {
                        a.audio_resend_from = Some(index);
                        push_error(a, format!("声の小分けを送り直しています ({})", reply_error(&reply)));
                    }
                }
            }
            Sent::Point(number) => {
                if !ok {
                    a.sent.retain(|&n| n != number);
                    push_error(a, format!("{number} 番の印は受け手に断られました ({})", reply_error(&reply)));
                    let count = a.mons.len();
                    ui::to_all_overlays(&self.app, gen, count, json!({"kind": "undo", "number": number}));
                }
            }
            Sent::Other => {
                if !ok {
                    push_error(a, reply_error(&reply));
                }
            }
        }
    }

    /// 断られた声の小分けを、断られた番号から送り直す (それまでに送った分の返事が出そろってから)。
    fn resend_audio(&mut self) {
        let Some(a) = self.active.as_mut() else { return };
        let Some(from) = a.audio_resend_from else { return };
        if a.inflight.iter().any(|k| matches!(k, Sent::Audio(_))) {
            return;
        }
        a.audio_resend_from = None;
        a.audio_hold = false;
        a.audio_next = from;
        let parts: Vec<Vec<u8>> = a.audio_buf.drain(..).map(|(_, d)| d).collect();
        for part in parts {
            self.push_audio(part);
        }
    }

    fn push_audio(&mut self, part: Vec<u8>) {
        let Some(a) = self.active.as_mut() else { return };
        if a.audio_lost {
            return;
        }
        let index = a.audio_next;
        a.audio_next += 1;
        let hold = a.audio_hold;
        let msg = (!hold).then(|| json!({"type": "audio", "index": index, "data": b64(&part)}));
        a.audio_buf.push_back((index, part));
        if let Some(msg) = msg {
            self.send(msg, Sent::Audio(index));
        }
    }

    fn send_audio(&mut self, bytes: Vec<u8>) {
        // 受け手の 1 通の上限 (512 KiB) より小さく分ける。小分けごとに番号を 1 つ進める。
        for part in bytes.chunks(256 * 1024) {
            self.push_audio(part.to_vec());
        }
    }

    fn set_tool(&mut self, tool: u8) {
        mouse::set_tool(tool);
        if let Some(a) = self.active.as_mut() {
            a.drag = None;
            ui::to_all_overlays(&self.app, a.gen, a.mons.len(), json!({"kind": "clear_live"}));
        }
        self.bar_state();
    }

    fn on_mouse(&mut self, input: mouse::Input) {
        let Some(a) = self.active.as_mut() else { return };
        let gen = a.gen;
        match input {
            mouse::Input::Down(x, y) => {
                let tool = mouse::tool();
                let mon = ui::monitor_of(&a.mons, x, y);
                a.drag = Some(Drag { tool, points: vec![(x, y)], started: Instant::now(), time_ms: now_ms(), mon, drawn: Instant::now() });
            }
            mouse::Input::Move(x, y) => {
                let moved = a.cursor.map(|(px, py)| (px - x).abs() + (py - y).abs() > 3).unwrap_or(true);
                if moved {
                    a.cursor = Some((x, y));
                    a.moved_at = Instant::now();
                    a.hovered = false;
                }
                if let Some(d) = a.drag.as_mut() {
                    match d.tool {
                        mouse::BOX => {
                            d.points.truncate(1);
                            d.points.push((x, y));
                        }
                        mouse::TRACE => {
                            let last = *d.points.last().unwrap();
                            if (last.0 - x).abs() + (last.1 - y).abs() >= 2 && d.points.len() < 4000 {
                                d.points.push((x, y));
                            }
                        }
                        _ => {}
                    }
                    if d.tool != mouse::POINT && d.drawn.elapsed() >= Duration::from_millis(30) {
                        d.drawn = Instant::now();
                        let m = a.mons[d.mon];
                        let local: Vec<[i32; 2]> = d.points.iter().map(|p| [p.0 - m.x, p.1 - m.y]).collect();
                        ui::to_overlay(&self.app, gen, d.mon, json!({"kind": "live", "tool": mouse::tool_name(d.tool), "points": local}));
                    }
                }
            }
            mouse::Input::Up(x, y) => {
                let Some(mut d) = a.drag.take() else { return };
                ui::to_all_overlays(&self.app, gen, a.mons.len(), json!({"kind": "clear_live"}));
                let duration = d.started.elapsed().as_millis() as u64;
                match d.tool {
                    mouse::BOX => {
                        let (x0, y0) = d.points[0];
                        if (x - x0).abs() >= 6 && (y - y0).abs() >= 6 {
                            self.make_mark("box", vec![(x0, y0), (x, y)], d.time_ms, duration, None);
                        } else {
                            self.make_mark("point", vec![(x, y)], d.time_ms, duration, None);
                        }
                    }
                    mouse::TRACE => {
                        d.points.push((x, y));
                        let length: i32 = d.points.windows(2).map(|w| (w[0].0 - w[1].0).abs() + (w[0].1 - w[1].1).abs()).sum();
                        if d.points.len() >= 2 && length >= 8 {
                            self.make_mark("trace", d.points, d.time_ms, duration, None);
                        } else {
                            self.make_mark("point", vec![(x, y)], d.time_ms, duration, None);
                        }
                    }
                    _ => self.make_mark("point", vec![(x, y)], d.time_ms, duration, None),
                }
            }
            mouse::Input::Click(x, y, shot) => self.make_mark("click", vec![(x, y)], now_ms(), 0, shot),
        }
    }

    /// shot: 操作もで、クリックをアプリに渡す前に写し始めた写真 (同じ画面のときだけ使う)。
    fn make_mark(&mut self, via: &'static str, points: Vec<(i32, i32)>, time_ms: u64, duration_ms: u64,
        shot: Option<Arc<mouse::Shot>>) {
        let Some(a) = self.active.as_mut() else { return };
        let Some(&anchor) = points.first() else { return };
        let number = a.next;
        a.next += 1;
        a.quiet_ms = 0;
        let mon_index = ui::monitor_of(&a.mons, anchor.0, anchor.1);
        let mon = a.mons[mon_index];
        let window = inspect::window_at(anchor.0, anchor.1);
        let local: Vec<[i32; 2]> = points.iter().map(|p| [p.0 - mon.x, p.1 - mon.y]).collect();
        ui::to_overlay(&self.app, a.gen, mon_index, json!({"kind": "mark", "number": number, "via": via, "points": local}));
        let same_screen = |r: &windows::Win32::Foundation::RECT| {
            r.left == mon.x && r.top == mon.y && r.right - r.left == mon.w && r.bottom - r.top == mon.h
        };
        let early = shot.filter(|s| same_screen(&s.rect)).and_then(|s| s.take(Duration::from_secs(2)));
        let capture_ms = if early.is_some() { time_ms } else { now_ms() };
        let shot = early.unwrap_or_else(|| capture::capture(mon.x, mon.y, mon.w, mon.h));
        let (image, problem) = match shot {
            Ok(img) => (Some(img), String::new()),
            Err(e) => (None, e),
        };
        a.pending.insert(number, Slot { since: Instant::now(), done: None });
        let job = mark::Job { gen: a.gen, number, via, points, mon, image, shot_problem: problem, time_ms, capture_ms, duration_ms, window };
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let done = mark::run(job);
            let _ = tx.send(Cmd::Inspected(done));
        });
        self.bar_state();
    }

    /// 調べ終えた印を受け取る。前の回の物・外した物・取り消した物は捨てる。
    fn accept(&mut self, done: mark::Done) {
        if let Some(a) = self.active.as_mut() {
            if done.gen == a.gen {
                if let Some(slot) = a.pending.get_mut(&done.number) {
                    slot.done = Some(done);
                }
            }
        }
        self.flush();
    }

    /// 番号の小さい順に、調べ終えた印を送る。取り消した印は、調べ終わる前でも列から外す。
    fn flush(&mut self) {
        loop {
            let Some(a) = self.active.as_mut() else { return };
            let Some((&number, slot)) = a.pending.iter().next() else { break };
            let skipped = a.skip.contains(&number);
            if slot.done.is_none() && !skipped {
                break;
            }
            let slot = a.pending.remove(&number).unwrap();
            if skipped {
                a.skip.remove(&number);
                continue;
            }
            let done = slot.done.unwrap();
            a.sent.push(number);
            self.send(json!({"type": "event", "event": done.event}), Sent::Point(number));
            match (done.png, done.shot_error) {
                (Some(png), _) => {
                    let parts: Vec<&[u8]> = png.chunks(384 * 1024).collect();
                    for (i, part) in parts.iter().enumerate() {
                        self.send(json!({"type": "shot", "number": number, "index": i, "final": i + 1 == parts.len(),
                            "data": b64(part), "capture_ms": done.capture_ms}), Sent::Other);
                    }
                }
                (None, error) => {
                    self.send(json!({"type": "shot_error", "number": number,
                        "detail": error.unwrap_or_else(|| "写真を撮れませんでした".into())}), Sent::Other);
                }
            }
        }
        self.bar_state();
    }

    /// 調べ終わらない印を外す (all = false なら、時間切れの先頭だけ)。
    fn drop_unfinished(&mut self, all: bool) -> bool {
        let Some(a) = self.active.as_mut() else { return false };
        let late: Vec<u32> = a
            .pending
            .iter()
            .take_while(|(_, s)| all || s.done.is_none())
            .filter(|(n, s)| s.done.is_none() && !a.skip.contains(n) && (all || s.since.elapsed() >= MARK_TIMEOUT))
            .map(|(n, _)| *n)
            .collect();
        let late: Vec<u32> = if all { late } else { late.into_iter().take(1).collect() };
        for &n in &late {
            a.pending.remove(&n);
            push_error(a, format!("{n} 番の印は、調べ終わらなかったので残していません"));
            ui::to_all_overlays(&self.app, a.gen, a.mons.len(), json!({"kind": "undo", "number": n}));
        }
        if all {
            // 取り消し済みで調べ終わらない印も外す
            let skipped: Vec<u32> = a.pending.iter().filter(|(_, s)| s.done.is_none()).map(|(n, _)| *n).collect();
            for n in skipped {
                a.pending.remove(&n);
                a.skip.remove(&n);
            }
        }
        !late.is_empty()
    }

    fn undo(&mut self) {
        let Some(a) = self.active.as_mut() else { return };
        // 送っていない印は、どれも送った印より番号が大きい
        let pending = a.pending.keys().rev().find(|n| !a.skip.contains(n)).copied();
        let target = match (pending, a.sent.last().copied()) {
            (Some(p), _) => {
                a.skip.insert(p);
                Some(p)
            }
            (None, Some(s)) => {
                a.sent.pop();
                self.send(json!({"type": "event", "event": {"type": "undo", "time_ms": now_ms(), "number": s}}), Sent::Other);
                Some(s)
            }
            _ => None,
        };
        if let (Some(n), Some(a)) = (target, self.active.as_ref()) {
            ui::to_all_overlays(&self.app, a.gen, a.mons.len(), json!({"kind": "undo", "number": n}));
        }
        self.flush();
    }

    fn tick(&mut self) {
        let own = std::process::id();
        let Some(a) = self.active.as_mut() else { return };
        if a.started.elapsed() >= SESSION_LIMIT {
            self.stop("limit");
            return;
        }
        if a.quiet_ms >= a.silence_limit_ms {
            self.stop("silence");
            return;
        }
        // 無音で止まる前の 1 分は、帯に残りの秒を出す
        let left = silence_left_s(a);
        if left != a.warn_shown {
            a.warn_shown = left;
            self.bar_state();
        }
        let Some(a) = self.active.as_mut() else { return };
        let gen = a.gen;
        // マウスを 0.7 秒止めた所の部品
        if a.drag.is_none() && !a.hovered && !a.hover_busy && a.moved_at.elapsed() >= Duration::from_millis(700) {
            if let Some((x, y)) = a.cursor {
                a.hovered = true;
                let on_bar = x >= a.bar.left && x < a.bar.right && y >= a.bar.top && y < a.bar.bottom;
                let window = inspect::window_at(x, y);
                if !on_bar && window.pid != own {
                    a.hover_busy = true;
                    let mon_index = ui::monitor_of(&a.mons, x, y);
                    let mon = a.mons[mon_index];
                    let tx = self.tx.clone();
                    let time_ms = now_ms();
                    std::thread::spawn(move || {
                        unsafe {
                            let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
                        }
                        let found = inspect::Inspector::new().ok().and_then(|i| i.part_at(x, y)).map(|part| {
                            let target = mark::target_json(Some(&part), &window, &mon, "", false);
                            let rect = target["rect"].clone();
                            let event = json!({"type": "hover", "time_ms": time_ms, "page": mark::page(&window), "target": target,
                                "point": [x - mon.x, y - mon.y]});
                            (event, mon_index, rect)
                        });
                        let _ = tx.send(Cmd::Hovered(gen, found));
                    });
                }
            }
        }
        // 前の窓が替わったら、画面の移り変わりとして残す
        if !a.test_mode && a.fg_checked.elapsed() >= Duration::from_millis(500) {
            a.fg_checked = Instant::now();
            let fg = inspect::foreground();
            if fg.hwnd != 0 && fg.hwnd != a.fg && fg.pid != own {
                a.fg = fg.hwnd;
                let msg = json!({"type": "event", "event": {"type": "navigation", "time_ms": now_ms(), "page": mark::page(&fg), "heading": ""}});
                self.send(msg, Sent::Other);
            }
        }
        // 調べるのに時間がかかりすぎた印は外して、後の印を進める
        if self.drop_unfinished(false) {
            self.flush();
        }
    }

    fn stop(&mut self, reason: &'static str) {
        // 左ボタンは、何より先にアプリへ返す
        mouse::release();
        let Some(mut a) = self.active.take() else { return };
        self.hotkeys.recording(false);
        a.hook.take();
        a.drag = None;
        let audio_problem = a.audio.take().and_then(|r| r.finish());
        self.active = Some(a);
        // 録音の終わりまでの声と、調べている途中の印を受け取る (最大 10 秒)
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let waiting = self.active.as_ref().map(|a| !a.pending.is_empty()).unwrap_or(false);
            let timeout = if waiting { Duration::from_millis(200) } else { Duration::from_millis(0) };
            match self.rx.recv_timeout(timeout) {
                Ok(Cmd::Audio(bytes)) => self.send_audio(bytes),
                Ok(Cmd::AudioProblem(_)) => {} // 止めたときの問題は、下で audio_problem として送る
                Ok(Cmd::Inspected(done)) => self.accept(done),
                Ok(Cmd::Status(reply)) => {
                    let _ = reply.send(self.status());
                }
                Ok(Cmd::Test(_, reply)) => {
                    let _ = reply.send(json!({"ok": false, "error": "止めている途中です"}));
                }
                Ok(_) => {}
                Err(_) if !waiting => break,
                Err(_) => {}
            }
            self.collect();
            if Instant::now() >= deadline {
                break;
            }
        }
        // 調べ終わらない印は外し、その後の調べ終えた印は送る
        self.drop_unfinished(true);
        self.flush();
        // 送った知らせの返事 (と声の送り直し) が出そろうまで待つ (最大 20 秒)
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let busy = self.active.as_ref().map(|a| !a.inflight.is_empty() || a.audio_resend_from.is_some()).unwrap_or(false);
            if !busy || Instant::now() >= deadline {
                break;
            }
            let reply = self.active.as_ref().map(|a| a.conn.recv(Duration::from_millis(500)));
            match reply {
                Some(Ok(r)) => self.on_reply(r),
                Some(Err(e)) if e.contains("止まりました") => break,
                _ => {}
            }
            self.resend_audio();
        }
        let mut a = self.active.take().unwrap();
        let unanswered = a.inflight.len();
        if unanswered > 0 {
            push_error(&mut a, format!("受け手から {unanswered} 通の返事を受け取れないまま止めました"));
        }
        let mut stop = json!({"type": "stop", "ended_ms": now_ms(), "reason": reason});
        let mut problems: Vec<String> = audio_problem.into_iter().collect();
        if a.audio_lost {
            problems.push("声の保存に失敗が続き、途中から声を残せていません".into());
        }
        if !problems.is_empty() {
            stop["audio_problem"] = json!(problems.join(" / ").chars().take(300).collect::<String>());
        }
        let mut result = json!({"ok": false, "error": "受け手が止める知らせに答えませんでした"});
        if a.conn.send(&stop).is_ok() {
            // 待ちきれなかった返事が先に来るので、その数だけ読み飛ばす
            let mut ahead = a.inflight.len();
            let deadline = Instant::now() + Duration::from_secs(30);
            while Instant::now() < deadline {
                match a.conn.recv(Duration::from_millis(500)) {
                    Ok(reply) if ahead == 0 => {
                        result = reply;
                        break;
                    }
                    Ok(_) => ahead -= 1,
                    Err(e) if e.contains("止まりました") => break,
                    Err(_) => {}
                }
            }
        }
        a.conn.close();
        ui::close_overlays(&self.app);
        mouse::set_pass(vec![]);
        mouse::set_monitors(vec![]);
        crate::tray_state(&self.app, false);
        result["errors"] = json!(a.errors);
        result["id"] = json!(a.id);
        result["folder"] = json!(a.folder);
        let query = format!("id={}&folder={}&errors={}", urlencode(&a.id), urlencode(&a.folder), urlencode(&a.errors.join("\n")));
        let _ = ui::open_card(&self.app, &ui::primary(&self.app, &a.mons), &query);
        ui::sessions_changed(&self.app);
        self.last_done = result;
    }

    /// 試験の入口 (SASHITE_TEST_PORT のときだけ開く)。マウスの代わりに点と線を渡す。
    fn test(&mut self, cmd: Value) -> Value {
        let kind = cmd.get("cmd").and_then(Value::as_str).unwrap_or("");
        match kind {
            "toggle" => {
                self.handle(Cmd::Toggle);
                self.status()
            }
            "tool" => {
                let tool = match cmd.get("tool").and_then(Value::as_str).unwrap_or("") {
                    "box" => mouse::BOX,
                    "trace" => mouse::TRACE,
                    "operate" => mouse::OPERATE,
                    _ => mouse::POINT,
                };
                self.set_tool(tool);
                self.status()
            }
            "input" => {
                let gap = cmd.get("gap_ms").and_then(Value::as_u64).unwrap_or(15);
                for step in cmd.get("events").and_then(Value::as_array).cloned().unwrap_or_default() {
                    let name = step.get(0).and_then(Value::as_str).unwrap_or("");
                    let x = step.get(1).and_then(Value::as_f64).unwrap_or(0.0).round() as i32;
                    let y = step.get(2).and_then(Value::as_f64).unwrap_or(0.0).round() as i32;
                    let input = match name {
                        "down" => mouse::Input::Down(x, y),
                        "up" => mouse::Input::Up(x, y),
                        // 見張りと同じく、クリックの前に写し始める
                        "click" => mouse::Input::Click(x, y, mouse::shot_before_click(x, y)),
                        _ => mouse::Input::Move(x, y),
                    };
                    self.on_mouse(input);
                    std::thread::sleep(Duration::from_millis(gap));
                }
                self.status()
            }
            "undo" => {
                self.undo();
                self.status()
            }
            "status" => {
                self.collect();
                self.status()
            }
            "silence" => {
                // 次の回から、無音の上限を縮める (試験だけ)
                self.test_silence_ms = cmd.get("ms").and_then(Value::as_u64).map(|ms| ms.max(1000));
                json!({"ok": true, "silence_ms": self.test_silence_ms})
            }
            "quit" => {
                let app = self.app.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    app.exit(0);
                });
                json!({"ok": true, "quitting": true})
            }
            _ => json!({"ok": false, "error": "知らない試験の命令です"}),
        }
    }
}

pub fn urlencode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_values() {
        assert_eq!(b64(b""), "");
        assert_eq!(b64(b"f"), "Zg==");
        assert_eq!(b64(b"fo"), "Zm8=");
        assert_eq!(b64(b"foo"), "Zm9v");
        assert_eq!(b64("指".as_bytes()), "5oyH");
    }

    #[test]
    fn loudness_skips_the_wav_header_and_finds_voice() {
        let mut quiet = audio::wav_header();
        quiet.extend(std::iter::repeat([0x10u8, 0x00]).take(16_000).flatten()); // 1 秒・ごく小さい音
        assert_eq!(loudness(&quiet), (false, 1000));
        let voice: Vec<u8> = (0..8_000).flat_map(|i| (((i as f32 / 8.0).sin() * 3000.0) as i16).to_le_bytes()).collect();
        assert_eq!(loudness(&voice), (true, 500));
    }

    #[test]
    fn urlencode_keeps_safe_bytes() {
        assert_eq!(urlencode("a b/指"), "a%20b%2F%E6%8C%87");
    }
}
