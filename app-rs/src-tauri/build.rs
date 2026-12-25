fn main() {
    // 여기 적은 기능은 capabilities에서 허락한 창만 부를 수 있다
    let app = tauri_build::AppManifest::new().commands(&["open_server", "open_share", "share_status", "share_listen", "share_connect", "share_allow", "share_stop"]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(app)).expect("앱 설정을 확인하세요");
}
