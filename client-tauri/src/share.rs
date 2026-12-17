// Our own screen/window picker backend: lists what can be shared (with thumbnails) and captures the chosen one
// with Windows Graphics Capture. Frames are JPEG-encoded and served to the page on ccshare://, which draws them
// onto a canvas and shares that. ponytail: video only, polled one JPEG at a time; WebRTC-in-Rust only if this is too slow.
use base64::Engine;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, GetWindowThreadProcessId};
use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::*;
use windows_capture::window::Window;

type Err = Box<dyn std::error::Error + Send + Sync>;

#[derive(Default)]
pub struct Shared { pub jpeg: Mutex<Vec<u8>>, pub seq: AtomicU64, pub closed: AtomicBool }
struct Grab { sh: Arc<Shared>, width: u32, every: Duration, last: Instant, raw: Vec<u8>, small: Vec<u8>, out: Vec<u8> }
static CUR: Mutex<Option<(Arc<Shared>, CaptureControl<Grab, Err>)>> = Mutex::new(None);

pub fn current() -> Option<Arc<Shared>> { CUR.lock().unwrap().as_ref().map(|c| c.0.clone()) }

// average 2x2 taps per output pixel: keeps text readable when scaling a 4K screen down to 720p
fn scale(src: &[u8], w: u32, h: u32, dw: u32, dh: u32, dst: &mut Vec<u8>) {
    dst.resize((dw * dh * 4) as usize, 0);
    // source column / row of each tap, worked out once per frame (it was per pixel: the slowest part of the capture)
    let xs: Vec<[usize; 2]> = (0..dw).map(|x| [0.25f32, 0.75].map(|o| ((((x as f32 + o) * w as f32 / dw as f32) as u32).min(w - 1) * 4) as usize)).collect();
    for y in 0..dh {
        let rows = [0.25f32, 0.75].map(|o| ((((y as f32 + o) * h as f32 / dh as f32) as u32).min(h - 1) * w * 4) as usize);
        let line = &mut dst[(y * dw * 4) as usize..((y + 1) * dw * 4) as usize];
        for (x, o) in line.chunks_exact_mut(4).enumerate() {
            let mut acc = [0u32; 3];
            for r in rows { for cx in xs[x] { let i = r + cx; acc[0] += src[i] as u32; acc[1] += src[i + 1] as u32; acc[2] += src[i + 2] as u32; } }
            o[0] = (acc[0] / 4) as u8; o[1] = (acc[1] / 4) as u8; o[2] = (acc[2] / 4) as u8; o[3] = 255;
        }
    }
}

fn jpeg(rgba: &[u8], w: u32, h: u32, q: u8, out: &mut Vec<u8>) {
    out.clear();
    let _ = jpeg_encoder::Encoder::new(&mut *out, q).encode(rgba, w as u16, h as u16, jpeg_encoder::ColorType::Rgba);
}

impl GraphicsCaptureApiHandler for Grab {
    type Flags = (Arc<Shared>, u32, u32);
    type Error = Err;
    fn new(ctx: Context<Self::Flags>) -> Result<Self, Err> {
        let (sh, width, fps) = ctx.flags;
        Ok(Grab { sh, width, every: Duration::from_millis(1000 / fps.clamp(1, 60) as u64), last: Instant::now() - Duration::from_secs(1), raw: vec![], small: vec![], out: vec![] })
    }
    fn on_frame_arrived(&mut self, frame: &mut Frame, _c: InternalCaptureControl) -> Result<(), Err> {
        if self.last.elapsed() < self.every.mul_f32(0.7) { return Ok(()); } // not the full interval: a 60 fps source with a 30 fps target must take every 2nd frame even when one arrives a hair early, otherwise the pace turns uneven (33 / 50 ms)
        self.last = Instant::now();
        let fb = frame.buffer()?;
        let (w, h) = (fb.width(), fb.height());
        if w < 2 || h < 2 { return Ok(()); }
        let raw = fb.as_nopadding_buffer(&mut self.raw);
        let (dw, dh) = if w > self.width { (self.width & !1, ((h as u64 * self.width as u64 / w as u64) as u32) & !1) } else { (w & !1, h & !1) };
        if (dw, dh) == (w, h) { jpeg(raw, w, h, 82, &mut self.out) } else { scale(raw, w, h, dw.max(2), dh.max(2), &mut self.small); jpeg(&self.small, dw.max(2), dh.max(2), 82, &mut self.out) }
        std::mem::swap(&mut *self.sh.jpeg.lock().unwrap(), &mut self.out);
        self.sh.seq.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn on_closed(&mut self) -> Result<(), Err> { self.sh.closed.store(true, Ordering::Relaxed); Ok(()) }
}

#[derive(Serialize)]
pub struct Src { id: String, kind: &'static str, title: String, thumb: String }

unsafe fn grab_dc(w: i32, h: i32, draw: impl FnOnce(HDC) -> bool) -> Option<(Vec<u8>, u32, u32)> {
    if w <= 0 || h <= 0 { return None; }
    let sdc = GetDC(None);
    let mdc = CreateCompatibleDC(Some(sdc));
    let bmp = CreateCompatibleBitmap(sdc, w, h);
    let old = SelectObject(mdc, bmp.into());
    let ok = draw(mdc);
    let mut bi = BITMAPINFO::default();
    bi.bmiHeader = BITMAPINFOHEADER { biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32, biWidth: w, biHeight: -h, biPlanes: 1, biBitCount: 32, biCompression: BI_RGB.0, ..Default::default() };
    let mut px = vec![0u8; (w * h * 4) as usize];
    let lines = GetDIBits(mdc, bmp, 0, h as u32, Some(px.as_mut_ptr().cast()), &mut bi, DIB_RGB_COLORS);
    SelectObject(mdc, old);
    let _ = DeleteObject(bmp.into()); let _ = DeleteDC(mdc); ReleaseDC(None, sdc);
    if !ok || lines == 0 { return None; }
    for p in px.chunks_exact_mut(4) { p.swap(0, 2); p[3] = 255; } // BGRA -> RGBA
    Some((px, w as u32, h as u32))
}

fn thumb(px: Option<(Vec<u8>, u32, u32)>) -> String {
    let Some((px, w, h)) = px else { return String::new() };
    let (dw, dh) = (320u32, ((h as u64 * 320 / w as u64) as u32).clamp(2, 400) & !1);
    let (mut small, mut out) = (vec![], vec![]);
    scale(&px, w, h, dw, dh, &mut small); jpeg(&small, dw, dh, 70, &mut out);
    format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(out))
}

#[tauri::command]
pub fn share_sources() -> Vec<Src> {
    let mut v = vec![];
    for (i, m) in Monitor::enumerate().unwrap_or_default().into_iter().enumerate() {
        let hm = m.as_raw_hmonitor();
        let mut mi = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let px = unsafe { if GetMonitorInfoW(HMONITOR(hm), &mut mi).as_bool() {
            let r = mi.rcMonitor; grab_dc(r.right - r.left, r.bottom - r.top, |dc| { let s = GetDC(None); let ok = BitBlt(dc, 0, 0, r.right - r.left, r.bottom - r.top, Some(s), r.left, r.top, SRCCOPY).is_ok(); ReleaseDC(None, s); ok })
        } else { None } };
        v.push(Src { id: format!("m:{}", hm as usize), kind: "screen", title: format!("Screen {}", i + 1), thumb: thumb(px) });
    }
    for w in Window::enumerate().unwrap_or_default() {
        let Ok(title) = w.title() else { continue };
        if title.trim().is_empty() { continue }
        let h = HWND(w.as_raw_hwnd());
        let mut cloaked = 0u32; // hidden UWP / other-desktop windows still report as visible
        if unsafe { DwmGetWindowAttribute(h, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4) }.is_ok() && cloaked != 0 { continue }
        let mut r = RECT::default();
        if unsafe { GetWindowRect(h, &mut r) }.is_err() || r.right - r.left < 50 || r.bottom - r.top < 50 { continue } // minimised / tiny helper windows
        let px = unsafe { grab_dc(r.right - r.left, r.bottom - r.top, |dc| PrintWindow(h, dc, PRINT_WINDOW_FLAGS(2)).as_bool()) }; // 2 = render the full content, also for GPU-drawn apps
        if px.is_none() { continue } // nothing to show (e.g. an elevated window we may not capture)
        v.push(Src { id: format!("w:{}", w.as_raw_hwnd() as usize), kind: "window", title, thumb: thumb(px) });
    }
    v
}

#[tauri::command]
pub fn share_stop() { crate::audio::stop(); if let Some((_, c)) = CUR.lock().unwrap().take() { let _ = c.stop(); } }

#[tauri::command]
pub fn share_start(id: String, width: u32, fps: u32) -> Result<(), String> {
    share_stop();
    let sh = Arc::new(Shared::default());
    let n: usize = id.get(2..).and_then(|s| s.parse().ok()).ok_or("bad source")?;
    let (w, f) = (width.clamp(320, 1920), fps.clamp(1, 60));
    // no yellow capture border where Windows allows it; if the system refuses, fall back to the default
    macro_rules! go { ($item:expr, $b:expr) => {
        Grab::start_free_threaded(Settings::new($item, CursorCaptureSettings::Default, $b, SecondaryWindowSettings::Default,
            MinimumUpdateIntervalSettings::Default, DirtyRegionSettings::Default, ColorFormat::Rgba8, (sh.clone(), w, f)))
    }; }
    let ctl = if id.starts_with("m:") {
        go!(Monitor::from_raw_hmonitor(n as *mut _), DrawBorderSettings::WithoutBorder).or_else(|_| go!(Monitor::from_raw_hmonitor(n as *mut _), DrawBorderSettings::Default))
    } else {
        go!(Window::from_raw_hwnd(n as *mut _), DrawBorderSettings::WithoutBorder).or_else(|_| go!(Window::from_raw_hwnd(n as *mut _), DrawBorderSettings::Default))
    }.map_err(|e| e.to_string())?;
    *CUR.lock().unwrap() = Some((sh, ctl));
    if id.starts_with("w:") { let mut pid = 0u32; unsafe { GetWindowThreadProcessId(HWND(n as *mut _), Some(&mut pid)); } crate::audio::start(pid, true) } else { crate::audio::start(std::process::id(), false) }
    Ok(())
}

// headless check for development: CHATCORD_SELFTEST=<log file> lists sources, captures screen 1 for 3 s, writes a report, exits
pub fn selftest(log: &str) {
    let t = Instant::now(); let src = share_sources();
    let mut rep = format!("sources: {} in {:?}\n", src.len(), t.elapsed());
    { let (w, h) = (2560u32, 1440u32); let px: Vec<u8> = (0..w * h * 4).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect(); let (mut sm, mut out) = (vec![], vec![]);
      let t = Instant::now(); for _ in 0..10 { scale(&px, w, h, 1280, 720, &mut sm); jpeg(&sm, 1280, 720, 82, &mut out); } rep += &format!("scale+jpeg 1440p->720p: {:?} per frame\n", t.elapsed() / 10); }
    for s in &src { rep += &format!("  {} {} thumb={}B\n", s.kind, s.title, s.thumb.len()); }
    if let Some(m) = src.iter().find(|s| s.kind == "screen") {
        match share_start(m.id.clone(), 1280, 30) {
            Ok(()) => { std::thread::sleep(Duration::from_secs(3)); let sh = current().unwrap();
                rep += &format!("frames in 3s: {}  last jpeg: {}B\n", sh.seq.load(Ordering::Relaxed), sh.jpeg.lock().unwrap().len()); let a = crate::audio::drain(); rep += &format!("audio bytes: {}  peak: {}\n", a.len(), a.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs()).max().unwrap_or(0)); share_stop(); }
            Err(e) => rep += &format!("start failed: {e}\n"),
        }
    }
    let _ = std::fs::write(log, rep);
}
