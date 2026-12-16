//! デスクトップ画面の権限とOS別のビルド設定を生成する。

/// 画面から呼ぶ記録・案件管理と集計のコマンドをTauriの権限情報に登録する。
fn main() {
    println!("cargo:rerun-if-changed=../report-ui/dist");
    println!("cargo:rerun-if-changed=icons");
    let attributes =
        tauri_build::Attributes::new().app_manifest(tauri_build::AppManifest::new().commands(&[
            "get_report_options",
            "get_report",
            "get_report_day",
            "get_report_details",
            "save_csv",
            "get_application_settings",
            "save_application_settings",
            "get_login_startup",
            "set_login_startup",
            "get_recording_status",
            "get_recording_generation",
            "get_recording_setup",
            "open_macos_setup",
            "register_chrome_host",
            "start_terminal_recorder",
            "stop_terminal_recorder",
            "request_terminal_automation",
            "get_setup_state",
            "complete_setup",
            "get_history",
            "get_unassigned_history",
            "check_manual_recording_order",
            "save_recording",
            "change_recording_status",
            "assign_unassigned_recordings",
            "get_recording_revisions",
            "get_catalog",
            "save_project",
            "save_target_rule",
            "remove_target_rule",
        ]));
    if tauri_build::try_build(attributes).is_err() {
        panic!("TimeInlayのビルド設定を生成できませんでした。");
    }
}
