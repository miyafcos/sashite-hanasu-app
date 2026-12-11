//! 画面の文字の読み取り (Windows.Media.Ocr)。段 0 の結果で、3 倍に拡大してから読む。
use crate::capture::Image;
use windows::core::HSTRING;
use windows::Globalization::Language;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
use windows::Media::Ocr::OcrEngine;
use windows::Security::Cryptography::CryptographicBuffer;

#[derive(Clone, Debug)]
pub struct Word {
    pub text: String,
    /// 元の画像の px (左・上・幅・高さ)。
    pub rect: [f32; 4],
}

#[derive(Clone, Debug)]
pub struct Line {
    pub text: String,
    pub rect: [f32; 4],
    pub words: Vec<Word>,
}

pub const SCALE: f32 = 3.0;

fn engine() -> windows::core::Result<OcrEngine> {
    let ja = Language::CreateLanguage(&HSTRING::from("ja"))?;
    OcrEngine::TryCreateFromLanguage(&ja).or_else(|_| OcrEngine::TryCreateFromUserProfileLanguages())
}

/// 日本語の字のあいだの空白を詰め、英数字の語のあいだだけ空白を残す。
pub fn join(words: &[String]) -> String {
    let mut out = String::new();
    for word in words {
        let latin = |c: Option<char>| c.map(|c| c.is_ascii_alphanumeric()).unwrap_or(false);
        if latin(out.chars().last()) && latin(word.chars().next()) {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

/// image の (x, y, w, h) を読み、元の image の座標で返す。
pub fn read(image: &Image, x: i32, y: i32, w: i32, h: i32) -> Result<Vec<Line>, String> {
    let part = image.crop(x, y, w, h);
    if part.width < 4 || part.height < 4 {
        return Ok(vec![]);
    }
    let run = || -> windows::core::Result<Vec<Line>> {
        let max = OcrEngine::MaxImageDimension()? as f32;
        let scale = SCALE.min(max / part.width.max(part.height) as f32).max(1.0);
        let big = if scale > 1.01 { part.scale(scale) } else { part.clone() };
        let buf = CryptographicBuffer::CreateFromByteArray(&big.bgra)?;
        let sb = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(&buf, BitmapPixelFormat::Bgra8, big.width, big.height,
            BitmapAlphaMode::Premultiplied)?;
        let result = engine()?.RecognizeAsync(&sb)?.join()?;
        let (ox, oy) = (x.max(0) as f32, y.max(0) as f32);
        let mut lines = vec![];
        for line in result.Lines()? {
            let mut words = vec![];
            for word in line.Words()? {
                let r = word.BoundingRect()?;
                words.push(Word {
                    text: word.Text()?.to_string(),
                    rect: [ox + r.X / scale, oy + r.Y / scale, r.Width / scale, r.Height / scale],
                });
            }
            if words.is_empty() {
                continue;
            }
            let left = words.iter().map(|w| w.rect[0]).fold(f32::MAX, f32::min);
            let top = words.iter().map(|w| w.rect[1]).fold(f32::MAX, f32::min);
            let right = words.iter().map(|w| w.rect[0] + w.rect[2]).fold(f32::MIN, f32::max);
            let bottom = words.iter().map(|w| w.rect[1] + w.rect[3]).fold(f32::MIN, f32::max);
            let text = join(&words.iter().map(|w| w.text.clone()).collect::<Vec<_>>());
            lines.push(Line { text, rect: [left, top, right - left, bottom - top], words });
        }
        Ok(lines)
    };
    run().map_err(|e| format!("文字を読めませんでした: {}", e.message()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_japanese_without_spaces_and_latin_with_spaces() {
        let words = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(join(&words(&["2.", "原", "稿", "を"])), "2.原稿を");
        assert_eq!(join(&words(&["Save", "As", "保存"])), "Save As保存");
    }
}
