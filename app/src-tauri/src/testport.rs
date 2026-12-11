//! 試験の入口。環境変数 SASHITE_TEST_PORT があるときだけ、127.0.0.1 のその番号で 1 行ずつの JSON の命令を受ける。
//! ふだん (変数なし) は開かない。利用者のマウスとキーを使わずに、指す・囲む・なぞるを試すため。
use crate::recorder::Cmd;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::mpsc::{channel, Sender};
use std::time::Duration;

pub fn maybe_start(tx: Sender<Cmd>) {
    let Ok(port) = std::env::var("SASHITE_TEST_PORT") else { return };
    let Ok(port) = port.parse::<u16>() else { return };
    std::thread::spawn(move || {
        let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) else { return };
        for stream in listener.incoming().flatten() {
            let mut writer = match stream.try_clone() {
                Ok(w) => w,
                Err(_) => continue,
            };
            for line in BufReader::new(stream).lines().map_while(Result::ok) {
                let answer = match serde_json::from_str::<Value>(&line) {
                    Ok(cmd) => {
                        let (reply_tx, reply_rx) = channel();
                        if tx.send(Cmd::Test(cmd, reply_tx)).is_err() {
                            return;
                        }
                        reply_rx.recv_timeout(Duration::from_secs(90)).unwrap_or(json!({"ok": false, "error": "答えがありません"}))
                    }
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                };
                if writeln!(writer, "{answer}").is_err() {
                    break;
                }
            }
        }
    });
}
