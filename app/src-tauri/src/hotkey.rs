//! PC 全体のキー (RegisterHotKey)。呼び出しのキーは常に、道具のキーは録音中だけ登録する。
use std::sync::mpsc::{channel, Sender};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY, WM_QUIT,
};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Action {
    Toggle,
    Tool(u8),
    Undo,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Combo {
    pub mods: u32,
    pub vk: u32,
}

/// "Alt+S"・"Ctrl+Shift+F9"・"Win+Alt+S" などを読む。修飾キーが 1 つは要る。
pub fn parse(text: &str) -> Result<Combo, String> {
    let mut mods = 0u32;
    let mut key: Option<u32> = None;
    for part in text.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "alt" => mods |= MOD_ALT.0,
            "ctrl" | "control" => mods |= MOD_CONTROL.0,
            "shift" => mods |= MOD_SHIFT.0,
            "win" | "windows" => mods |= MOD_WIN.0,
            other => {
                if key.is_some() {
                    return Err(format!("キーが 2 つあります: {text}"));
                }
                key = Some(virtual_key(other).ok_or_else(|| format!("読めないキーです: {part}"))?);
            }
        }
    }
    let vk = key.ok_or_else(|| "修飾キーのほかに、文字か数字のキーを 1 つ書いてください (例 Alt+S)".to_string())?;
    if mods == 0 {
        return Err("Alt・Ctrl・Shift・Win のどれかと組み合わせてください (例 Alt+S)".into());
    }
    Ok(Combo { mods, vk })
}

fn virtual_key(name: &str) -> Option<u32> {
    let upper = name.to_ascii_uppercase();
    let bytes = upper.as_bytes();
    if bytes.len() == 1 && (bytes[0].is_ascii_uppercase() || bytes[0].is_ascii_digit()) {
        return Some(bytes[0] as u32);
    }
    if let Some(n) = upper.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
        if (1..=24).contains(&n) {
            return Some(0x70 + n - 1);
        }
    }
    match upper.as_str() {
        "SPACE" => Some(0x20),
        "BACKSPACE" => Some(0x08),
        "PAUSE" => Some(0x13),
        "INSERT" => Some(0x2D),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        _ => None,
    }
}

pub fn label(combo: Combo) -> String {
    let mut parts = vec![];
    if combo.mods & MOD_CONTROL.0 != 0 {
        parts.push("Ctrl".to_string());
    }
    if combo.mods & MOD_ALT.0 != 0 {
        parts.push("Alt".to_string());
    }
    if combo.mods & MOD_SHIFT.0 != 0 {
        parts.push("Shift".to_string());
    }
    if combo.mods & MOD_WIN.0 != 0 {
        parts.push("Win".to_string());
    }
    let key = match combo.vk {
        0x20 => "Space".to_string(),
        0x08 => "Backspace".to_string(),
        0x13 => "Pause".to_string(),
        0x2D => "Insert".to_string(),
        0x24 => "Home".to_string(),
        0x23 => "End".to_string(),
        0x70..=0x87 => format!("F{}", combo.vk - 0x6F),
        vk => char::from_u32(vk).map(|c| c.to_string()).unwrap_or_default(),
    };
    parts.push(key);
    parts.join("+")
}

const ID_TOGGLE: i32 = 1;
const TOOL_KEYS: [(i32, u32); 5] = [(11, 0x31), (12, 0x32), (13, 0x33), (14, 0x34), (15, 0x08)]; // Alt+1..4・Alt+Backspace
const MSG_SET_MAIN: u32 = WM_APP + 1;
const MSG_RECORDING: u32 = WM_APP + 2;

pub struct Hotkeys {
    thread: u32,
    replies: std::sync::Mutex<std::sync::mpsc::Receiver<Result<(), String>>>,
}

fn register(id: i32, combo: Combo) -> Result<(), String> {
    unsafe { RegisterHotKey(None, id, HOT_KEY_MODIFIERS(combo.mods) | MOD_NOREPEAT, combo.vk) }
        .map_err(|e| format!("{} はほかのアプリが使っています ({})", label(combo), e.message()))
}

impl Hotkeys {
    /// キーの見張りを始める。返す Result は、呼び出しのキーを登録できたか。
    pub fn start(main: Combo, on_key: impl Fn(Action) + Send + 'static) -> (Hotkeys, Result<(), String>) {
        let (tid_tx, tid_rx) = channel();
        let (reply_tx, reply_rx) = channel::<Result<(), String>>();
        std::thread::spawn(move || run(main, on_key, tid_tx, reply_tx));
        let thread = tid_rx.recv().unwrap_or(0);
        let first = reply_rx.recv().unwrap_or_else(|_| Err("キーの見張りを始められませんでした".into()));
        (Hotkeys { thread, replies: std::sync::Mutex::new(reply_rx) }, first)
    }

    /// 呼び出しのキーを替える。登録できなければ前のキーに戻して、理由を返す。
    pub fn set_main(&self, combo: Combo) -> Result<(), String> {
        unsafe { PostThreadMessageW(self.thread, MSG_SET_MAIN, windows::Win32::Foundation::WPARAM(combo.mods as usize),
            windows::Win32::Foundation::LPARAM(combo.vk as isize)) }
        .map_err(|e| e.message())?;
        self.replies.lock().unwrap().recv_timeout(std::time::Duration::from_secs(3)).unwrap_or(Err("キーの見張りが答えません".into()))
    }

    /// 録音中だけ、道具のキー (Alt+1〜4・Alt+Backspace) を登録する。
    pub fn recording(&self, on: bool) {
        unsafe {
            let _ = PostThreadMessageW(self.thread, MSG_RECORDING, windows::Win32::Foundation::WPARAM(on as usize),
                windows::Win32::Foundation::LPARAM(0));
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(self.thread, WM_QUIT, Default::default(), Default::default());
        }
    }
}

fn run(main: Combo, on_key: impl Fn(Action), tid_tx: Sender<u32>, reply_tx: Sender<Result<(), String>>) {
    let mut msg = MSG::default();
    unsafe {
        // メッセージの列を作ってから、スレッドの番号を知らせる。
        let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
        let _ = tid_tx.send(GetCurrentThreadId());
    }
    let mut current = main;
    let _ = reply_tx.send(register(ID_TOGGLE, current));
    loop {
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            break;
        }
        match msg.message {
            WM_HOTKEY => match msg.wParam.0 as i32 {
                ID_TOGGLE => on_key(Action::Toggle),
                15 => on_key(Action::Undo),
                id @ 11..=14 => on_key(Action::Tool((id - 11) as u8)),
                _ => {}
            },
            MSG_SET_MAIN => {
                let next = Combo { mods: msg.wParam.0 as u32, vk: msg.lParam.0 as u32 };
                unsafe {
                    let _ = UnregisterHotKey(None, ID_TOGGLE);
                }
                let result = register(ID_TOGGLE, next);
                if result.is_ok() {
                    current = next;
                } else {
                    let _ = register(ID_TOGGLE, current);
                }
                let _ = reply_tx.send(result);
            }
            MSG_RECORDING => {
                for (id, vk) in TOOL_KEYS {
                    unsafe {
                        if msg.wParam.0 != 0 {
                            let _ = RegisterHotKey(None, id, MOD_ALT | MOD_NOREPEAT, vk);
                        } else {
                            let _ = UnregisterHotKey(None, id);
                        }
                    }
                }
            }
            _ => unsafe {
                DispatchMessageW(&msg);
            },
        }
    }
    unsafe {
        let _ = UnregisterHotKey(None, ID_TOGGLE);
        for (id, _) in TOOL_KEYS {
            let _ = UnregisterHotKey(None, id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_common_keys() {
        assert_eq!(parse("Alt+S").unwrap(), Combo { mods: MOD_ALT.0, vk: 0x53 });
        assert_eq!(parse(" ctrl + shift + f9 ").unwrap(), Combo { mods: MOD_CONTROL.0 | MOD_SHIFT.0, vk: 0x78 });
        assert_eq!(label(parse("win+alt+s").unwrap()), "Alt+Win+S");
        assert_eq!(label(parse("Alt+S").unwrap()), "Alt+S");
    }

    #[test]
    fn refuses_keys_without_modifier_or_with_two_keys() {
        assert!(parse("S").is_err());
        assert!(parse("Alt+S+D").is_err());
        assert!(parse("Alt+ほ").is_err());
        assert!(parse("Alt").is_err());
    }

    #[test]
    fn every_accepted_key_reads_back_after_saving() {
        let mut names: Vec<String> = ('A'..='Z').chain('0'..='9').map(|c| c.to_string()).collect();
        names.extend((1..=24).map(|n| format!("F{n}")));
        names.extend(["Space", "Backspace", "Pause", "Insert", "Home", "End"].map(String::from));
        for name in names {
            let combo = parse(&format!("Ctrl+Shift+{name}")).unwrap();
            assert_eq!(parse(&label(combo)).unwrap(), combo, "{name}");
            assert_eq!(label(combo), format!("Ctrl+Shift+{name}"));
        }
    }
}
