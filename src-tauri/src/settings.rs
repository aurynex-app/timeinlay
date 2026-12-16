//! 端末に保存する設定を読み書きし、現在のOSで使える項目を画面へ返す。

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};
use timeinlay_prototype::report_preferences::{
    ApplicationSettings, load_application_settings, save_application_settings as store_settings,
};

use crate::report::ReportState;

/// 端末内の集計タイムゾーンと、現在のOSで適用可能な無操作の閾値。
#[derive(Serialize)]
pub(crate) struct SettingsView {
    time_zone: String,
    idle_threshold_seconds: Option<u32>,
}

impl From<ApplicationSettings> for SettingsView {
    /// 無操作の設定を実際に適用できるOSだけに閾値を返す。
    fn from(settings: ApplicationSettings) -> Self {
        Self {
            time_zone: settings.time_zone,
            idle_threshold_seconds: cfg!(any(windows, target_os = "macos"))
                .then_some(settings.idle_threshold_seconds),
        }
    }
}

/// 設定フォームで利用者が確定した値。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SettingsInput {
    time_zone: String,
    idle_threshold_seconds: Option<u32>,
}

/// 設定を読み、保存済みのタイムゾーンがない初回だけ端末の値を採用する。
#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn get_application_settings(
    app: AppHandle,
    initial_time_zone: String,
) -> Result<SettingsView, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::projects::prepare_catalog_directory(&path)?;
        load_application_settings(&path, &initial_time_zone).map(SettingsView::from)
    })
    .await
    .map_err(|_| "設定の読み取りが中断されました。もう一度お試しください。")?
}

/// 設定をまとめて確定し、古いタイムゾーンの集計結果を失効させる。
#[tauri::command]
pub(crate) async fn save_application_settings(
    app: AppHandle,
    input: SettingsInput,
) -> Result<SettingsView, &'static str> {
    if !cfg!(any(windows, target_os = "macos")) && input.idle_threshold_seconds.is_some() {
        return Err("この環境では無操作の閾値を設定できません。");
    }
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::projects::prepare_catalog_directory(&path)?;
        app.state::<ReportState>()
            .apply_settings(|| {
                store_settings(&path, &input.time_zone, input.idle_threshold_seconds)
            })
            .map(SettingsView::from)
    })
    .await
    .map_err(|_| "設定の保存結果を確認できませんでした。もう一度お試しください。")?
}
