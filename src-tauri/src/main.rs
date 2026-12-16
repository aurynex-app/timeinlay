#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]

//! 記録、案件管理と集計を提供するTimeInlayのデスクトップ画面を起動する。

mod history;
mod integrations;
mod login_startup;
mod onboarding;
mod projects;
mod recording_status;
mod report;
#[cfg(any(windows, target_os = "macos"))]
mod residency;
mod settings;

use std::process::ExitCode;

/// 実行ファイル名に続く引数から、ログイン用に登録した起動を識別する。
#[cfg(any(windows, target_os = "macos"))]
fn is_login_startup(arguments: impl IntoIterator<Item = impl AsRef<std::ffi::OsStr>>) -> bool {
    arguments
        .into_iter()
        .skip(1)
        .any(|argument| argument.as_ref() == login_startup::STARTUP_ARG)
}

/// 記録・案件管理と集計に必要なコマンドを登録し、メインウィンドウを起動する。
fn main() -> ExitCode {
    let builder = tauri::Builder::default();
    #[cfg(any(windows, target_os = "macos"))]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, arguments, _| {
        if !is_login_startup(arguments) {
            residency::show_after_relaunch(app);
        }
    }));

    let builder = builder
        .manage(report::ReportState::default())
        .manage(recording_status::RecordingStatusState::default())
        .manage(integrations::TerminalRecorder::default())
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            report::get_report_options,
            report::get_report,
            report::get_report_day,
            report::get_report_details,
            report::save_csv,
            settings::get_application_settings,
            settings::save_application_settings,
            login_startup::get_login_startup,
            login_startup::set_login_startup,
            recording_status::get_recording_status,
            recording_status::get_recording_generation,
            integrations::get_recording_setup,
            integrations::open_macos_setup,
            integrations::register_chrome_host,
            integrations::start_terminal_recorder,
            integrations::stop_terminal_recorder,
            integrations::request_terminal_automation,
            onboarding::get_setup_state,
            onboarding::complete_setup,
            history::get_history,
            history::get_unassigned_history,
            history::check_manual_recording_order,
            history::save_recording,
            history::change_recording_status,
            history::assign_unassigned_recordings,
            history::get_recording_revisions,
            projects::get_catalog,
            projects::save_project,
            projects::save_target_rule,
            projects::remove_target_rule,
        ]);
    let context = tauri::generate_context!();
    #[cfg(any(windows, target_os = "macos"))]
    let (builder, context) = {
        let login_startup = is_login_startup(std::env::args_os());
        let mut context = context;
        if login_startup {
            residency::hide_window_at_startup(&mut context);
        }
        let builder = builder
            .manage(residency::Residency::default())
            .setup(move |app| {
                residency::setup(app.handle(), login_startup);
                Ok(())
            });
        (builder, context)
    };

    let Ok(app) = builder.build(context) else {
        eprintln!("TimeInlayの画面を起動できませんでした。");
        return ExitCode::FAILURE;
    };
    #[cfg(any(windows, target_os = "macos"))]
    app.run(residency::handle_event);
    #[cfg(not(any(windows, target_os = "macos")))]
    app.run(|_, _| {});
    ExitCode::SUCCESS
}
