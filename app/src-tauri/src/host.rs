//! 受け手 (Python の host/host.py) とのやりとり。拡張機能と同じ形 (4 バイトの長さ + JSON)。
use crate::settings::Settings;
use serde_json::Value;
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::Duration;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn command(settings: &Settings) -> Result<Command, String> {
    if settings.host.trim().is_empty() || !std::path::Path::new(&settings.host).is_file() {
        return Err(format!("受け手 (host.py) が見つかりません: 「{}」。設定で場所を指定してください。", settings.host));
    }
    let mut cmd = Command::new(&settings.python);
    cmd.args(["-X", "utf8", "-B", &settings.host])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW);
    if !settings.host_config.trim().is_empty() {
        cmd.env("SASHITE_HOST_CONFIG", &settings.host_config);
    }
    Ok(cmd)
}

pub fn frame(msg: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(msg).unwrap_or_default();
    let mut out = (body.len() as u32).to_le_bytes().to_vec();
    out.extend_from_slice(&body);
    out
}

fn read_frame(stream: &mut impl Read) -> Option<Value> {
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).ok()?;
    let size = u32::from_le_bytes(head) as usize;
    if size == 0 || size > 64 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; size];
    stream.read_exact(&mut body).ok()?;
    serde_json::from_slice(&body).ok()
}

/// 1 回分の録音の接続。書き込みは専用のスレッドが行う (受け手が詰まっても、録音の流れは止まらない)。
pub struct Conn {
    child: Child,
    writer: Option<Sender<Vec<u8>>>,
    broken: Arc<AtomicBool>,
    replies: Receiver<Value>,
}

impl Conn {
    pub fn open(settings: &Settings) -> Result<Conn, String> {
        let mut child = command(settings)?.spawn().map_err(|e| format!("受け手を起動できませんでした ({}): {e}", settings.python))?;
        let mut stdin: ChildStdin = child.stdin.take().ok_or("受け手の入口がありません")?;
        let mut stdout = child.stdout.take().ok_or("受け手の出口がありません")?;
        let (tx, rx) = channel();
        std::thread::spawn(move || {
            while let Some(reply) = read_frame(&mut stdout) {
                if tx.send(reply).is_err() {
                    break;
                }
            }
        });
        let broken = Arc::new(AtomicBool::new(false));
        let flag = broken.clone();
        let (wtx, wrx) = channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for buf in wrx {
                if stdin.write_all(&buf).and_then(|_| stdin.flush()).is_err() {
                    flag.store(true, Ordering::SeqCst);
                    break;
                }
            }
            // ここで入口を閉じる (受け手は読み終えて終わる)
        });
        Ok(Conn { child, writer: Some(wtx), broken, replies: rx })
    }

    /// 送る列に入れる (待たない)。受け手への入口が壊れていたら失敗を返す。
    pub fn send(&mut self, msg: &Value) -> Result<(), String> {
        if self.broken.load(Ordering::SeqCst) {
            return Err("受け手に送れませんでした (受け手が止まったか、入口が閉じました)".into());
        }
        let writer = self.writer.as_ref().ok_or("受け手への入口が閉じています")?;
        writer.send(frame(msg)).map_err(|_| "受け手に送れませんでした".to_string())
    }

    pub fn recv(&self, timeout: Duration) -> Result<Value, String> {
        match self.replies.recv_timeout(timeout) {
            Ok(v) => Ok(v),
            Err(RecvTimeoutError::Timeout) => Err("受け手が答えません".into()),
            Err(RecvTimeoutError::Disconnected) => Err("受け手が止まりました".into()),
        }
    }

    /// たまった返事を全部取る。
    pub fn drain(&self) -> Vec<Value> {
        self.replies.try_iter().collect()
    }

    pub fn close(mut self) {
        self.writer.take();
        for _ in 0..50 {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = self.child.kill();
    }
}

/// 1 件だけ聞いて答えをもらう (一覧・開く・待つ など)。
pub fn ask(settings: &Settings, msg: &Value, timeout: Duration) -> Result<Value, String> {
    let mut conn = Conn::open(settings)?;
    conn.send(msg)?;
    let reply = conn.recv(timeout);
    conn.close();
    let reply = reply?;
    if reply.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(reply.get("error").and_then(Value::as_str).unwrap_or("受け手が断りました").to_string());
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip() {
        let msg = serde_json::json!({"type": "ping", "text": "指して話す"});
        let bytes = frame(&msg);
        assert_eq!(read_frame(&mut &bytes[..]).unwrap(), msg);
    }
}
