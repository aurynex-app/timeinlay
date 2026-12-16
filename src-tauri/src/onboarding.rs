//! メイン画面へ端末内の初回設定の進行と、案内できる計測元を返す。

use serde::Serialize;
use tauri::AppHandle;
use timeinlay_prototype::onboarding::{complete_setup_with_time_zone, read_setup_completed};

/// 起動先の選択と、現在の環境で利用できる計測元の案内に使う値。
#[derive(Serialize)]
pub(crate) struct SetupState {
    setup_completed: bool,
    windows_vscode_supported: bool,
    platform: &'static str,
}

impl SetupState {
    /// 保存の完了状態と、このアプリに接続できる計測元を組み合わせる。
    fn new(setup_completed: bool) -> Self {
        Self {
            setup_completed,
            windows_vscode_supported: cfg!(windows),
            platform: if cfg!(any(windows, target_os = "macos")) {
                std::env::consts::OS
            } else {
                "other"
            },
        }
    }
}

/// 案件DBを作成せず、起動時に選ぶ画面を確認する。
#[tauri::command]
pub(crate) async fn get_setup_state(app: AppHandle) -> Result<SetupState, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || read_setup_completed(&path).map(SetupState::new))
        .await
        .map_err(|_| "初回設定を確認できませんでした。もう一度お試しください。")?
}

/// 利用者が初回設定を終えたことを保存し、確定した状態を返す。
#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn complete_setup(
    app: AppHandle,
    initial_time_zone: Option<String>,
) -> Result<SetupState, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::projects::prepare_catalog_directory(&path)?;
        complete_setup_with_time_zone(&path, initial_time_zone.as_deref().unwrap_or("UTC"))?;
        Ok(SetupState::new(true))
    })
    .await
    .map_err(|_| "初回設定の完了を確認できませんでした。もう一度お試しください。")?
}
