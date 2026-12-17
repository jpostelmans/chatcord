// Self-update for the portable exe. find() reads latest.json from the newest GitHub release; download() fetches the exe (with progress), checks an ed25519
// signature against the public key baked in (updater.pub) and swaps the file in. main.rs shows the splash at start / the green arrow while running.
// ponytail: tauri's own updater wants an installer (NSIS/MSI); we ship a bare exe, so this is small and shells out to Windows' curl.exe instead of pulling an HTTP crate.
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use std::{fs, os::windows::process::CommandExt, process::Command, sync::atomic::AtomicBool, time::Duration};
const PUB: &str = include_str!("../updater.pub");
const REPO: &str = include_str!("../updater.repo");
pub static READY: AtomicBool = AtomicBool::new(false); // a newer exe is installed on disk and waits for a restart

pub struct Found { ver: String, url: String, sig: String, size: u64 }

fn curl(args: &[&str]) -> std::process::Command {
    let mut c = Command::new("curl.exe");
    c.args(["-fsSL", "--ssl-no-revoke", "--retry", "2"]).args(args).creation_flags(0x0800_0000); // no console window. ponytail: --ssl-no-revoke because schannel revocation lookups can stall for minutes on some networks; safe here, the exe is ed25519-verified anyway
    c
}
fn newer(a: &str, b: &str) -> bool { let p = |s: &str| s.split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>(); p(a) > p(b) }
fn unhex(s: &str) -> Option<Vec<u8>> { (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect() }
fn genuine(pubhex: &str, version: &str, exe: &[u8], sig_b64: &str) -> Option<()> {
    use base64::Engine;
    let key = VerifyingKey::from_bytes(&unhex(pubhex.trim())?.try_into().ok()?).ok()?;
    let sig = Signature::from_slice(&base64::engine::general_purpose::STANDARD.decode(sig_b64).ok()?).ok()?;
    key.verify(&[format!("chatcord-update\n{version}\n").as_bytes(), exe].concat(), &sig).ok()
}
fn base() -> Option<String> {
    if let Ok(u) = std::env::var("CHATCORD_UPDATE_URL") { return Some(u); } // tests point this at a local folder
    (!REPO.trim().starts_with("OWNER")).then(|| format!("https://github.com/{}/releases/latest/download", REPO.trim()))
}
/// Is there a newer release? (short timeout: this runs before the window opens)
pub fn find() -> Option<Found> {
    let exe = std::env::current_exe().ok()?;
    let _ = fs::remove_file(exe.with_extension("old")); // left over from the previous update
    let out = curl(&["--max-time", "6", &format!("{}/latest.json", base()?)]).output().ok()?;
    let j: serde_json::Value = serde_json::from_slice(&out.stdout).ok().filter(|_| out.status.success())?;
    let ver = j["version"].as_str()?;
    newer(ver, env!("CARGO_PKG_VERSION")).then(|| Found { ver: ver.into(), url: j["url"].as_str().unwrap_or("").into(), sig: j["sig"].as_str().unwrap_or("").into(), size: j["size"].as_u64().unwrap_or(0) })
}
/// Download, verify, swap in. `progress` gets 0..1 (or -1 when the size is unknown). True = the new exe is in place.
pub fn download(f: &Found, progress: impl Fn(f64)) -> bool {
    let go = || -> Option<()> {
        let exe = std::env::current_exe().ok()?;
        let (new, old) = (exe.with_extension("new"), exe.with_extension("old"));
        let _ = fs::remove_file(&new);
        let mut c = curl(&["--max-time", "900", "-o", new.to_str()?, &f.url]).spawn().ok()?;
        loop {
            if let Some(s) = c.try_wait().ok()? { if !s.success() { return None; } break; }
            progress(if f.size > 0 { (fs::metadata(&new).map_or(0, |m| m.len()) as f64 / f.size as f64).min(0.99) } else { -1.0 });
            std::thread::sleep(Duration::from_millis(100));
        }
        progress(1.0);
        genuine(PUB, &f.ver, &fs::read(&new).ok()?, &f.sig)?; // a swapped file, a hijacked account or a replayed old release all stop here
        fs::rename(&exe, &old).ok()?; // windows lets a running exe be renamed, not overwritten
        if fs::rename(&new, &exe).is_err() { let _ = fs::rename(&old, &exe); return None; }
        Some(())
    };
    let ok = go().is_some();
    if !ok { if let Ok(e) = std::env::current_exe() { let _ = fs::remove_file(e.with_extension("new")); } }
    ok
}
/// Start the (new) exe and let the caller exit.
pub fn relaunch() { if let Ok(e) = std::env::current_exe() { let _ = Command::new(e).spawn(); } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn versions() { assert!(newer("1.0.1", "1.0.0") && newer("1.10.0", "1.9.9") && newer("2.0", "1.9.9") && !newer("1.0.0", "1.0.0") && !newer("0.9", "1.0.0")); }
    #[test] fn hex() { assert_eq!(unhex("00ff10"), Some(vec![0, 255, 16])); assert_eq!(unhex("zz"), None); assert_eq!(unhex("abc"), None); }
    #[test] fn rejects_garbage() { assert!(genuine(&"00".repeat(32), "1.0.1", b"x", "AAAA").is_none()); }
}
