//! 案件DBの集計結果を画面へ返し、同じ結果をCSVの保存に使う。

use std::sync::Mutex;

use serde::Serialize;
use tauri::{AppHandle, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use timeinlay_prototype::history::{HistoryPosition, HistoryView, read_report_history};
use timeinlay_prototype::report::Report;
use timeinlay_prototype::report_catalog::{
    ReportDetailsScope, ReportInput, ReportProject, generate_catalog_report_with_details,
    report_projects,
};
use timeinlay_prototype::report_csv::export_csv_new;
use timeinlay_prototype::report_preferences::{
    ApplicationSettings, load_report_time_zone, save_report_time_zone,
};

const SESSION_ERROR: &str = "集計結果の状態を確認できませんでした。アプリを開き直してください。";

/// 画面で選択できる案件と、保存済みの集計タイムゾーン。
#[derive(Serialize)]
pub(crate) struct ReportOptions {
    time_zone: String,
    projects: Vec<ReportProject>,
}

/// 画面とCSVが同じ結果を特定するためのIDと、整形済みの集計値。
#[derive(Clone, Serialize)]
pub(crate) struct ReportResult {
    id: String,
    report: Report,
}

/// 集計の要求順と、CSV保存に使える最後の結果を同期して管理する。
#[derive(Default)]
pub(crate) struct ReportState(Mutex<ReportSession>);

/// 現在の集計要求と、成功して画面に返した最新の集計結果。
#[derive(Default)]
struct ReportSession {
    request_id: u64,
    result: Option<(ReportResult, ReportDetailsScope)>,
}

impl ReportState {
    /// 設定が保存できた場合だけ、以前の集計要求とCSV保存用の結果を無効にする。
    pub(crate) fn apply_settings(
        &self,
        save: impl FnOnce() -> Result<ApplicationSettings, &'static str>,
    ) -> Result<ApplicationSettings, &'static str> {
        let mut session = self.0.lock().map_err(|_| SESSION_ERROR)?;
        let next_request_id = session.request_id.checked_add(1).ok_or(SESSION_ERROR)?;
        let settings = save()?;
        session.request_id = next_request_id;
        session.result = None;
        Ok(settings)
    }
}

/// 案件の選択肢を読み、端末のタイムゾーンは初回だけ初期値として保存する。
#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn get_report_options(
    app: AppHandle,
    initial_time_zone: String,
) -> Result<ReportOptions, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    tauri::async_runtime::spawn_blocking(move || {
        crate::projects::prepare_catalog_directory(&path)?;
        let time_zone = load_report_time_zone(&path, &initial_time_zone)?;
        let projects = report_projects(&path)?;
        Ok(ReportOptions {
            time_zone,
            projects,
        })
    })
    .await
    .map_err(|_| "集計条件の読み取りが中断されました。もう一度お試しください。")?
}

/// 指定範囲を集計し、明示的な更新ではタイムゾーンも保存する。
#[tauri::command(rename_all = "snake_case")]
pub(crate) async fn get_report(
    app: AppHandle,
    state: State<'_, ReportState>,
    input: ReportInput,
    persist_time_zone: Option<bool>,
) -> Result<ReportResult, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    let request_id = {
        let mut session = state.0.lock().map_err(|_| SESSION_ERROR)?;
        session.request_id = session.request_id.checked_add(1).ok_or(SESSION_ERROR)?;
        session.request_id
    };
    tauri::async_runtime::spawn_blocking(move || {
        let (report, details) = generate_catalog_report_with_details(&path, &input)?;
        let state = app.state::<ReportState>();
        let mut session = state.0.lock().map_err(|_| SESSION_ERROR)?;
        if request_id != session.request_id {
            return Err("集計条件が更新されました。現在の条件で集計してください。");
        }
        if persist_time_zone.unwrap_or(true) {
            crate::projects::prepare_catalog_directory(&path)?;
            save_report_time_zone(&path, &report.time_zone)?;
        }
        let result = ReportResult {
            id: request_id.to_string(),
            report,
        };
        session.result = Some((result.clone(), details));
        Ok(result)
    })
    .await
    .map_err(|_| "集計処理が中断されました。もう一度お試しください。")?
}

/// 表示中の集計と同じ期間・案件・確定世代の区間明細をページで返す。
#[tauri::command]
pub(crate) async fn get_report_details(
    app: AppHandle,
    state: State<'_, ReportState>,
    id: String,
    before: Option<HistoryPosition>,
) -> Result<Option<HistoryView>, &'static str> {
    let path = crate::projects::catalog_path(&app)?;
    let scope = {
        let session = state.0.lock().map_err(|_| SESSION_ERROR)?;
        current_details_scope(&session, &id).cloned()
    };
    let Some(scope) = scope else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || {
        let page = read_report_history(&path, before, &scope)?;
        let state = app.state::<ReportState>();
        let session = state.0.lock().map_err(|_| SESSION_ERROR)?;
        Ok(page.filter(|_| current_details_scope(&session, &id).is_some()))
    })
    .await
    .map_err(|_| "集計の区間明細を読み取れませんでした。")?
}

/// 適用した集計が置き換わっていれば、古い期間と案件で明細を返さない。
fn current_details_scope<'a>(
    session: &'a ReportSession,
    id: &str,
) -> Option<&'a ReportDetailsScope> {
    session
        .result
        .as_ref()
        .filter(|(result, _)| result.id == id && id.parse::<u64>().ok() == Some(session.request_id))
        .map(|(_, scope)| scope)
}

/// 表示中の集計IDを照合し、保存先が確定した場合に同じ集計結果を書き出す。
#[tauri::command]
pub(crate) async fn save_csv(
    window: WebviewWindow,
    state: State<'_, ReportState>,
    id: String,
) -> Result<bool, &'static str> {
    let report = state
        .0
        .lock()
        .map_err(|_| SESSION_ERROR)?
        .result
        .as_ref()
        .filter(|(result, _)| result.id == id)
        .map(|(result, _)| result.report.clone())
        .ok_or("表示中の集計を更新してからCSVを保存してください。")?;
    tauri::async_runtime::spawn_blocking(move || {
        let Some(file) = window
            .dialog()
            .file()
            .set_parent(&window)
            .set_title("集計CSVの保存先を選択")
            .set_file_name("timeinlay-report.csv")
            .add_filter("CSVファイル", &["csv"])
            .blocking_save_file()
        else {
            return Ok(false);
        };
        let path = file.into_path().map_err(
            |_| "保存先を読み取れませんでした。ローカルのフォルダーを選び直してください。",
        )?;
        export_csv_new(&path, &report)?;
        Ok(true)
    })
    .await
    .map_err(|_| "CSVの保存処理が中断されました。もう一度お試しください。")?
}
