//! Tauriの画面から確定済み記録を参照・更新できるようにする。

use std::time::{SystemTime, UNIX_EPOCH};

use tauri::AppHandle;
use timeinlay_prototype::history::{
    HistoryAssignment, HistoryEdit, HistoryLifecycleChange, HistoryPosition, HistoryRevisions,
    HistoryView, ManualRecordingRange, SavedHistoryRecord, assign_history_records,
    change_history_status, manual_recording_ends_before_start, read_history,
    read_history_revisions, read_unassigned_history, save_history,
};

/// 通常または削除済みの記録を開始時刻順に取得し、保存設定のタイムゾーンで表示する。
#[tauri::command]
pub(crate) async fn get_history(
    app: AppHandle,
    before: Option<HistoryPosition>,
    deleted: Option<bool>,
) -> Result<HistoryView, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        read_history(&path, before, deleted.unwrap_or(false))
    })
    .await
    .map_err(|_| "記録の読み取りが中断されました。もう一度お試しください。")?
}

/// 未分類の確定記録だけを、画面と別のスレッドで新しい開始時刻順に取得する。
#[tauri::command]
pub(crate) async fn get_unassigned_history(
    app: AppHandle,
    before: Option<HistoryPosition>,
) -> Result<HistoryView, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || read_unassigned_history(&path, before))
        .await
        .map_err(|_| "未分類の記録の読み取りが中断されました。もう一度お試しください。")?
}

/// 手動追加で入力中の終了が、開始より前になるか確かめる。
#[tauri::command]
pub(crate) fn check_manual_recording_order(
    input: ManualRecordingRange,
) -> Result<bool, &'static str> {
    manual_recording_ends_before_start(input)
}

/// 画面の現地時刻を検証し、記録と操作時刻をUTCでSQLiteへ保存する。
#[tauri::command]
pub(crate) async fn save_recording(
    app: AppHandle,
    input: HistoryEdit,
) -> Result<SavedHistoryRecord, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::projects::prepare_catalog_directory(&path)?;
        save_history(&path, input, operation_time_utc_ms()?)
    })
    .await
    .map_err(|_| "記録の保存結果を確認できませんでした。記録一覧を開き直してください。")?
}

/// 一覧で選択された一件の削除、復元、または完全削除を処理する。
#[tauri::command]
pub(crate) async fn change_recording_status(
    app: AppHandle,
    input: HistoryLifecycleChange,
) -> Result<(), &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        change_history_status(&path, input, operation_time_utc_ms()?)
    })
    .await
    .map_err(|_| "記録の更新結果を確認できませんでした。「更新」で一覧を確認してください。")?
}

/// 選択された全区間を、一件ごとの変更履歴とともに同じ案件へ振り分ける。
#[tauri::command]
pub(crate) async fn assign_unassigned_recordings(
    app: AppHandle,
    input: HistoryAssignment,
) -> Result<(), &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        assign_history_records(&path, input, operation_time_utc_ms()?)
    })
    .await
    .map_err(|_| "振り分け結果を確認できませんでした。「更新」で一覧を確認してください。")?
}

/// 指定した確定済み記録の変更前後と操作時刻を、画面と別のスレッドで取得する。
#[tauri::command]
pub(crate) async fn get_recording_revisions(
    app: AppHandle,
    id: String,
) -> Result<HistoryRevisions, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || read_history_revisions(&path, &id))
        .await
        .map_err(|_| "変更履歴の読み取りが中断されました。もう一度お試しください。")?
}

/// 記録の変更履歴に残す操作時刻をUTCミリ秒で取得する。
fn operation_time_utc_ms() -> Result<i64, &'static str> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| i64::try_from(duration.as_millis()).ok())
        .ok_or("記録の変更時刻を取得できませんでした。")
}
