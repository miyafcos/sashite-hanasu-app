//! 画面の写真。板 (印を描く透明な窓) は写真から外してあるので、写るのは画面そのもの。
//! 印 (赤い枠・線・番号) は写真の上にここで描く。
use std::ffi::c_void;
use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapEncoder, BitmapPixelFormat, SoftwareBitmap};
use windows::Security::Cryptography::CryptographicBuffer;
use windows::Storage::Streams::{DataReader, InMemoryRandomAccessStream};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, CAPTUREBLT, DIB_RGB_COLORS, SRCCOPY,
};

/// BGRA の画像 (上から下へ)。
#[derive(Clone)]
pub struct Image {
    pub width: i32,
    pub height: i32,
    pub bgra: Vec<u8>,
}

pub fn capture(x: i32, y: i32, w: i32, h: i32) -> Result<Image, String> {
    capture_then(x, y, w, h, || {})
}

/// 写す。画面の中身が決まった (BitBlt を終えた) ところで blitted を呼ぶ (そのあとの色の取り出しは待たなくてよい)。
pub fn capture_then(x: i32, y: i32, w: i32, h: i32, blitted: impl FnOnce()) -> Result<Image, String> {
    if w <= 0 || h <= 0 {
        blitted();
        return Err("写す範囲がありません".into());
    }
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let copy = || BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY | CAPTUREBLT);
        #[cfg(debug_assertions)]
        let ok = crate::testport::draw_fixture(mem, x, y).unwrap_or_else(copy);
        #[cfg(not(debug_assertions))]
        let ok = copy();
        blitted();
        let mut info = BITMAPINFO::default();
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        };
        let mut px = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mem, bmp, 0, h as u32, Some(px.as_mut_ptr() as *mut c_void), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        ok.map_err(|e| format!("画面を写せませんでした: {}", e.message()))?;
        if lines == 0 {
            return Err("画面を写せませんでした".into());
        }
        for a in px.chunks_mut(4) {
            a[3] = 255;
        }
        Ok(Image { width: w, height: h, bgra: px })
    }
}

impl Image {
    pub fn crop(&self, x: i32, y: i32, w: i32, h: i32) -> Image {
        let x0 = x.clamp(0, self.width);
        let y0 = y.clamp(0, self.height);
        let x1 = (x + w).clamp(0, self.width);
        let y1 = (y + h).clamp(0, self.height);
        let (cw, ch) = ((x1 - x0).max(0), (y1 - y0).max(0));
        let mut out = Vec::with_capacity((cw * ch * 4) as usize);
        for row in y0..y1 {
            let start = ((row * self.width + x0) * 4) as usize;
            out.extend_from_slice(&self.bgra[start..start + (cw * 4) as usize]);
        }
        Image { width: cw, height: ch, bgra: out }
    }

    /// 文字の読み取りのための拡大 (双一次)。
    pub fn scale(&self, factor: f32) -> Image {
        let w = ((self.width as f32) * factor).round().max(1.0) as i32;
        let h = ((self.height as f32) * factor).round().max(1.0) as i32;
        let mut out = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            let sy = ((y as f32 + 0.5) / factor - 0.5).clamp(0.0, (self.height - 1).max(0) as f32);
            let y0 = sy.floor() as i32;
            let y1 = (y0 + 1).min(self.height - 1);
            let fy = sy - y0 as f32;
            for x in 0..w {
                let sx = ((x as f32 + 0.5) / factor - 0.5).clamp(0.0, (self.width - 1).max(0) as f32);
                let x0 = sx.floor() as i32;
                let x1 = (x0 + 1).min(self.width - 1);
                let fx = sx - x0 as f32;
                for c in 0..4 {
                    let at = |xx: i32, yy: i32| self.bgra[((yy * self.width + xx) * 4 + c) as usize] as f32;
                    let top = at(x0, y0) * (1.0 - fx) + at(x1, y0) * fx;
                    let bottom = at(x0, y1) * (1.0 - fx) + at(x1, y1) * fx;
                    out[((y * w + x) * 4 + c) as usize] = (top * (1.0 - fy) + bottom * fy).round() as u8;
                }
            }
        }
        Image { width: w, height: h, bgra: out }
    }

    fn put(&mut self, x: i32, y: i32, bgr: [u8; 3]) {
        if x >= 0 && y >= 0 && x < self.width && y < self.height {
            let i = ((y * self.width + x) * 4) as usize;
            self.bgra[i..i + 3].copy_from_slice(&bgr);
        }
    }

    fn dot(&mut self, cx: i32, cy: i32, radius: i32, bgr: [u8; 3]) {
        for dy in -radius..=radius {
            for dx in -radius..=radius {
                if dx * dx + dy * dy <= radius * radius {
                    self.put(cx + dx, cy + dy, bgr);
                }
            }
        }
    }

    pub fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, thick: i32, bgr: [u8; 3]) {
        for t in 0..thick {
            for xx in x - t..x + w + t {
                self.put(xx, y - t, bgr);
                self.put(xx, y + h + t, bgr);
            }
            for yy in y - t..y + h + t {
                self.put(x - t, yy, bgr);
                self.put(x + w + t, yy, bgr);
            }
        }
    }

    pub fn polyline(&mut self, points: &[(i32, i32)], radius: i32, bgr: [u8; 3]) {
        for pair in points.windows(2) {
            let ((x0, y0), (x1, y1)) = (pair[0], pair[1]);
            let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
            for s in 0..=steps {
                let x = x0 + (x1 - x0) * s / steps;
                let y = y0 + (y1 - y0) * s / steps;
                self.dot(x, y, radius, bgr);
            }
        }
        if points.len() == 1 {
            self.dot(points[0].0, points[0].1, radius, bgr);
        }
    }

    /// 番号の札 (赤い丸に白い数字)。
    pub fn badge(&mut self, cx: i32, cy: i32, number: u32) {
        let digits: Vec<u32> = number.to_string().chars().filter_map(|c| c.to_digit(10)).collect();
        let cell = 3; // 1 点を 3px 四方で描く
        let width = digits.len() as i32 * 4 * cell - cell;
        let radius = (width / 2 + 7).max(13);
        self.dot(cx, cy, radius, [40, 40, 220]);
        let mut x = cx - width / 2;
        let y = cy - 5 * cell / 2;
        for d in digits {
            for (row, bits) in FONT[d as usize].iter().enumerate() {
                for col in 0..3 {
                    if bits >> (2 - col) & 1 == 1 {
                        for dy in 0..cell {
                            for dx in 0..cell {
                                self.put(x + col * cell + dx, y + row as i32 * cell + dy, [255, 255, 255]);
                            }
                        }
                    }
                }
            }
            x += 4 * cell;
        }
    }

    pub fn png(&self) -> Result<Vec<u8>, String> {
        let run = || -> windows::core::Result<Vec<u8>> {
            let buf = CryptographicBuffer::CreateFromByteArray(&self.bgra)?;
            let sb = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
                &buf, BitmapPixelFormat::Bgra8, self.width, self.height, BitmapAlphaMode::Ignore)?;
            let stream = InMemoryRandomAccessStream::new()?;
            let enc = BitmapEncoder::CreateAsync(BitmapEncoder::PngEncoderId()?, &stream)?.join()?;
            enc.SetSoftwareBitmap(&sb)?;
            enc.FlushAsync()?.join()?;
            let size = stream.Size()? as u32;
            let reader = DataReader::CreateDataReader(&stream.GetInputStreamAt(0)?)?;
            reader.LoadAsync(size)?.join()?;
            let mut bytes = vec![0u8; size as usize];
            reader.ReadBytes(&mut bytes)?;
            Ok(bytes)
        };
        run().map_err(|e| format!("写真を PNG にできませんでした: {}", e.message()))
    }
}

/// 3×5 の数字 (上の行から。各行の下 3 ビットが左から右)。
const FONT: [[u8; 5]; 10] = [
    [0b111, 0b101, 0b101, 0b101, 0b111],
    [0b010, 0b110, 0b010, 0b010, 0b111],
    [0b111, 0b001, 0b111, 0b100, 0b111],
    [0b111, 0b001, 0b111, 0b001, 0b111],
    [0b101, 0b101, 0b111, 0b001, 0b001],
    [0b111, 0b100, 0b111, 0b001, 0b111],
    [0b111, 0b100, 0b111, 0b101, 0b111],
    [0b111, 0b001, 0b010, 0b010, 0b010],
    [0b111, 0b101, 0b111, 0b101, 0b111],
    [0b111, 0b101, 0b111, 0b001, 0b111],
];

#[cfg(test)]
mod tests {
    use super::*;

    fn blank(w: i32, h: i32) -> Image {
        Image { width: w, height: h, bgra: vec![255; (w * h * 4) as usize] }
    }

    #[test]
    fn crop_and_scale_keep_sizes_inside_the_image() {
        let img = blank(100, 50);
        let c = img.crop(90, 40, 30, 30);
        assert_eq!((c.width, c.height), (10, 10));
        let s = c.scale(3.0);
        assert_eq!((s.width, s.height), (30, 30));
    }

    #[test]
    fn marks_draw_red_pixels() {
        let mut img = blank(200, 100);
        img.rect(10, 10, 50, 30, 3, [40, 40, 220]);
        img.polyline(&[(100, 50), (180, 52)], 2, [40, 40, 220]);
        img.badge(30, 30, 12);
        let red = img.bgra.chunks(4).filter(|p| p[2] == 220 && p[0] == 40).count();
        assert!(red > 300, "{red}");
    }
}
