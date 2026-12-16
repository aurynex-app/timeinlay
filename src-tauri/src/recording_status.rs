//! アプリの案件計測状態を読み取り、記録画面と常駐メニューで共有する。

use std::sync::Mutex;
#[cfg(any(windows, target_os = "macos"))]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(any(windows, target_os = "macos"))]
use std::time::Duration;

#[cfg(any(windows, target_os = "macos"))]
use tauri::menu::MenuItem;
use tauri::{AppHandle, Manager};
#[cfg(any(windows, target_os = "macos"))]
use timeinlay_prototype::recording_status::read_catalog_recording_snapshot;
use timeinlay_prototype::recording_status::{CatalogRecordingSnapshot, CatalogRecordingStatus};
#[cfg(any(windows, target_os = "macos"))]
use timeinlay_prototype::recordings::recover_catalog_on_startup;
use timeinlay_prototype::recordings::{RecordingSource, read_recording_generation};

/// 画面とメニューが参照する最新の結果と、監視の終了要求を保持する。
pub(crate) struct RecordingStatusState {
    latest: Mutex<CatalogRecordingSnapshot>,
    #[cfg(any(windows, target_os = "macos"))]
    stopped: AtomicBool,
}

impl Default for RecordingStatusState {
    /// 初回の確認を待つ間の表示を用意し、案件計測を読めるOSを区別する。
    fn default() -> Self {
        let latest = if cfg!(any(windows, target_os = "macos")) {
            CatalogRecordingStatus::Unavailable
        } else {
            CatalogRecordingStatus::Unsupported
        };
        Self {
            latest: Mutex::new(CatalogRecordingSnapshot::new(latest)),
            #[cfg(any(windows, target_os = "macos"))]
            stopped: AtomicBool::new(false),
        }
    }
}

/// DBを開かず、バックグラウンドで取得済みのスナップショットを返す。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn snapshot(app: &AppHandle) -> CatalogRecordingStatus {
    get_recording_status(app.clone(), None)
}

/// 記録画面または指定された連携へ、保存済みの最新の計測状態を渡す。
#[tauri::command]
pub(crate) fn get_recording_status(
    app: AppHandle,
    source: Option<RecordingSource>,
) -> CatalogRecordingStatus {
    app.state::<RecordingStatusState>()
        .latest
        .lock()
        .map(|status| status.for_source(source))
        .unwrap_or(CatalogRecordingStatus::Unavailable)
}

/// 保存済み記録の変更を、現在のウィンドウが再取得すべきときだけ判定できるようにする。
#[tauri::command]
pub(crate) async fn get_recording_generation(app: AppHandle) -> Result<String, &'static str> {
    const ERROR: &str = "確定済み記録の更新を確認できませんでした。";
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        read_recording_generation(&path).map_err(|_| ERROR)
    })
    .await
    .map_err(|_| ERROR)?
}

/// 常駐メニューに計測の状態と、保存できず停止した場合の理由を表示する。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn menu_text(status: &CatalogRecordingStatus) -> &'static str {
    match status {
        CatalogRecordingStatus::Recording { .. } => "計測状態：計測中",
        CatalogRecordingStatus::Waiting => "計測状態：待機中",
        CatalogRecordingStatus::Outside => "計測状態：対象外",
        CatalogRecordingStatus::Idle => "計測状態：無操作",
        CatalogRecordingStatus::NotConnected => "計測状態：未接続",
        CatalogRecordingStatus::Locked => "計測状態：画面ロック中",
        CatalogRecordingStatus::Sleeping => "計測状態：スリープ中",
        CatalogRecordingStatus::ConnectionError => "計測状態：接続エラー",
        CatalogRecordingStatus::PermissionDenied => "計測状態：権限の確認が必要です",
        CatalogRecordingStatus::VscodeWindowUnconfirmed => {
            "計測状態：VS Codeのステータスバーを確認してください"
        }
        CatalogRecordingStatus::NotConfigured => "計測状態：未設定",
        CatalogRecordingStatus::StorageError => "保存できないため計測を停止しました。",
        CatalogRecordingStatus::RecoveryPending => "計測状態：復旧待ち",
        CatalogRecordingStatus::Unavailable => "計測状態：確認できません",
        CatalogRecordingStatus::Unsupported => "計測状態の表示は未対応です",
    }
}

/// 起動時に停止済みの区間を復旧し、その後は常駐中も計測状態を確認する。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn start_monitoring(app: &AppHandle, menu: Option<MenuItem<tauri::Wry>>) {
    let Ok(path) = crate::projects::catalog_path(app) else {
        return;
    };
    let app = app.clone();
    let worker = std::thread::Builder::new().spawn(move || {
        let state = app.state::<RecordingStatusState>();
        let mut recovered = false;
        while !state.stopped.load(Ordering::Relaxed) {
            if !recovered {
                recovered = recover_catalog_on_startup(&path).is_ok();
            }
            let mut status = read_catalog_recording_snapshot(&path).unwrap_or_else(|_| {
                CatalogRecordingSnapshot::new(CatalogRecordingStatus::Unavailable)
            });
            if !recovered && status.status == CatalogRecordingStatus::RecoveryPending {
                status.status = CatalogRecordingStatus::StorageError;
            }
            let menu_changed = {
                let Ok(mut latest) = state.latest.lock() else {
                    return;
                };
                let changed = menu_text(&latest.status) != menu_text(&status.status);
                *latest = status;
                changed
            };
            if let Some(menu) = menu.as_ref().filter(|_| menu_changed) {
                let menu = menu.clone();
                let menu_app = app.clone();
                let _ = app.run_on_main_thread(move || {
                    let _ = menu.set_text(menu_text(&snapshot(&menu_app)));
                });
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    if worker.is_err() {
        eprintln!("プロジェクト計測の状態監視を開始できませんでした。");
    }
}

/// アプリ終了時に案件計測状態の監視を終了する。
#[cfg(any(windows, target_os = "macos"))]
pub(crate) fn stop_monitoring(app: &AppHandle) {
    app.state::<RecordingStatusState>()
        .stopped
        .store(true, Ordering::Relaxed);
}
