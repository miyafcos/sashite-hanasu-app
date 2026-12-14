//! 試験口からだけ指定できる計数と故障の再現。通常の録音には値を送らない。
use super::Key;
#[cfg(debug_assertions)]
use super::{State, Target};
#[cfg(debug_assertions)]
use std::collections::HashMap;

#[derive(Default)]
pub(super) struct Meters {
    pub bounds: u64,
    pub scroll: u64,
    pub same: u64,
    pub samples: u64,
    pub differences: u64,
    #[cfg(debug_assertions)]
    pub testing: bool,
    #[cfg(debug_assertions)]
    pub tiles: HashMap<(isize, i32, i32), super::motion::Summary>,
    #[cfg(debug_assertions)]
    timeout: Option<(Key, String, u32)>,
    #[cfg(debug_assertions)]
    hits: u32,
    #[cfg(debug_assertions)]
    pause: bool,
    #[cfg(debug_assertions)]
    max_lag_ms: u128,
}

impl Meters {
    pub fn new() -> Self {
        Self {
            #[cfg(debug_assertions)]
            testing: std::env::var_os("SASHITE_TEST_PORT").is_some(),
            ..Default::default()
        }
    }

    pub fn check(&mut self, key: Key, site: &str) -> windows::core::Result<()> {
        #[cfg(debug_assertions)]
        if let Some((n, which, count)) = &mut self.timeout {
            if *n == key && which == site && *count != 0 {
                *count -= 1;
                self.hits += 1;
                return Err(windows::core::Error::from_hresult(windows::core::HRESULT(0x80131505u32 as i32)));
            }
        }
        let _ = (key, site);
        Ok(())
    }

    #[cfg(debug_assertions)]
    pub fn delay(&mut self, s: &super::Seed) {
        if self.testing && matches!(s.key, Key::Mark(_)) {
            if std::mem::take(&mut self.pause) {
                std::thread::sleep(std::time::Duration::from_millis(750));
            }
            self.max_lag_ms = self.max_lag_ms.max(s.made.elapsed().as_millis());
        }
    }

    #[cfg(debug_assertions)]
    pub fn query(&mut self, cmd: &serde_json::Value, targets: &mut HashMap<Key, Target>) -> serde_json::Value {
        use serde_json::json;
        if !self.testing {
            return serde_json::Value::Null;
        }
        let x = cmd["x"].as_i64().unwrap_or_default() as i32;
        let y = cmd["y"].as_i64().unwrap_or_default() as i32;
        match cmd["op"].as_str().unwrap_or("") {
            "delay" => self.pause = true,
            "timeout" => {
                let key = Key::Mark(cmd["number"].as_u64().unwrap_or_default() as u32);
                let site = cmd["site"].as_str().unwrap_or("bounds").to_owned();
                self.timeout = Some((key, site, cmd["times"].as_u64().unwrap_or(1).min(3) as u32));
            }
            "key" => {
                let hwnd = crate::inspect::root_at(x, y).0 as isize;
                super::notify(targets, hwnd);
            }
            "tile" => {
                // 試験デスクトップの合成見本が自分で生成した48×48のみ。画像を返す口は設けない。
                let h = crate::inspect::root_at(x, y);
                let own = std::env::var("SASHITE_TEST_CANVAS").ok().and_then(|s| s.parse::<isize>().ok());
                if own != Some(h.0 as isize) || !crate::inspect::title_of(h).starts_with("Board261214 ") {
                    return json!({"ok":false,"error":"見本の窓を確認できません"});
                }
                let pixels = cmd["rgba"]
                    .as_array()
                    .filter(|v| v.len() == 48 * 48 * 4)
                    .and_then(|v| v.iter().map(|x| u8::try_from(x.as_u64()?).ok()).collect::<Option<Vec<_>>>());
                let Some(blocks) = pixels.and_then(|p| super::motion::Summary::of(&p)) else {
                    return json!({"ok":false,"error":"小領域の長さが違います"});
                };
                self.tiles.insert((h.0 as isize, x, y), blocks);
            }
            _ => {}
        }
        let marks: Vec<_> = targets
            .iter()
            .filter_map(|(&key, t)| {
                let Key::Mark(n) = key else { return None };
                Some(json!({"n":n,"anchor":t.anchor.is_some(),"scroll":t.scroll.is_some(),
                 "hidden":t.state==State::Hidden,"hwnd":t.seed.window.hwnd,"failures":t.failures}))
            })
            .collect();
        json!({"marks":marks,"bounds":self.bounds,"scroll":self.scroll,"same":self.same,"faults":self.hits,
            "max_lag_ms":self.max_lag_ms,"samples":self.samples,"differences":self.differences})
    }
}
