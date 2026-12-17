// Sound of what is being shared: Windows per-process loopback capture. A shared window gives that app's sound only; a whole screen
// gives everything except Chatcord itself (so friends never hear their own voices come back). Output is 48 kHz stereo 16-bit PCM,
// buffered here and drained by the page on ccshare://a. ponytail: Windows 10 2004+; older systems just share without sound.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use windows::core::{implement, w, Interface, Ref, Result as WinResult};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;

static BUF: Mutex<Vec<u8>> = Mutex::new(Vec::new());
static STOP: Mutex<Option<Arc<AtomicBool>>> = Mutex::new(None);

pub fn drain() -> Vec<u8> { std::mem::take(&mut *BUF.lock().unwrap()) }
pub fn stop() { if let Some(s) = STOP.lock().unwrap().take() { s.store(true, Ordering::Relaxed); } }

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct Done(Mutex<mpsc::Sender<()>>);
impl IActivateAudioInterfaceCompletionHandler_Impl for Done_Impl {
    fn ActivateCompleted(&self, _op: Ref<IActivateAudioInterfaceAsyncOperation>) -> WinResult<()> { let _ = self.0.lock().unwrap().send(()); Ok(()) }
}

#[repr(C)] struct Blob { vt: u16, r: [u16; 3], cb: u32, pad: u32, data: *mut u8 } // a PROPVARIANT of type VT_BLOB (65)

// include = only this process tree's sound, otherwise everything except this tree
pub fn start(pid: u32, include: bool) {
    stop();
    let flag = Arc::new(AtomicBool::new(false));
    *STOP.lock().unwrap() = Some(flag.clone());
    BUF.lock().unwrap().clear();
    std::thread::spawn(move || { let _ = run(pid, include, flag); });
}

fn run(pid: u32, include: bool, stop: Arc<AtomicBool>) -> WinResult<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let mut p = AUDIOCLIENT_ACTIVATION_PARAMS::default();
        p.ActivationType = AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK;
        p.Anonymous.ProcessLoopbackParams = AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
            TargetProcessId: pid,
            ProcessLoopbackMode: if include { PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE } else { PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE },
        };
        let pv = Blob { vt: 65, r: [0; 3], cb: std::mem::size_of_val(&p) as u32, pad: 0, data: (&mut p as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast() };
        let (tx, rx) = mpsc::channel();
        let h: IActivateAudioInterfaceCompletionHandler = Done(Mutex::new(tx)).into();
        let op = ActivateAudioInterfaceAsync(w!("VAD\\Process_Loopback"), &IAudioClient::IID, Some((&pv as *const Blob).cast()), &h)?;
        rx.recv_timeout(std::time::Duration::from_secs(5)).map_err(|_| windows::core::Error::from_hresult(windows::core::HRESULT(-1)))?;
        let mut hr = windows::core::HRESULT(0);
        let mut unk: Option<windows::core::IUnknown> = None;
        op.GetActivateResult(&mut hr, &mut unk)?;
        hr.ok()?;
        let client: IAudioClient = unk.ok_or_else(|| windows::core::Error::from_hresult(windows::core::HRESULT(-1)))?.cast()?;
        let fmt = WAVEFORMATEX { wFormatTag: 1, nChannels: 2, nSamplesPerSec: 48000, nAvgBytesPerSec: 192000, nBlockAlign: 4, wBitsPerSample: 16, cbSize: 0 };
        client.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 2_000_000, 0, &fmt, None)?;
        let cap: IAudioCaptureClient = client.GetService()?;
        client.Start()?;
        while !stop.load(Ordering::Relaxed) {
            std::thread::sleep(std::time::Duration::from_millis(10));
            while cap.GetNextPacketSize()? > 0 {
                let (mut data, mut n, mut fl) = (std::ptr::null_mut(), 0u32, 0u32);
                cap.GetBuffer(&mut data, &mut n, &mut fl, None, None)?;
                let len = n as usize * 4;
                let mut b = BUF.lock().unwrap();
                if fl & 2 != 0 { let l = b.len(); b.resize(l + len, 0) } else { b.extend_from_slice(std::slice::from_raw_parts(data, len)) } // 2 = silent
                if b.len() > 192000 { let cut = b.len() - 96000; b.drain(..cut); } // page not polling: keep only the last half second
                drop(b);
                cap.ReleaseBuffer(n)?;
            }
        }
        let _ = client.Stop();
    }
    Ok(())
}
