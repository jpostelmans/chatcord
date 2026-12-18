// Hardware H.264 encoding of the shared screen through Windows Media Foundation (the graphics card's own encoder: NVENC, AMF, Quick Sync).
// Frames come in as NV12 (converted from the captured picture in share.rs), go out as Annex B H.264 and are handed to a callback; the page feeds
// them into the call's WebRTC connection. A frame is encoded on every tick (the last picture again when the screen didn't change), so the
// stream has a steady frame rate. ponytail: the picture is copied to the encoder from system memory (a few ms at 720p); zero-copy from the
// capture texture needs a D3D11 device manager and is the next step if this ever shows up in a profile.
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::{Interface, Result as WinResult};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Variant::VARIANT;

pub struct Enc {
    pub w: u32,
    pub h: u32,
    pub latest: Mutex<Vec<u8>>, // newest NV12 picture, size w*h*3/2
    pub fresh: AtomicBool,
    pub force_key: AtomicBool,
    pub kbps: AtomicU32,
    pub stop: AtomicBool,
    pub name: Mutex<String>,
}

pub type Sink = Arc<dyn Fn(bool, Vec<u8>) + Send + Sync>;

// BT.709, limited range. `rgba` is already scaled to w x h (both even).
pub fn rgba_to_nv12(rgba: &[u8], w: usize, h: usize, out: &mut Vec<u8>) {
    out.resize(w * h * 3 / 2, 0);
    let (y_plane, uv) = out.split_at_mut(w * h);
    for y in 0..h {
        for x in 0..w {
            let i = (y * w + x) * 4;
            let (r, g, b) = (rgba[i] as i32, rgba[i + 1] as i32, rgba[i + 2] as i32);
            y_plane[y * w + x] = (((47 * r + 157 * g + 16 * b + 128) >> 8) + 16) as u8;
        }
    }
    for y in (0..h).step_by(2) {
        for x in (0..w).step_by(2) {
            let (mut r, mut g, mut b) = (0i32, 0i32, 0i32);
            for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                let i = ((y + dy) * w + x + dx) * 4;
                r += rgba[i] as i32; g += rgba[i + 1] as i32; b += rgba[i + 2] as i32;
            }
            let (r, g, b) = (r / 4, g / 4, b / 4);
            let o = (y / 2) * w + x;
            uv[o] = ((((-26 * r - 87 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255)) as u8;
            uv[o + 1] = ((((112 * r - 102 * g - 10 * b + 128) >> 8) + 128).clamp(0, 255)) as u8;
        }
    }
}

fn pack(a: u32, b: u32) -> u64 { ((a as u64) << 32) | b as u64 }

fn set_api(api: &ICodecAPI, key: &windows::core::GUID, v: u32) { let _ = unsafe { api.SetValue(key, &VARIANT::from(v)) }; }

// Annex B: does the buffer hold a NAL of this type?
fn has_nal(d: &[u8], t: u8) -> bool {
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && (d[i + 2] == 1 || (d[i + 2] == 0 && d[i + 3] == 1)) {
            let s = if d[i + 2] == 1 { i + 3 } else { i + 4 };
            if s < d.len() && d[s] & 0x1f == t { return true; }
            i = s;
        } else { i += 1; }
    }
    false
}

// copy of an Annex B stream without NAL types 9 (delimiter) and 12 (filler)
fn strip(d: &[u8]) -> Vec<u8> {
    let mut starts = vec![];
    let mut i = 0;
    while i + 3 < d.len() {
        if d[i] == 0 && d[i + 1] == 0 && d[i + 2] == 1 { starts.push(i); i += 3; } else { i += 1; }
    }
    let mut out = Vec::with_capacity(d.len());
    for (k, &s) in starts.iter().enumerate() {
        let mut e = starts.get(k + 1).copied().unwrap_or(d.len());
        while e > s + 3 && d[e - 1] == 0 && k + 1 < starts.len() { e -= 1; } // the 4-byte start code's leading zero belongs to the next NAL
        let t = d[s + 3] & 0x1f;
        if t == 9 || t == 12 { continue; }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&d[s + 3..e]);
    }
    out
}

pub fn start(w: u32, h: u32, fps: u32, kbps: u32, sink: Sink) -> Result<Arc<Enc>, String> {
    let enc = Arc::new(Enc { w, h, latest: Mutex::new(vec![16; (w * h * 3 / 2) as usize]), fresh: AtomicBool::new(false), force_key: AtomicBool::new(true), kbps: AtomicU32::new(kbps), stop: AtomicBool::new(false), name: Mutex::new(String::new()) });
    let (tx, rx) = std::sync::mpsc::channel::<Result<(), String>>();
    let e = enc.clone();
    std::thread::spawn(move || {
        let r = unsafe { run(&e, fps, sink, &tx) };
        if let Err(er) = r { let _ = tx.send(Err(er.to_string())); }
    });
    rx.recv_timeout(Duration::from_secs(8)).map_err(|_| "encoder did not start".to_string())??;
    Ok(enc)
}

unsafe fn run(e: &Arc<Enc>, fps: u32, sink: Sink, ready: &std::sync::mpsc::Sender<Result<(), String>>) -> WinResult<()> {
    let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    let (w, h) = (e.w, e.h);
    // the graphics card's encoder first; the software encoder that ships with Windows if there is none
    let find = |flags: MFT_ENUM_FLAG| -> WinResult<Option<IMFActivate>> {
        let info = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
        let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        MFTEnumEx(MFT_CATEGORY_VIDEO_ENCODER, flags | MFT_ENUM_FLAG_SORTANDFILTER, None, Some(&info), &mut arr, &mut n)?;
        let mut first = None;
        for i in 0..n as usize { let a = std::ptr::read(arr.add(i)); if first.is_none() { first = a; } }
        windows::Win32::System::Com::CoTaskMemFree(Some(arr as *const _));
        Ok(first)
    };
    let (act, hw) = match find(MFT_ENUM_FLAG_HARDWARE)? { Some(a) => (a, true), None => match find(MFT_ENUM_FLAG_SYNCMFT)? { Some(a) => (a, false), None => return Err(windows::core::Error::from_hresult(windows::core::HRESULT(-1))) } };
    let mut nm = [0u16; 128]; let mut len = 0u32;
    if act.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut nm, Some(&mut len)).is_ok() { *e.name.lock().unwrap() = format!("{}{}", String::from_utf16_lossy(&nm[..len as usize]), if hw { "" } else { " (software)" }); }
    let mft: IMFTransform = act.ActivateObject()?;
    if hw { if let Ok(a) = mft.GetAttributes() { let _ = a.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1); } }

    let out = MFCreateMediaType()?;
    out.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    out.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)?;
    out.SetUINT32(&MF_MT_AVG_BITRATE, e.kbps.load(Ordering::Relaxed) * 1000)?;
    out.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
    out.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
    out.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    out.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    out.SetUINT32(&MF_MT_MPEG2_PROFILE, 66)?; // Baseline: no B-frames, no reordering; what browsers expect from a live call
    mft.SetOutputType(0, &out, 0)?;
    let inp = MFCreateMediaType()?;
    inp.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
    inp.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
    inp.SetUINT64(&MF_MT_FRAME_SIZE, pack(w, h))?;
    inp.SetUINT64(&MF_MT_FRAME_RATE, pack(fps, 1))?;
    inp.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack(1, 1))?;
    inp.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
    mft.SetInputType(0, &inp, 0)?;

    let api: Option<ICodecAPI> = mft.cast().ok();
    if let Some(api) = &api {
        set_api(api, &CODECAPI_AVLowLatencyMode, 1);
        set_api(api, &CODECAPI_AVEncCommonRateControlMode, 2); // peak-constrained VBR: near the target, but no filler padding like CBR (the AMD encoder padded keyframes with 8 KB of nothing)
        set_api(api, &CODECAPI_AVEncCommonMaxBitRate, e.kbps.load(Ordering::Relaxed) * 1300);
        set_api(api, &CODECAPI_AVEncCommonMeanBitRate, e.kbps.load(Ordering::Relaxed) * 1000);
        set_api(api, &CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        set_api(api, &CODECAPI_AVEncMPVGOPSize, fps * 4);
    }
    // SPS/PPS from the output type, for keyframes that come without them
    let mut seq: Vec<u8> = vec![];
    if let Ok(t) = mft.GetOutputCurrentType(0) {
        let mut n = 0u32;
        if t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER).map(|s| { n = s; true }).unwrap_or(false) && n > 0 {
            seq = vec![0u8; n as usize];
            let _ = t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut seq, None);
        }
    }
    let gen: Option<IMFMediaEventGenerator> = if hw { mft.cast().ok() } else { None };
    let info = mft.GetOutputStreamInfo(0)?;
    let provides = info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 != 0;
    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
    mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
    let _ = ready.send(Ok(()));

    let step = Duration::from_micros(1_000_000 / fps.max(1) as u64);
    let mut next = Instant::now();
    let mut n: i64 = 0;
    let mut last_kbps = e.kbps.load(Ordering::Relaxed);
    let nv12_len = (w * h * 3 / 2) as usize;

    let mut feed = |n: i64| -> WinResult<()> {
        let frame = e.latest.lock().unwrap().clone();
        let buf = MFCreateMemoryBuffer(nv12_len as u32)?;
        let mut p = std::ptr::null_mut();
        buf.Lock(&mut p, None, None)?;
        std::ptr::copy_nonoverlapping(frame.as_ptr(), p, nv12_len);
        buf.Unlock()?;
        buf.SetCurrentLength(nv12_len as u32)?;
        let s = MFCreateSample()?;
        s.AddBuffer(&buf)?;
        s.SetSampleTime(n * 10_000_000 / fps as i64)?;
        s.SetSampleDuration(10_000_000 / fps as i64)?;
        if e.force_key.swap(false, Ordering::Relaxed) { if let Some(api) = &api { set_api(api, &CODECAPI_AVEncVideoForceKeyFrame, 1); } }
        let k = e.kbps.load(Ordering::Relaxed);
        if k != last_kbps { last_kbps = k; if let Some(api) = &api { set_api(api, &CODECAPI_AVEncCommonMeanBitRate, k * 1000); set_api(api, &CODECAPI_AVEncCommonMaxBitRate, k * 1300); } }
        mft.ProcessInput(0, &s, 0)
    };
    let drain = || -> WinResult<()> {
        loop {
            let mut ob = [MFT_OUTPUT_DATA_BUFFER { dwStreamID: 0, pSample: ManuallyDrop::new(None), dwStatus: 0, pEvents: ManuallyDrop::new(None) }];
            if !provides {
                let s = MFCreateSample()?; let b = MFCreateMemoryBuffer(info.cbSize.max(1 << 20))?; s.AddBuffer(&b)?;
                ob[0].pSample = ManuallyDrop::new(Some(s));
            }
            let mut status = 0u32;
            match mft.ProcessOutput(0, &mut ob, &mut status) {
                Ok(()) => {}
                Err(er) if er.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(er) => return Err(er),
            }
            let sample = ManuallyDrop::take(&mut ob[0].pSample);
            let _ = ManuallyDrop::take(&mut ob[0].pEvents);
            let Some(sample) = sample else { return Ok(()) };
            let b = sample.ConvertToContiguousBuffer()?;
            let (mut p, mut len) = (std::ptr::null_mut(), 0u32);
            b.Lock(&mut p, None, Some(&mut len))?;
            let mut data = std::slice::from_raw_parts(p, len as usize).to_vec();
            b.Unlock()?;
            data = strip(&data); // access-unit delimiters and filler NALs are not needed on the wire
            let key = has_nal(&data, 5);
            if key && !has_nal(&data, 7) && !seq.is_empty() { let mut v = seq.clone(); v.extend_from_slice(&data); data = v; }
            sink(key, data);
            if gen.is_some() { return Ok(()); } // async: one output per HaveOutput event
        }
    };

    while !e.stop.load(Ordering::Relaxed) {
        if let Some(g) = &gen {
            // asynchronous (hardware) encoder: it tells us when it wants input and when output is ready
            let ev = g.GetEvent(MF_EVENT_FLAG_NO_WAIT);
            match ev {
                Ok(ev) => match MF_EVENT_TYPE(ev.GetType()? as i32) {
                    METransformNeedInput => {
                        let now = Instant::now();
                        if next > now { std::thread::sleep(next - now); }
                        next += step; if next < Instant::now() { next = Instant::now(); }
                        feed(n)?; n += 1;
                    }
                    METransformHaveOutput => drain()?,
                    _ => {}
                },
                Err(_) => std::thread::sleep(Duration::from_millis(1)),
            }
        } else {
            let now = Instant::now();
            if next > now { std::thread::sleep(next - now); }
            next += step; if next < Instant::now() { next = Instant::now(); }
            feed(n)?; n += 1;
            drain()?;
        }
    }
    let _ = mft.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
    let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
    let _ = MFShutdown();
    Ok(())
}
