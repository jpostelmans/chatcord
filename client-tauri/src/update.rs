// Self-update for the portable exe. At start, a background thread reads latest.json from the newest GitHub release; if it's newer it downloads the exe,
// checks an ed25519 signature against the public key baked in (updater.pub) and swaps the file; the new version runs from the next launch.
// ponytail: tauri's own updater wants an installer (NSIS/MSI); we ship a bare exe, so this is ~40 lines and shells out to Windows' curl.exe instead of pulling an HTTP crate.
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use std::{fs, os::windows::process::CommandExt, process::Command};
const PUB: &str = include_str!("../updater.pub");
const REPO: &str = include_str!("../updater.repo");

fn curl(url: &str) -> Option<Vec<u8>> {
    let o = Command::new("curl.exe").args(["-fsSL", "--max-time", "180", url]).creation_flags(0x0800_0000).output().ok()?; // no console window
    o.status.success().then_some(o.stdout)
}
fn newer(a: &str, b: &str) -> bool { let p = |s: &str| s.split('.').map(|x| x.parse::<u64>().unwrap_or(0)).collect::<Vec<_>>(); p(a) > p(b) }
fn unhex(s: &str) -> Option<Vec<u8>> { (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect() }
fn genuine(pubhex: &str, version: &str, exe: &[u8], sig_b64: &str) -> Option<()> {
    use base64::Engine;
    let key = VerifyingKey::from_bytes(&unhex(pubhex.trim())?.try_into().ok()?).ok()?;
    let sig = Signature::from_slice(&base64::engine::general_purpose::STANDARD.decode(sig_b64).ok()?).ok()?;
    key.verify(&[format!("chatcord-update\n{version}\n").as_bytes(), exe].concat(), &sig).ok()
}
pub fn run() {
    let base = std::env::var("CHATCORD_UPDATE_URL").unwrap_or_else(|_| format!("https://github.com/{}/releases/latest/download", REPO.trim()));
    if REPO.trim().starts_with("OWNER") && std::env::var("CHATCORD_UPDATE_URL").is_err() { return; } // not configured yet
    std::thread::spawn(move || { let _ = try_update(&base); });
}
fn try_update(base: &str) -> Option<()> {
    let exe = std::env::current_exe().ok()?;
    let _ = fs::remove_file(exe.with_extension("old")); // left over from the previous update
    let j: serde_json::Value = serde_json::from_slice(&curl(&format!("{base}/latest.json"))?).ok()?;
    let ver = j["version"].as_str()?;
    if !newer(ver, env!("CARGO_PKG_VERSION")) { return None; }
    let bytes = curl(j["url"].as_str()?)?;
    genuine(PUB, ver, &bytes, j["sig"].as_str()?)?; // a swapped file, a hijacked account or a replayed old release all stop here
    let (new, old) = (exe.with_extension("new"), exe.with_extension("old"));
    fs::write(&new, bytes).ok()?;
    fs::rename(&exe, &old).ok()?; // windows lets a running exe be renamed, not overwritten
    if fs::rename(&new, &exe).is_err() { let _ = fs::rename(&old, &exe); }
    Some(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn versions() { assert!(newer("1.0.1", "1.0.0") && newer("1.10.0", "1.9.9") && newer("2.0", "1.9.9") && !newer("1.0.0", "1.0.0") && !newer("0.9", "1.0.0")); }
    #[test] fn hex() { assert_eq!(unhex("00ff10"), Some(vec![0, 255, 16])); assert_eq!(unhex("zz"), None); assert_eq!(unhex("abc"), None); }
    #[test] fn rejects_garbage() { assert!(genuine(&"00".repeat(32), "1.0.1", b"x", "AAAA").is_none()); }
}
