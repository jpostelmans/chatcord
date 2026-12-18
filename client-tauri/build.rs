fn main() {
    // app commands the remote page may call (permissions allow-share-sources etc. are generated from this list)
    tauri_build::try_build(
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&["share_sources", "share_start", "share_start_native", "share_native_info", "share_keyframe", "share_bitrate", "share_stop", "update_restart", "notify", "set_badge", "autostart_get", "autostart_set"])),
    )
    .expect("tauri build");
}
