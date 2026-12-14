//! 印 1 つ分の中身 (受け手に送る point の操作と写真) を組み立てる。別のスレッドで動かす。
use crate::capture::Image;
use crate::inspect::{short, Inspector, Part, TextLine, Window};
use crate::ocr;
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Mon {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub scale: f64,
    /// 画面構成を照合するための HMONITOR。受け手には送らない。
    pub display: isize,
}

pub struct Job {
    /// 録音の回の通し番号 (前の回の遅れた結果を、次の回に混ぜないため)。
    pub gen: u64,
    pub number: u32,
    /// "point" (指すだけのクリック)・"click" (操作も)・"box"・"trace"
    pub via: &'static str,
    /// 画面の物理 px。point と click は 1 点、box は 2 点 (始めと終わり)、trace は線の点。
    pub points: Vec<(i32, i32)>,
    pub mon: Mon,
    pub image: Option<Image>,
    pub shot_problem: String,
    pub time_ms: u64,
    pub capture_ms: u64,
    pub duration_ms: u64,
    pub window: Window,
}

pub struct Done {
    pub gen: u64,
    pub number: u32,
    pub event: Value,
    pub png: Option<Vec<u8>>,
    pub shot_error: Option<String>,
    pub capture_ms: u64,
}

const RED: [u8; 3] = [40, 40, 220];
/// 写真の幅の上限。大きな画面の写真は縮めて、1 回分の写真の容量 (受け手の上限 256 MiB) に余裕を持たせる。
/// 受け手は、写真の幅と画面の幅の比で拡大の切り抜きを計算するので、縮めても位置はずれない。
const PHOTO_MAX_WIDTH: i32 = 2560;

pub fn page(window: &Window) -> Value {
    let exe = if window.exe.is_empty() { "unknown" } else { &window.exe };
    json!({"url": format!("app:{exe}"), "title": short(&window.title, 400)})
}

fn pt(size: Option<f64>) -> String {
    size.filter(|v| *v > 0.0 && *v < 1000.0).map(|v| {
        let text = format!("{v:.1}");
        format!("{}pt", text.trim_end_matches(".0"))
    }).unwrap_or_default()
}

/// 0 や負の値も書く (字下げ)。
fn pt_any(v: f64) -> String {
    let v = if v == 0.0 { 0.0 } else { v };
    let text = format!("{v:.1}");
    format!("{}pt", text.trim_end_matches(".0"))
}

fn rel(rect: [f64; 4], mon: &Mon) -> Value {
    json!([rect[0] - mon.x as f64, rect[1] - mon.y as f64, rect[2].max(0.0), rect[3].max(0.0)])
}

fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

/// 部品の情報を、受け手の決まり (Web の部品の形) に収める。
pub fn target_json(part: Option<&Part>, window: &Window, mon: &Mon, fallback_text: &str, full: bool) -> Value {
    let empty = Part::default();
    let part = part.unwrap_or(&empty);
    let line_text = part.line.as_ref().map(|l| l.text.clone()).unwrap_or_default();
    let text = [line_text.as_str(), part.value.as_str(), part.name.as_str(), fallback_text]
        .into_iter().find(|t| !t.trim().is_empty()).unwrap_or("");
    let mut path = vec![window.exe.clone()];
    path.extend(part.path.iter().cloned());
    if !part.kind.is_empty() || !part.name.is_empty() {
        path.push(if part.name.is_empty() { part.kind.clone() } else { format!("{}「{}」", part.kind, short(&part.name, 30)) });
    }
    let mut value = json!({
        "text": clip(text, 1000),
        "role": clip(&part.kind, 1000),
        "tag": clip(&part.class, 1000),
        "selector": clip(&path.join(" > "), 1000),
        "rect": rel(part.rect, mon),
        "source": "",
        "heading": "",
    });
    if full {
        let line = part.line.as_ref();
        let weight = line.and_then(|l| l.font_weight).filter(|w| *w > 0.0).map(|w| format!("{}", w.round() as i64)).unwrap_or_default();
        value["style"] = json!({"fontSize": pt(line.and_then(|l| l.font_size)), "fontWeight": weight, "color": "",
            "backgroundColor": "", "padding": "", "margin": "", "borderRadius": "", "lineHeight": ""});
        value["html"] = json!("");
        value["label"] = json!(if part.name != text { clip(&part.name, 500) } else { String::new() });
    }
    value
}

fn squash(text: &str) -> Vec<char> {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// 2 つの文の近さ (0〜1)。片方がもう片方を含むときは 1。
pub fn similar(a: &str, b: &str) -> f64 {
    let (a, b) = (squash(a), squash(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (sa, sb): (String, String) = (a.iter().collect(), b.iter().collect());
    if sa.contains(&sb) || sb.contains(&sa) {
        return 1.0;
    }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push((prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + usize::from(ca != cb)));
        }
        prev = cur;
    }
    1.0 - prev[b.len()] as f64 / a.len().max(b.len()) as f64
}

#[derive(Clone, Debug)]
pub struct RowLine {
    pub text: String,
    pub rect: [f64; 4],
    pub indent: String,
    pub font_size: String,
    pub via_uia: bool,
}

/// 文字の読み取りで行の場所を見つけ、その行を部品の情報で確かめる (合えば部品の情報の文字・大きさ・字下げを使う)。
pub fn rows(found: &[ocr::Line], ask: &mut dyn FnMut(i32, i32) -> Option<TextLine>) -> Vec<RowLine> {
    let mut out: Vec<RowLine> = vec![];
    for line in found.iter().take(80) {
        let [l, t, w, h] = line.rect;
        let probe = ask((l + 3.0_f32.min(w / 2.0)) as i32, (t + h / 2.0) as i32);
        let row = match probe {
            Some(u) if similar(&u.text, &line.text) >= 0.5 => {
                let mut indent = vec![];
                if let Some(v) = u.indent_leading.or(u.indent_first).filter(|v| v.is_finite() && v.abs() < 1000.0) {
                    indent.push(format!("字下げ {}", pt_any(v)));
                }
                indent.push("部品の情報".into());
                RowLine { text: u.text.clone(), rect: u.rect, indent: indent.join("・"), font_size: pt(u.font_size), via_uia: true }
            }
            _ => RowLine {
                text: line.text.clone(),
                rect: [l as f64, t as f64, w as f64, h as f64],
                indent: "文字の読み取り".into(),
                font_size: format!("高さ 約 {}px", h.round() as i64),
                via_uia: false,
            },
        };
        // 同じ行を 2 回数えない (部品の情報の行は、読み取りの 2 行にまたがることがある)
        if out.iter().any(|o| o.text == row.text && (o.rect[1] - row.rect[1]).abs() < 4.0) {
            continue;
        }
        out.push(row);
    }
    out
}

fn line_json(row: &RowLine, window: &Window, mon: &Mon) -> Value {
    json!({
        "text": clip(&row.text, 300),
        "rect": rel(row.rect, mon),
        "selector": clip(&format!("{} > {}", window.exe, if row.via_uia { "文字の層" } else { "画面の文字" }), 1000),
        "tag": if row.via_uia { "部品の情報" } else { "文字の読み取り" },
        "source": "",
        "indent": clip(&row.indent, 300),
        "font_size": clip(&row.font_size, 40),
    })
}

/// なぞった線の上の文字。線の x の範囲にあり、線から字の高さほどの近さにある語を、行ごとにつなぐ。
pub fn traced(found: &[ocr::Line], stroke: &[(i32, i32)]) -> Vec<String> {
    if stroke.is_empty() {
        return vec![];
    }
    let min_x = stroke.iter().map(|p| p.0).min().unwrap() as f32 - 4.0;
    let max_x = stroke.iter().map(|p| p.0).max().unwrap() as f32 + 4.0;
    let y_at = |x: f32| stroke.iter().min_by_key(|p| ((p.0 as f32 - x).abs() * 10.0) as i64).map(|p| p.1 as f32).unwrap_or(0.0);
    let mut out = vec![];
    for line in found {
        let picked: Vec<String> = line
            .words
            .iter()
            .filter(|w| {
                let cx = w.rect[0] + w.rect[2] / 2.0;
                let (top, bottom) = (w.rect[1], w.rect[1] + w.rect[3]);
                let y = y_at(cx);
                let reach = w.rect[3].max(12.0);
                cx >= min_x && cx <= max_x && y >= top - reach && y <= bottom + reach
            })
            .map(|w| w.text.clone())
            .collect();
        if !picked.is_empty() {
            out.push(clip(&ocr::join(&picked), 300));
        }
        if out.len() >= 20 {
            break;
        }
    }
    out
}

fn bounds(points: &[(i32, i32)]) -> (i32, i32, i32, i32) {
    let x0 = points.iter().map(|p| p.0).min().unwrap_or(0);
    let y0 = points.iter().map(|p| p.1).min().unwrap_or(0);
    let x1 = points.iter().map(|p| p.0).max().unwrap_or(0);
    let y1 = points.iter().map(|p| p.1).max().unwrap_or(0);
    (x0, y0, (x1 - x0).max(1), (y1 - y0).max(1))
}

fn thin(points: &[(i32, i32)], limit: usize) -> Vec<(i32, i32)> {
    if points.len() <= limit {
        return points.to_vec();
    }
    let step = points.len() as f64 / (limit - 1) as f64;
    let mut out: Vec<(i32, i32)> = (0..limit - 1).map(|i| points[(i as f64 * step) as usize]).collect();
    out.push(*points.last().unwrap());
    out
}

pub fn run(job: Job) -> Done {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let inspector = Inspector::new().ok();
    let mon = job.mon;
    let view = json!({"width": mon.w, "height": mon.h, "dpr": 1, "scroll_x": 0, "scroll_y": 0});
    let anchor = job.points[0];
    let (ax, ay) = (anchor.0 - mon.x, anchor.1 - mon.y);
    let mut event = json!({"type": "point", "time_ms": job.time_ms, "number": job.number, "page": page(&job.window),
        "point": [ax, ay], "viewport": view, "via": job.via});
    let mut photo = job.image.clone();
    let mut ask = |x: i32, y: i32| inspector.as_ref().and_then(|i| i.line_at(x, y));
    match job.via {
        "box" | "trace" => {
            let is_box = job.via == "box";
            let pts: Vec<(i32, i32)> = if is_box { job.points.clone() } else { thin(&job.points, 400) };
            let (bx, by, bw, bh) = bounds(&pts);
            // 読む範囲: 囲みはその中、なぞりは線の上下に字 1 つ半ほど広げる
            let pad = if is_box { 2 } else { 28 };
            let found = job.image.as_ref().map(|img| {
                ocr::read(img, bx - mon.x - 2, by - mon.y - pad, bw + 4, bh + 2 * pad).unwrap_or_default()
            }).unwrap_or_default();
            let local: Vec<(i32, i32)> = pts.iter().map(|p| (p.0 - mon.x, p.1 - mon.y)).collect();
            let mut found_screen = found.clone();
            for line in found_screen.iter_mut() {
                line.rect[0] += mon.x as f32;
                line.rect[1] += mon.y as f32;
                for w in line.words.iter_mut() {
                    w.rect[0] += mon.x as f32;
                    w.rect[1] += mon.y as f32;
                }
            }
            let lines: Vec<ocr::Line> = if is_box {
                found_screen.clone()
            } else {
                // なぞりでは、線にかかる行だけ
                found_screen.iter().filter(|l| {
                    let (top, bottom) = (l.rect[1] as i32 - 14, (l.rect[1] + l.rect[3]) as i32 + 14);
                    pts.iter().any(|p| p.1 >= top && p.1 <= bottom && p.0 as f32 >= l.rect[0] - 4.0 && p.0 as f32 <= l.rect[0] + l.rect[2] + 4.0)
                }).cloned().collect()
            };
            let rows = rows(&lines, &mut ask);
            let center = (bx + bw / 2, by + bh / 2);
            let part = inspector.as_ref().and_then(|i| i.part_at(center.0, center.1));
            event["target"] = target_json(part.as_ref(), &job.window, &mon, "", true);
            let mut shape = json!({"kind": if is_box { "rect" } else { "stroke" },
                "rect": [bx - mon.x, by - mon.y, bw, bh], "duration_ms": job.duration_ms,
                "lines": rows.iter().map(|r| line_json(r, &job.window, &mon)).collect::<Vec<_>>(), "items": []});
            if !is_box {
                shape["points"] = json!(local.iter().map(|p| [p.0, p.1]).collect::<Vec<_>>());
                shape["traced"] = json!(traced(&found_screen, &pts));
            }
            event["shape"] = shape;
            if let Some(img) = photo.as_mut() {
                if is_box {
                    img.rect(bx - mon.x, by - mon.y, bw, bh, 3, RED);
                    img.badge(bx - mon.x, by - mon.y, job.number);
                } else {
                    img.polyline(&local, 2, RED);
                    // 番号は線の始まりの左に出す (線の上の文字に重ねない)
                    img.badge(local[0].0 - 18, local[0].1, job.number);
                }
            }
        }
        _ => {
            let mut part = inspector.as_ref().and_then(|i| i.part_at(anchor.0, anchor.1));
            // Chromium などは最初の問い合わせで行の情報を返さないことがあるので、1 回だけ取り直す
            if let (Some(p), Some(i)) = (part.as_mut(), inspector.as_ref()) {
                if p.line.is_none() {
                    std::thread::sleep(std::time::Duration::from_millis(150));
                    p.line = i.line_at(anchor.0, anchor.1);
                }
            }
            // 部品の情報が無いアプリは、点のまわりの文字を読む
            let fallback = if part.as_ref().map(|p| p.name.is_empty() && p.line.is_none() && p.value.is_empty()).unwrap_or(true) {
                job.image.as_ref().and_then(|img| {
                    let found = ocr::read(img, ax - 300, ay - 30, 600, 60).ok()?;
                    found.iter().find(|l| {
                        let [l0, t, w, h] = l.rect;
                        (ax as f32) >= l0 - 8.0 && (ax as f32) <= l0 + w + 8.0 && (ay as f32) >= t - 8.0 && (ay as f32) <= t + h + 8.0
                    }).map(|l| l.text.clone())
                }).unwrap_or_default()
            } else {
                String::new()
            };
            event["target"] = target_json(part.as_ref(), &job.window, &mon, &fallback, true);
            if let Some(img) = photo.as_mut() {
                for r in [18, 19, 20] {
                    img.rect(ax - r, ay - r, 2 * r, 2 * r, 1, RED);
                }
                img.badge(ax + 26, ay - 26, job.number);
            }
        }
    }
    let photo = photo.map(|img| {
        if img.width > PHOTO_MAX_WIDTH {
            img.scale(PHOTO_MAX_WIDTH as f32 / img.width as f32)
        } else {
            img
        }
    });
    #[cfg(debug_assertions)]
    if let Some(img) = &photo {
        crate::testport::count_red(job.number, img);
    }
    let (png, shot_error) = match photo.map(|img| img.png()) {
        Some(Ok(bytes)) => (Some(bytes), None),
        Some(Err(e)) => (None, Some(e)),
        None => (None, Some(if job.shot_problem.is_empty() { "画面を写せませんでした".into() } else { job.shot_problem.clone() })),
    };
    Done { gen: job.gen, number: job.number, event, png, shot_error, capture_ms: job.capture_ms }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(text: &str, x: f32, y: f32, words: &[(&str, f32)]) -> ocr::Line {
        ocr::Line {
            text: text.into(),
            rect: [x, y, 200.0, 16.0],
            words: words.iter().map(|(t, wx)| ocr::Word { text: (*t).into(), rect: [*wx, y, 14.0, 16.0] }).collect(),
        }
    }

    #[test]
    fn similarity_ignores_spaces_and_counts_containment() {
        assert_eq!(similar("2. 原稿を集める", "2.原稿を集める"), 1.0);
        assert!(similar("台割を決める", "台引を決める") > 0.8);
        assert!(similar("まったく別", "校正を回す") < 0.3);
    }

    #[test]
    fn rows_use_uia_when_it_agrees_and_ocr_otherwise() {
        let found = vec![line("1.台割を決める", 270.0, 420.0, &[]), line("2.原稿を集める", 278.0, 447.0, &[])];
        let mut ask = |_x: i32, y: i32| {
            (y < 440).then(|| TextLine { text: "1. 台割を決める".into(), rect: [270.0, 420.0, 120.0, 18.0],
                font_size: Some(12.0), indent_leading: Some(0.0), ..Default::default() })
        };
        let got = rows(&found, &mut ask);
        assert_eq!(got.len(), 2);
        assert!(got[0].via_uia && got[0].font_size == "12pt" && got[0].indent == "字下げ 0pt・部品の情報", "{:?}", got[0]);
        assert!(!got[1].via_uia && got[1].indent == "文字の読み取り" && got[1].rect[0] == 278.0);
    }

    #[test]
    fn traced_picks_words_along_the_stroke() {
        let found = vec![
            line("言い回しが少し変", 100.0, 200.0, &[("言", 100.0), ("い", 114.0), ("回", 128.0), ("し", 142.0), ("が", 156.0)]),
            line("別の行", 100.0, 260.0, &[("別", 100.0), ("の", 114.0)]),
        ];
        let stroke = vec![(110, 218), (150, 219)];
        assert_eq!(traced(&found, &stroke), vec!["言い回し".to_string()]);
    }

    #[test]
    fn point_sizes_are_written_without_trailing_zero() {
        assert_eq!(pt(Some(12.0)), "12pt");
        assert_eq!(pt(Some(10.5)), "10.5pt");
        assert_eq!(pt(None), "");
        assert_eq!(pt_any(-0.0), "0pt");
        assert_eq!(pt_any(6.0), "6pt");
    }
}
