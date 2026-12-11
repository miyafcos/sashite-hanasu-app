//! 声。既定のマイク (WASAPI) を 16kHz・1ch・16bit の WAV にして、約 1 秒ごとに渡す。
//! 試験のときは、マイクの代わりに WAV のファイルを実時間で流す (SASHITE_TEST_AUDIO)。
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_SHARED,
};
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED};

pub const RATE: u32 = 16_000;
const CHUNK: usize = RATE as usize * 2; // 1 秒

/// 長さを 0 にした WAV の頭 (受け手が止めたときに書き直す)。
pub fn wav_header() -> Vec<u8> {
    let mut h = Vec::with_capacity(44);
    h.extend_from_slice(b"RIFF");
    h.extend_from_slice(&0u32.to_le_bytes());
    h.extend_from_slice(b"WAVEfmt ");
    h.extend_from_slice(&16u32.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&1u16.to_le_bytes());
    h.extend_from_slice(&RATE.to_le_bytes());
    h.extend_from_slice(&(RATE * 2).to_le_bytes());
    h.extend_from_slice(&2u16.to_le_bytes());
    h.extend_from_slice(&16u16.to_le_bytes());
    h.extend_from_slice(b"data");
    h.extend_from_slice(&0u32.to_le_bytes());
    h
}

/// 任意の速さ・ch 数の float を 16kHz の 1ch に直す (線形補間)。
pub struct Resampler {
    from: u32,
    pos: f64,
    last: f32,
}

impl Resampler {
    pub fn new(from: u32) -> Resampler {
        Resampler { from, pos: 0.0, last: 0.0 }
    }

    pub fn push(&mut self, mono: &[f32], out: &mut Vec<u8>) {
        let step = self.from as f64 / RATE as f64;
        // pos は「前の塊の最後の標本 (last) を -1 とした」位置 (-1 以上)。
        let len = mono.len() as f64;
        while self.pos < len - 1.0 {
            let i = self.pos.floor();
            let frac = (self.pos - i) as f32;
            let a = if i < 0.0 { self.last } else { mono[i as usize] };
            let b = mono[(i + 1.0) as usize];
            let v = (a + (b - a) * frac).clamp(-1.0, 1.0);
            out.extend_from_slice(&((v * 32767.0) as i16).to_le_bytes());
            self.pos += step;
        }
        if let Some(&l) = mono.last() {
            self.last = l;
        }
        self.pos -= len;
    }
}

pub struct Recording {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Option<String>>>,
}

impl Recording {
    /// 止めて、最後の塊まで渡す。返すのは録音の問題 (あれば)。
    pub fn finish(mut self) -> Option<String> {
        self.stop.store(true, Ordering::SeqCst);
        self.thread.take().and_then(|t| t.join().unwrap_or(Some("録音が途中で止まりました".into())))
    }
}

/// on_chunk には、最初に WAV の頭を含む塊、そのあと約 1 秒ずつの塊が来る。
/// on_problem は、録音が止まったときにすぐ呼ぶ (マイクが無い・抜けた など。止めるまで待たずに知らせるため)。
pub fn start(test_file: Option<String>, mut on_chunk: impl FnMut(Vec<u8>) + Send + 'static,
    on_problem: impl FnOnce(String) + Send + 'static) -> Recording {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    let thread = std::thread::spawn(move || {
        let mut pending = wav_header();
        let mut emit = |pending: &mut Vec<u8>, force: bool| {
            if pending.len() >= CHUNK || (force && !pending.is_empty()) {
                on_chunk(std::mem::take(pending));
            }
        };
        let result = match test_file {
            Some(path) => from_file(&path, &flag, &mut pending, &mut emit),
            None => from_mic(&flag, &mut pending, &mut emit),
        };
        emit(&mut pending, true);
        if let Err(e) = &result {
            if !flag.load(Ordering::SeqCst) {
                on_problem(e.clone());
            }
        }
        result.err()
    });
    Recording { stop, thread: Some(thread) }
}

fn from_mic(stop: &AtomicBool, pending: &mut Vec<u8>, emit: &mut impl FnMut(&mut Vec<u8>, bool)) -> Result<(), String> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let result = (|| -> windows::core::Result<()> {
            let en: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let dev = en.GetDefaultAudioEndpoint(eCapture, eConsole)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None)?;
            let fmt = client.GetMixFormat()?;
            let f = *fmt;
            let (rate, channels, bits) = (f.nSamplesPerSec, f.nChannels as usize, f.wBitsPerSample);
            let (tag, extra) = (f.wFormatTag, f.cbSize);
            let kind = sample_kind(fmt as *const u8, tag, extra, bits);
            if kind == Kind::Unknown || channels == 0 {
                return Err(windows::core::Error::new(windows::core::HRESULT(0x80004005u32 as i32),
                    format!("マイクの形式 (形式 {tag}・{bits} bit・{channels} ch) には対応していません")));
            }
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, fmt, None)?;
            let cap: IAudioCaptureClient = client.GetService()?;
            client.Start()?;
            let mut resampler = Resampler::new(rate);
            let mut mono = vec![];
            while !stop.load(Ordering::SeqCst) {
                std::thread::sleep(std::time::Duration::from_millis(20));
                while cap.GetNextPacketSize()? > 0 {
                    let mut data: *mut u8 = std::ptr::null_mut();
                    let mut frames = 0u32;
                    let mut flags = 0u32;
                    cap.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
                    mono.clear();
                    let n = frames as usize;
                    if flags & 0x2 != 0 || data.is_null() {
                        mono.resize(n, 0.0); // 無音の印
                    } else {
                        let bytes = std::slice::from_raw_parts(data, n * channels * (bits as usize / 8));
                        to_mono(kind, bytes, channels, &mut mono);
                    }
                    cap.ReleaseBuffer(frames)?;
                    resampler.push(&mono, pending);
                    emit(pending, false);
                }
            }
            client.Stop()?;
            Ok(())
        })();
        CoUninitialize();
        result.map_err(|e| format!("マイクから録れませんでした: {}", e.message()))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    Float32,
    Int16,
    Int24,
    Int32,
    Unknown,
}

/// マイクの形式 (WAVEFORMATEX または WAVEFORMATEXTENSIBLE) から、標本の種類を決める。
unsafe fn sample_kind(fmt: *const u8, tag: u16, extra: u16, bits: u16) -> Kind {
    let float = match tag {
        3 => true,  // WAVE_FORMAT_IEEE_FLOAT
        1 => false, // WAVE_FORMAT_PCM
        0xFFFE if extra >= 22 => {
            // WAVEFORMATEXTENSIBLE: 18 バイトの頭・2 バイトの有効ビット・4 バイトの配置のあとに SubFormat (GUID の最初の 4 バイトで判断)
            let sub = std::ptr::read_unaligned(fmt.add(24) as *const u32);
            match sub {
                3 => true,
                1 => false,
                _ => return Kind::Unknown,
            }
        }
        _ => return Kind::Unknown,
    };
    match (float, bits) {
        (true, 32) => Kind::Float32,
        (false, 16) => Kind::Int16,
        (false, 24) => Kind::Int24,
        (false, 32) => Kind::Int32,
        _ => Kind::Unknown,
    }
}

fn to_mono(kind: Kind, bytes: &[u8], channels: usize, out: &mut Vec<f32>) {
    let width = match kind {
        Kind::Int16 => 2,
        Kind::Int24 => 3,
        _ => 4,
    };
    for frame in bytes.chunks_exact(width * channels) {
        let sum: f32 = frame
            .chunks_exact(width)
            .map(|b| match kind {
                Kind::Float32 => f32::from_le_bytes([b[0], b[1], b[2], b[3]]),
                Kind::Int16 => i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0,
                Kind::Int24 => (i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8) as f32 / 8_388_608.0,
                Kind::Int32 => i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0,
                Kind::Unknown => 0.0,
            })
            .sum();
        out.push(sum / channels as f32);
    }
}

/// 試験用: PCM 16bit の WAV を実時間で流す。
fn from_file(path: &str, stop: &AtomicBool, pending: &mut Vec<u8>, emit: &mut impl FnMut(&mut Vec<u8>, bool)) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| format!("試験の音を読めませんでした: {e}"))?;
    if bytes.len() < 44 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err("試験の音が WAV ではありません".into());
    }
    // fmt と data の塊を探す
    let (mut rate, mut channels, mut bits, mut data) = (0u32, 0usize, 0u16, &bytes[0..0]);
    let mut at = 12;
    while at + 8 <= bytes.len() {
        let id = &bytes[at..at + 4];
        let size = u32::from_le_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
        let body = &bytes[at + 8..(at + 8 + size).min(bytes.len())];
        if id == b"fmt " && body.len() >= 16 {
            channels = u16::from_le_bytes([body[2], body[3]]) as usize;
            rate = u32::from_le_bytes(body[4..8].try_into().unwrap());
            bits = u16::from_le_bytes([body[14], body[15]]);
        } else if id == b"data" {
            data = body;
        }
        at += 8 + size + (size & 1);
    }
    if bits != 16 || channels == 0 || rate == 0 {
        return Err("試験の音は 16bit の PCM にしてください".into());
    }
    let samples: Vec<f32> = data
        .chunks(2 * channels)
        .map(|c| c.chunks(2).map(|s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0).sum::<f32>() / channels as f32)
        .collect();
    let mut resampler = Resampler::new(rate);
    let per_tick = (rate / 50) as usize; // 20ms
    let started = std::time::Instant::now();
    let mut fed = 0usize;
    while !stop.load(Ordering::SeqCst) {
        let due = ((started.elapsed().as_secs_f64() * rate as f64) as usize).min(samples.len() + per_tick * 50 * 60);
        while fed < due {
            let end = (fed + per_tick).min(due);
            let slice: Vec<f32> = (fed..end).map(|i| samples.get(i).copied().unwrap_or(0.0)).collect();
            resampler.push(&slice, pending);
            emit(pending, false);
            fed = end;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resamples_48k_to_16k_across_chunks() {
        let mut r = Resampler::new(48_000);
        let mut out = vec![];
        let tone: Vec<f32> = (0..48_000).map(|i| (i as f32 / 48.0).sin() * 0.5).collect();
        for part in tone.chunks(480) {
            r.push(part, &mut out);
        }
        let n = out.len() / 2;
        assert!((15_990..=16_000).contains(&n), "{n}");
    }

    #[test]
    fn header_is_44_bytes_of_pcm16_mono() {
        let h = wav_header();
        assert_eq!(h.len(), 44);
        assert_eq!(&h[36..40], b"data");
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 16_000);
    }

    #[test]
    fn mixes_every_sample_kind_to_mono() {
        let mut out = vec![];
        to_mono(Kind::Int16, &[0x00, 0x40, 0x00, 0xC0], 2, &mut out); // +0.5 と -0.5
        assert_eq!(out, vec![0.0]);
        out.clear();
        to_mono(Kind::Int24, &[0x00, 0x00, 0x40], 1, &mut out);
        assert!((out[0] - 0.5).abs() < 1e-6, "{out:?}");
        out.clear();
        to_mono(Kind::Int32, &(-1_073_741_824i32).to_le_bytes(), 1, &mut out);
        assert!((out[0] + 0.5).abs() < 1e-6, "{out:?}");
        out.clear();
        to_mono(Kind::Float32, &0.25f32.to_le_bytes(), 1, &mut out);
        assert_eq!(out, vec![0.25]);
    }
}
