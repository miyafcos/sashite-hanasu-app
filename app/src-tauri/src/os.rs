//! クリップボード・ファイルとフォルダを開く操作・Windows の起動時に立ち上げる設定・同時に 2 つ動かさない印。
use windows::core::{HSTRING, PCWSTR};
use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

const CF_UNICODETEXT: u32 = 13;

pub fn copy_text(text: &str) -> Result<(), String> {
    let wide: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let mut opened = false;
        for _ in 0..10 {
            if OpenClipboard(None).is_ok() {
                opened = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        if !opened {
            return Err("クリップボードがほかのアプリに使われています".into());
        }
        let result = (|| -> Result<(), String> {
            EmptyClipboard().map_err(|e| e.message())?;
            let mem = GlobalAlloc(GMEM_MOVEABLE, wide.len() * 2).map_err(|e| e.message())?;
            let ptr = GlobalLock(mem) as *mut u16;
            if ptr.is_null() {
                let _ = GlobalFree(Some(mem));
                return Err("クリップボードに書けませんでした".into());
            }
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            let _ = GlobalUnlock(mem);
            if let Err(e) = SetClipboardData(CF_UNICODETEXT, Some(HANDLE(mem.0))) {
                let _ = GlobalFree(Some(HGLOBAL(mem.0)));
                return Err(e.message());
            }
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

/// 保存先 (root) の中のファイル (指摘.md・見返し.html・写真) とフォルダだけを、既定のアプリで開く。
/// ネットワークの場所 (\\server\share) と、保存先の外は開かない。
pub fn open_inside(path: &str, root: &str) -> Result<(), String> {
    let remote = |p: &str| p.starts_with("\\\\") || p.starts_with("//");
    if remote(path) || remote(root) {
        return Err(format!("ネットワークの場所は開きません: {path}"));
    }
    let target = std::fs::canonicalize(path).map_err(|_| format!("見つかりません: {path}"))?;
    let base = std::fs::canonicalize(root).map_err(|_| format!("保存先が見つかりません: {root}"))?;
    if !target.starts_with(&base) {
        return Err(format!("保存先の外は開きません: {path}"));
    }
    let allowed = target.is_dir()
        || (target.is_file()
            && target.extension().and_then(|e| e.to_str()).map(|e| matches!(e.to_ascii_lowercase().as_str(), "md" | "html" | "png" | "json" | "txt")).unwrap_or(false));
    if !allowed {
        return Err(format!("開けない種類のファイルです: {path}"));
    }
    let r = unsafe { ShellExecuteW(None, &HSTRING::from("open"), &HSTRING::from(path), PCWSTR::null(), PCWSTR::null(), SW_SHOWNORMAL) };
    if r.0 as isize <= 32 {
        return Err(format!("開けませんでした ({}): {path}", r.0 as isize));
    }
    Ok(())
}

/// Windows の起動時に立ち上げる登録 (今の利用者だけ・管理者の権限は要らない)。
const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_NAME: &str = "SashiteHanasu";

fn read_value(subkey: &str, name: &str) -> Option<String> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_SZ};
    let mut buf = vec![0u16; 2048];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(subkey), &HSTRING::from(name), RRF_RT_REG_SZ, None,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void), Some(&mut size))
    };
    if r.is_err() {
        return None;
    }
    let len = (size as usize / 2).saturating_sub(1).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..len]))
}

/// value が None なら値を消す (無ければ何もしない)。
fn write_value(subkey: &str, name: &str, value: Option<&str>) -> Result<(), String> {
    use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows::Win32::System::Registry::{RegDeleteKeyValueW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ};
    let r = unsafe {
        match value {
            Some(v) => {
                let wide: Vec<u16> = v.encode_utf16().chain(std::iter::once(0)).collect();
                RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(subkey), &HSTRING::from(name), REG_SZ.0,
                    Some(wide.as_ptr() as *const std::ffi::c_void), (wide.len() * 2) as u32)
            }
            None => {
                let r = RegDeleteKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(subkey), &HSTRING::from(name));
                if r == ERROR_FILE_NOT_FOUND { windows::Win32::Foundation::ERROR_SUCCESS } else { r }
            }
        }
    };
    r.ok().map_err(|e| format!("Windows の起動時の設定を変えられませんでした: {}", e.message()))
}

/// タスクマネージャーの「スタートアップ」で無効にした印 (値の最初のバイトが奇数なら無効)。
const APPROVED_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Explorer\\StartupApproved\\Run";

fn run_command() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| format!("アプリの場所が分かりません: {e}"))?;
    Ok(format!("\"{}\"", exe.display()))
}

fn disabled_in_task_manager() -> bool {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_BINARY};
    let mut buf = [0u8; 64];
    let mut size = buf.len() as u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(APPROVED_KEY), &HSTRING::from(RUN_NAME), RRF_RT_REG_BINARY, None,
            Some(buf.as_mut_ptr() as *mut std::ffi::c_void), Some(&mut size))
    };
    r.is_ok() && size > 0 && buf[0] & 1 == 1
}

fn points_here() -> bool {
    match (run_command(), read_value(RUN_KEY, RUN_NAME)) {
        (Ok(current), Some(stored)) => stored.eq_ignore_ascii_case(&current),
        _ => false,
    }
}

/// 起動時に立ち上がる状態か (今の exe を指していて、タスクマネージャーで無効にされていない)。
pub fn login_start() -> bool {
    points_here() && !disabled_in_task_manager()
}

/// 起動時に立ち上げる登録を、今の exe で入れ直す・外す。
/// 入れるときは、タスクマネージャーで無効にした印 (このアプリの分だけ) も外す (ここで ✓ を入れたのは、立ち上げたいという意味なので)。
/// 外すときは、今の exe を指す登録だけを消す (別の場所のこのアプリの登録は残す)。
/// 呼ぶのは、設定の画面で ✓ を変えたとき (login_start() と違うとき) だけ。
pub fn set_login_start(on: bool) -> Result<(), String> {
    if on == login_start() {
        return Ok(());
    }
    if !on {
        return if points_here() { write_value(RUN_KEY, RUN_NAME, None) } else { Ok(()) };
    }
    write_value(RUN_KEY, RUN_NAME, Some(&run_command()?))?;
    if disabled_in_task_manager() {
        write_value(APPROVED_KEY, RUN_NAME, None)?;
    }
    Ok(())
}

/// Windows 11 がタスクトレイのアイコンごとに持つ設定の置き場。
pub const TRAY_KEY: &str = "Control Panel\\NotifyIconSettings";

fn read_dword(subkey: &str, name: &str) -> Option<u32> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let mut v = 0u32;
    let mut size = 4u32;
    let r = unsafe {
        RegGetValueW(HKEY_CURRENT_USER, &HSTRING::from(subkey), &HSTRING::from(name), RRF_RT_REG_DWORD, None,
            Some(&mut v as *mut u32 as *mut std::ffi::c_void), Some(&mut size))
    };
    r.is_ok().then_some(v)
}

fn subkeys(key: &str) -> Vec<String> {
    use windows::core::PWSTR;
    use windows::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ};
    let mut out = vec![];
    unsafe {
        let mut h = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, &HSTRING::from(key), None, KEY_READ, &mut h).is_err() {
            return out;
        }
        for i in 0..4096u32 {
            let mut buf = [0u16; 256];
            let mut len = buf.len() as u32;
            if RegEnumKeyExW(h, i, Some(PWSTR(buf.as_mut_ptr())), &mut len, None, None, None, None).is_err() {
                break;
            }
            out.push(String::from_utf16_lossy(&buf[..len as usize]));
        }
        let _ = RegCloseKey(h);
    }
    out
}

/// タスクトレイのアイコンを ^ の中に隠さず、いつも見えるようにする (exe のアイコンの分だけ)。
/// 利用者が Windows の設定で出す・隠すをもう決めていたら (IsPromoted がある)、変えない。
/// Windows はアイコンの登録を少し後に作るので、見つからなければ false (呼ぶ側が少し待ってもう一度呼ぶ)。
pub fn keep_tray_icon_visible(root: &str, exe: &str) -> Result<bool, String> {
    let mut found = false;
    for name in subkeys(root) {
        let key = format!("{root}\\{name}");
        let path = expand_known_folder(&read_value(&key, "ExecutablePath").unwrap_or_default());
        if !path.eq_ignore_ascii_case(exe) {
            continue;
        }
        found = true;
        if read_dword(&key, "IsPromoted").is_none() {
            use windows::Win32::System::Registry::{RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD};
            let one = 1u32;
            let r = unsafe {
                RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(key.as_str()), &HSTRING::from("IsPromoted"), REG_DWORD.0,
                    Some(&one as *const u32 as *const std::ffi::c_void), 4)
            };
            r.ok().map_err(|e| format!("タスクトレイのアイコンを出したままにできませんでした: {}", e.message()))?;
        }
    }
    Ok(found)
}

/// Windows は Program Files などの場所を {GUID}\\... の形で書くので、ふつうのパスに広げる。
fn expand_known_folder(path: &str) -> String {
    use windows::core::GUID;
    use windows::Win32::System::Com::CoTaskMemFree;
    use windows::Win32::UI::Shell::{SHGetKnownFolderPath, KF_FLAG_DEFAULT};
    let Some(rest) = path.strip_prefix('{') else { return path.to_string() };
    let Some((id, tail)) = rest.split_once('}') else { return path.to_string() };
    let Ok(guid) = GUID::try_from(id) else { return path.to_string() };
    unsafe {
        match SHGetKnownFolderPath(&guid, KF_FLAG_DEFAULT, None) {
            Ok(p) => {
                let base = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as *const std::ffi::c_void));
                if base.is_empty() { path.to_string() } else { format!("{base}{tail}") }
            }
            Err(_) => path.to_string(),
        }
    }
}

/// 同じ利用者で、すでに動いているか (動いていなければ、この印を持ったまま動く)。
pub fn already_running() -> bool {
    use windows::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS};
    use windows::Win32::System::Threading::CreateMutexW;
    unsafe {
        match CreateMutexW(None, false, &HSTRING::from("Local\\sashite-hanasu-app")) {
            // 印は閉じない (動いている間ずっと持つ)
            Ok(_) => GetLastError() == ERROR_ALREADY_EXISTS,
            Err(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 試験用のキー (HKCU\\Software\\sashite-hanasu-test) に書いて読み、消す。起動時の登録には触らない。
    #[test]
    fn registry_value_round_trip_on_a_test_key() {
        let key = "Software\\sashite-hanasu-test";
        write_value(key, "probe", Some("\"C:\\指して話す\\a.exe\"")).unwrap();
        assert_eq!(read_value(key, "probe").as_deref(), Some("\"C:\\指して話す\\a.exe\""));
        write_value(key, "probe", None).unwrap();
        assert_eq!(read_value(key, "probe"), None);
        write_value(key, "probe", None).unwrap(); // 無い値を消しても失敗しない
        unsafe {
            let _ = windows::Win32::System::Registry::RegDeleteKeyW(windows::Win32::System::Registry::HKEY_CURRENT_USER, &HSTRING::from(key));
        }
    }

    /// 試験用のキーに、Windows のアイコンの設定と同じ形を作って試す (本物のタスクトレイの設定には触らない)。
    #[test]
    fn tray_icon_is_promoted_once_and_a_user_choice_is_kept() {
        use windows::Win32::System::Registry::{RegDeleteKeyW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_DWORD};
        let root = "Software\\sashite-hanasu-test-tray";
        let (a, b) = (format!("{root}\\111"), format!("{root}\\222"));
        write_value(&a, "ExecutablePath", Some("C:\\x\\other.exe")).unwrap();
        write_value(&b, "ExecutablePath", Some("C:\\x\\Sashite-App.exe")).unwrap();
        assert_eq!(keep_tray_icon_visible(root, "C:\\nowhere\\sashite-app.exe"), Ok(false));
        // Program Files は {GUID}\\... の形で書かれる (FOLDERID_ProgramFilesX64)
        let pf = expand_known_folder("{6D809377-6AF0-444B-8957-A3773F02200E}\\Tailscale\\x.exe");
        assert!(pf.to_ascii_lowercase().ends_with("program files\\tailscale\\x.exe"), "{pf}");
        assert_eq!(expand_known_folder("C:\\a\\b.exe"), "C:\\a\\b.exe");
        assert_eq!(keep_tray_icon_visible(root, "C:\\x\\sashite-app.exe"), Ok(true));
        assert_eq!(read_dword(&b, "IsPromoted"), Some(1));
        assert_eq!(read_dword(&a, "IsPromoted"), None, "ほかのアプリのアイコンは変えない");
        // 利用者が隠すと決めた (0) なら、そのまま
        let zero = 0u32;
        unsafe {
            let _ = RegSetKeyValueW(HKEY_CURRENT_USER, &HSTRING::from(b.as_str()), &HSTRING::from("IsPromoted"), REG_DWORD.0,
                Some(&zero as *const u32 as *const std::ffi::c_void), 4);
        }
        assert_eq!(keep_tray_icon_visible(root, "C:\\x\\sashite-app.exe"), Ok(true));
        assert_eq!(read_dword(&b, "IsPromoted"), Some(0));
        unsafe {
            for k in [a.as_str(), b.as_str(), root] {
                let _ = RegDeleteKeyW(HKEY_CURRENT_USER, &HSTRING::from(k));
            }
        }
    }
}
