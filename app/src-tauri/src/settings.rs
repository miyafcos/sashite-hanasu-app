//! 設定 (呼び出しのキー・Python と受け手の場所)。%APPDATA%\sashite-hanasu\settings.json に置く。
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// 録音を始める・止めるキー (例 "Alt+S")。
    pub hotkey: String,
    /// 受け手を動かす Python。
    pub python: String,
    /// 受け手 (host/host.py) の場所。
    pub host: String,
    /// 受け手の設定 (保存先)。空なら受け手の既定 (host/config.json)。
    pub host_config: String,
}

impl Default for Settings {
    fn default() -> Self {
        Settings { hotkey: "Alt+S".into(), python: default_python(), host: default_host(), host_config: String::new() }
    }
}

fn default_python() -> String {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        for version in ["Python312", "Python313", "Python311"] {
            let candidate = Path::new(&local).join("Programs").join("Python").join(version).join("python.exe");
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    "python".into()
}

/// アプリの exe から上へたどって、リポの host/host.py を探す (app/src-tauri/target/release/x.exe の形)。
fn default_host() -> String {
    if let Ok(exe) = std::env::current_exe() {
        for dir in exe.ancestors().skip(1).take(6) {
            let candidate = dir.join("host").join("host.py");
            if candidate.is_file() {
                return candidate.to_string_lossy().into_owned();
            }
        }
    }
    String::new()
}

pub fn path() -> PathBuf {
    if let Ok(custom) = std::env::var("SASHITE_APP_SETTINGS") {
        return PathBuf::from(custom);
    }
    let base = std::env::var("APPDATA").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("."));
    base.join("sashite-hanasu").join("settings.json")
}

pub fn load() -> Settings {
    let mut settings: Settings = std::fs::read(path())
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if settings.hotkey.trim().is_empty() {
        settings.hotkey = "Alt+S".into();
    }
    if settings.python.trim().is_empty() {
        settings.python = default_python();
    }
    if settings.host.trim().is_empty() {
        settings.host = default_host();
    }
    settings
}

/// 前の設定を .bak に写してから書く。
/// 保存する前に確かめる: Python は python.exe などの名前・受け手は host.py・設定は .json。ネットワークの場所は使わない。
pub fn check(s: &Settings) -> Result<(), String> {
    let remote = |p: &str| p.starts_with("\\\\") || p.starts_with("//");
    let py = Path::new(s.python.trim());
    let name = py.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    if !matches!(name.as_str(), "python.exe" | "python3.exe" | "pythonw.exe" | "py.exe" | "python" | "python3" | "py") {
        return Err(format!("受け手を動かす Python には python.exe を指定してください: {}", s.python));
    }
    if remote(&s.python) || (py.components().count() > 1 && !py.is_file()) {
        return Err(format!("Python が見つかりません: {}", s.python));
    }
    let host = Path::new(s.host.trim());
    if remote(&s.host) || host.file_name().and_then(|n| n.to_str()) != Some("host.py") || !host.is_file() {
        return Err(format!("受け手 (host.py) が見つかりません: {}", s.host));
    }
    let config = s.host_config.trim();
    if !config.is_empty() {
        let c = Path::new(config);
        if remote(config) || c.extension().and_then(|e| e.to_str()) != Some("json") || !c.is_file() {
            return Err(format!("受け手の設定ファイル (.json) が見つかりません: {config}"));
        }
    }
    Ok(())
}

pub fn save(settings: &Settings) -> Result<(), String> {
    let file = path();
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("設定のフォルダを作れませんでした: {e}"))?;
    }
    if file.is_file() {
        let _ = std::fs::copy(&file, file.with_extension("json.bak"));
    }
    let text = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
    let pending = file.with_extension("json.part");
    std::fs::write(&pending, text).map_err(|e| format!("設定を書けませんでした: {e}"))?;
    std::fs::rename(&pending, &file).map_err(|e| format!("設定を書けませんでした: {e}"))
}
