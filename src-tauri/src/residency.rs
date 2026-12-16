//! ネイティブの常駐メニューで画面表示を管理し、明示終了では計測の停止を待つ。

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, RunEvent, WindowEvent};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use timeinlay_prototype::recording_control::DesktopRecordingConnection;

const MAIN_WINDOW: &str = "main";
const TRAY_ID: &str = "timeinlay-residency";
const SHOW_MENU_ID: &str = "open-main-window";
const QUIT_MENU_ID: &str = "quit-timeinlay";
const QUIT_ERROR: &str = "TimeInlayの終了処理を完了できませんでした。";

/// 常駐の準備、起動直後の再表示要求と、終了処理の進行状況を保持する。
#[derive(Default)]
pub(crate) struct Residency {
    tray_ready: AtomicBool,
    show_requested: AtomicBool,
    quit_pending: AtomicBool,
    exit_allowed: AtomicBool,
    recording_connection: Mutex<Option<DesktopRecordingConnection>>,
}

/// ログインから起動するときは、初めからメインウィンドウを非表示で作る。
pub(crate) fn hide_window_at_startup(context: &mut tauri::Context<tauri::Wry>) {
    if let Some(window) = context
        .config_mut()
        .app
        .windows
        .iter_mut()
        .find(|window| window.label == MAIN_WINDOW)
    {
        window.visible = false;
        window.focus = false;
    }
}

/// 常駐を準備し、ログイン起動で常駐に失敗した場合は画面を表示する。
pub(crate) fn setup(app: &AppHandle, login_startup: bool) {
    let state = app.state::<Residency>();
    make_recording_available(app);
    crate::integrations::resume_terminal_recorder(app);
    let tray = create_tray(app);
    let tray_ready = tray.is_ok();
    state.tray_ready.store(tray_ready, Ordering::Relaxed);
    crate::recording_status::start_monitoring(app, tray.ok());
    if !tray_ready {
        eprintln!(
            "TimeInlayの常駐メニューを表示できませんでした。画面を閉じるとアプリを終了します。"
        );
    }
    if (login_startup && !tray_ready) || state.show_requested.swap(false, Ordering::AcqRel) {
        show_main_window(app);
    }
}

/// 終了処理中の新しい連携起動を抑止し、本体が現在の使用権を保持しているか調べる。
pub(crate) fn accepts_recording(app: &AppHandle) -> bool {
    let state = app.state::<Residency>();
    !state.quit_pending.load(Ordering::Acquire)
        && state
            .recording_connection
            .lock()
            .is_ok_and(|connection| connection.is_some())
}

/// 本体の起動中だけ自動計測に接続を許可し、案件の保存先を作らずに確認できるようにする。
fn make_recording_available(app: &AppHandle) {
    let result = (|| {
        let path = crate::projects::catalog_path(app)?;
        crate::projects::prepare_catalog_directory(&path)?;
        let state = app.state::<Residency>();
        let mut connection = state.recording_connection.lock().map_err(|_| QUIT_ERROR)?;
        if connection.is_none() {
            *connection = Some(
                DesktopRecordingConnection::publish(&path)
                    .map_err(|_| "自動計測を受け付けるための準備ができませんでした。")?,
            );
        }
        Ok::<(), &'static str>(())
    })();
    if let Err(error) = result {
        eprintln!("{error}");
    }
}

/// 通常の再起動操作は既存の画面を開き、準備中に届いた場合は準備完了時に反映する。
pub(crate) fn show_after_relaunch(app: &AppHandle) {
    let state = app.state::<Residency>();
    state.show_requested.store(true, Ordering::Release);
    if show_main_window(app) {
        state.show_requested.store(false, Ordering::Release);
    }
}

/// アプリアイコンとネイティブメニューを登録し、状態表示用の項目を返す。
fn create_tray(app: &AppHandle) -> tauri::Result<MenuItem<tauri::Wry>> {
    let icon = app
        .default_window_icon()
        .cloned()
        .ok_or(tauri::Error::AssetNotFound("TimeInlay icon".into()))?;
    let show = MenuItem::with_id(app, SHOW_MENU_ID, "画面を開く", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, QUIT_MENU_ID, "TimeInlayを終了", true, None::<&str>)?;
    let snapshot = crate::recording_status::snapshot(app);
    let status = MenuItem::with_id(
        app,
        "recording-status",
        crate::recording_status::menu_text(&snapshot),
        false,
        None::<&str>,
    )?;
    let menu = Menu::with_items(app, &[&status, &show, &quit])?;
    TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .icon(icon)
        .tooltip("TimeInlay")
        .on_menu_event(|app, event| match event.id().as_ref() {
            SHOW_MENU_ID => {
                show_main_window(app);
            }
            QUIT_MENU_ID => request_quit(app, 0),
            _ => {}
        })
        .build(app)?;
    Ok(status)
}

/// 常駐中の画面閉鎖と、計測を停止する明示的なアプリ終了を処理する。
pub(crate) fn handle_event(app: &AppHandle, event: RunEvent) {
    let state = app.state::<Residency>();
    match event {
        RunEvent::WindowEvent {
            label,
            event: WindowEvent::CloseRequested { api, .. },
            ..
        } if label == MAIN_WINDOW && !state.exit_allowed.load(Ordering::Relaxed) => {
            // 停止に失敗したときに再表示できるよう、ウィンドウを保持する。
            api.prevent_close();
            if state.tray_ready.load(Ordering::Relaxed)
                && app
                    .get_webview_window(MAIN_WINDOW)
                    .is_some_and(|window| window.hide().is_ok())
            {
                return;
            }
            request_quit(app, 0);
        }
        RunEvent::ExitRequested { code, api, .. }
            if code != Some(tauri::RESTART_EXIT_CODE)
                && !state.exit_allowed.load(Ordering::Relaxed) =>
        {
            api.prevent_exit();
            request_quit(app, code.unwrap_or(0));
        }
        RunEvent::Exit => {
            crate::integrations::stop_terminal_supervisor(app);
            crate::recording_status::stop_monitoring(app);
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } => {
            show_main_window(app);
        }
        _ => {}
    }
}

/// 保存済みの画面状態を保持したまま、最小化や非表示を解除して選択する。
fn show_main_window(app: &AppHandle) -> bool {
    let Some(window) = app.get_webview_window(MAIN_WINDOW) else {
        return false;
    };
    let _ = window.unminimize();
    if window.show().and_then(|()| window.set_focus()).is_err() {
        eprintln!("TimeInlayの画面を再表示できませんでした。");
        return false;
    }
    true
}

/// UIを待たせずに、アプリで管理できる計測の確定を1回だけ開始する。
fn request_quit(app: &AppHandle, code: i32) {
    if app
        .state::<Residency>()
        .quit_pending
        .swap(true, Ordering::AcqRel)
    {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let worker_app = app.clone();
        let result = tauri::async_runtime::spawn_blocking(move || stop_recording(&worker_app))
            .await
            .unwrap_or(Err(QUIT_ERROR));
        let completion_app = app.clone();
        if app
            .run_on_main_thread(move || finish_quit(&completion_app, code, result))
            .is_err()
        {
            make_recording_available(&app);
            app.state::<Residency>()
                .quit_pending
                .store(false, Ordering::Release);
            crate::integrations::resume_terminal_recorder(&app);
            eprintln!("{QUIT_ERROR}");
        }
    });
}

/// 接続中の案件計測へ、現在の記録を確定して停止するように通知する。
fn stop_recording(app: &AppHandle) -> Result<(), &'static str> {
    app.state::<Residency>()
        .recording_connection
        .lock()
        .map_err(|_| QUIT_ERROR)?
        .take();
    let path = crate::projects::catalog_path(app)?;
    timeinlay_prototype::recording_control::stop_catalog_recording(
        &path,
        std::time::Duration::from_secs(3),
    )
}

/// 通常の確定に失敗した場合は、保存済みの途中データを残して終了するか利用者に確認する。
fn finish_quit(app: &AppHandle, code: i32, result: Result<(), &'static str>) {
    let Err(error) = result else {
        allow_exit(app, code);
        return;
    };
    show_main_window(app);
    let error = format!(
        "{error}\n終了した場合、保存済みの途中データがあれば次回起動時に復旧を試みます。\n保存に成功していない時間は復旧できません。"
    );
    let dialog = app
        .dialog()
        .message(error)
        .title("途中データを残して終了しますか？")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "途中データを残して終了".to_owned(),
            "終了を取り消す".to_owned(),
        ));
    let dialog = if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        dialog.parent(&window)
    } else {
        dialog
    };
    let app = app.clone();
    dialog.show(move |confirmed| {
        if confirmed {
            allow_exit(&app, code);
            return;
        }
        make_recording_available(&app);
        app.state::<Residency>()
            .quit_pending
            .store(false, Ordering::Release);
        crate::integrations::resume_terminal_recorder(&app);
    });
}

/// 確定成功か明示の確認を得た時点でだけ、本体の終了を許可する。
fn allow_exit(app: &AppHandle, code: i32) {
    app.state::<Residency>()
        .exit_allowed
        .store(true, Ordering::Release);
    app.exit(code);
}
