// Chatcord desktop client: a native window around the web app, with our own slim title bar (src/titlebar.js).
// ponytail: the address is hardcoded here and in capabilities/default.json; change both for another server
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod audio;
mod enc;
mod share;
mod update;
fn main() {
    if let Ok(log) = std::env::var("CHATCORD_SELFTEST") { return share::selftest(&log); }
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![share::share_sources, share::share_start, share::share_start_native, share::share_native_info, share::share_keyframe, share::share_bitrate, share::share_stop, update_restart, notify, set_badge, autostart_get, autostart_set])
        // the page polls https://ccshare.localhost/f for the newest captured frame (JPEG); x-closed means the shared window went away
        .register_uri_scheme_protocol("ccshare", |_ctx, req| {
            if req.uri().path() == "/a" { return tauri::http::Response::builder().header("Access-Control-Allow-Origin", "*").header("Cache-Control", "no-store").header("Content-Type", "application/octet-stream").status(200).body(audio::drain()).unwrap(); }
            let mut b = tauri::http::Response::builder().header("Access-Control-Allow-Origin", "*").header("Access-Control-Allow-Private-Network", "true")
                .header("Access-Control-Allow-Headers", "*").header("Access-Control-Expose-Headers", "x-seq, x-closed").header("Cache-Control", "no-store");
            let mut body = vec![];
            match share::current() {
                Some(sh) => { let seq = sh.seq.load(std::sync::atomic::Ordering::Relaxed);
                    // ?s=<last frame the page has>: nothing new yet, so send no picture (saves copying ~100 KB per poll)
                    let seen = req.uri().query().and_then(|q| q.strip_prefix("s=")).and_then(|v| v.parse::<u64>().ok()) == Some(seq);
                    if !seen { body = sh.jpeg.lock().unwrap().clone(); b = b.header("Content-Type", "image/jpeg"); }
                    b = b.header("x-seq", seq.to_string()).header("x-closed", if sh.closed.load(std::sync::atomic::Ordering::Relaxed) { "1" } else { "0" }); }
                None => { b = b.header("x-closed", "1"); }
            }
            b.status(200).body(body).unwrap()
        })
        .setup(|app| {
            let h = app.handle().clone();
            match update::find() { // a newer release exists: show the splash, install it, restart into it (like Discord); otherwise straight to the app
                Some(f) => {
                    let splash = tauri::WebviewWindowBuilder::new(app, "splash", tauri::WebviewUrl::App("splash.html".into())).title("Chatcord")
                        .inner_size(300.0, 340.0).background_color(tauri::window::Color(17, 17, 19, 255)).resizable(false).decorations(false).center().always_on_top(true).build()?;
                    std::thread::spawn(move || {
                        let sp = splash.clone();
                        if update::download(&f, move |p| { let _ = sp.eval(&format!("setP({p})")); }) { update::relaunch(); h.exit(0); }
                        else { let _ = open_main(&h); let _ = splash.close(); watch_updates(h); } // main first: closing the last window would quit the app // couldn't update: carry on with the old version, try again later
                    });
                }
                None => { open_main(&h)?; watch_updates(h); }
            }
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("failed to start Chatcord");
}

fn open_main(app: &tauri::AppHandle) -> tauri::Result<()> {
            tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(std::env::var("CHATCORD_URL").unwrap_or("https://chat.jordypostelmans.com".into()).parse().unwrap()))
                .title("Chatcord").inner_size(1280.0, 800.0).min_inner_size(600.0, 500.0)
                .use_https_scheme(true).background_color(tauri::window::Color(0, 0, 0, 255)).decorations(false).initialization_script(include_str!("titlebar.js"))
                .on_new_window(|url, _| { // links in chat (target=_blank) open in the user's own browser, never inside this window
                    if matches!(url.scheme(), "http" | "https") { let _ = std::process::Command::new("rundll32").args(["url.dll,FileProtocolHandler", url.as_str()]).spawn(); }
                    tauri::webview::NewWindowResponse::Deny
                }).build()?
                .with_webview(|wv| unsafe { // microphone/camera: the page asks first in its own dialog, so skip WebView2's native popup
                    use webview2_com::{Microsoft::Web::WebView2::Win32::*, PermissionRequestedEventHandler};
                    let mut tok = Default::default();
                    let _ = wv.controller().CoreWebView2().unwrap().add_PermissionRequested(&PermissionRequestedEventHandler::create(Box::new(|_, a| {
                        if let Some(a) = a {
                            let mut k = COREWEBVIEW2_PERMISSION_KIND::default();
                            a.PermissionKind(&mut k)?;
                            if k == COREWEBVIEW2_PERMISSION_KIND_MICROPHONE || k == COREWEBVIEW2_PERMISSION_KIND_CAMERA { a.SetState(COREWEBVIEW2_PERMISSION_STATE_ALLOW)?; }
                        }
                        Ok(())
                    })), &mut tok);
                })?;
    Ok(())
}
// While the app runs: look for a release every 30 min and install it in the background; the page shows a green arrow (titlebar.js) until you restart.
fn watch_updates(app: tauri::AppHandle) {
    use tauri::Manager;
    let every = std::env::var("CHATCORD_UPDATE_EVERY").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(1800) / 5; // seconds; the tests shorten it
    std::thread::spawn(move || {
        for tick in 0u32.. {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let ready = update::READY.load(std::sync::atomic::Ordering::Relaxed);
            if !ready && tick % every.max(1) == every.max(1) - 1 { if let Some(f) = update::find() { if update::download(&f, |_| {}) { update::READY.store(true, std::sync::atomic::Ordering::Relaxed); } } }
            if ready || update::READY.load(std::sync::atomic::Ordering::Relaxed) { if let Some(w) = app.get_webview_window("main") { let _ = w.eval("window.ccUpdate&&ccUpdate()"); } } // re-sent because a page reload forgets it
        }
    });
}
// taskbar badge: the page draws a 32x32 picture (RGBA); empty clears it
#[tauri::command]
fn set_badge(app: tauri::AppHandle, rgba: Vec<u8>) {
    use tauri::Manager;
    if let Some(w) = app.get_webview_window("main") { let _ = w.set_overlay_icon(if rgba.len() == 32 * 32 * 4 { Some(tauri::image::Image::new_owned(rgba, 32, 32)) } else { None }); }
}
// desktop notification: a Windows toast. WebView2 refuses the web Notification API here, so the page calls this. A toast needs an app id registered
// under HKCU (no installer to do it), written once. ponytail: clicking the toast does nothing; opening the chat needs a COM activator
#[tauri::command]
fn notify(title: String, body: String) {
    std::thread::spawn(move || {
        use windows::{core::HSTRING, Data::Xml::Dom::XmlDocument, UI::Notifications::*};
        let esc = |s: &str| s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;");
        let _ = std::process::Command::new("reg").args(["add", r"HKCU\Software\Classes\AppUserModelId\Chatcord", "/v", "DisplayName", "/d", "Chatcord", "/f"]).creation_flags_hidden().status();
        let r = (|| -> windows::core::Result<()> {
            unsafe { let _ = windows::Win32::System::WinRT::RoInitialize(windows::Win32::System::WinRT::RO_INIT_MULTITHREADED); }
            let x = XmlDocument::new()?;
            x.LoadXml(&HSTRING::from(format!("<toast><visual><binding template=\"ToastText02\"><text id=\"1\">{}</text><text id=\"2\">{}</text></binding></visual><audio silent=\"true\"/></toast>", esc(&title), esc(&body))))?;
            ToastNotificationManager::CreateToastNotifierWithId(&HSTRING::from("Chatcord"))?.Show(&ToastNotification::CreateToastNotification(&x)?)
        })();
        if let Err(e) = r { eprintln!("toast: {e}"); }
    });
}
// start with Windows: a value under the user's Run key (reg.exe ships with Windows; ponytail: no registry crate for one value)
const RUN: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[tauri::command]
fn autostart_get() -> bool { std::process::Command::new("reg").args(["query", RUN, "/v", "Chatcord"]).creation_flags_hidden().status().map(|s| s.success()).unwrap_or(false) }
#[tauri::command]
fn autostart_set(on: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut c = std::process::Command::new("reg");
    if on { c.args(["add", RUN, "/v", "Chatcord", "/t", "REG_SZ", "/d", &format!("\"{}\"", exe.display()), "/f"]); } else { c.args(["delete", RUN, "/v", "Chatcord", "/f"]); }
    c.creation_flags_hidden().status().map_err(|e| e.to_string()).and_then(|s| if s.success() { Ok(()) } else { Err("registry write failed".into()) })
}
trait Hidden { fn creation_flags_hidden(&mut self) -> &mut Self; }
impl Hidden for std::process::Command { fn creation_flags_hidden(&mut self) -> &mut Self { use std::os::windows::process::CommandExt; self.creation_flags(0x08000000) } } // no console flash
#[tauri::command]
fn update_restart(app: tauri::AppHandle) { update::relaunch(); app.exit(0); }
