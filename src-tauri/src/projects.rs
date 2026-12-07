//! ローカルの案件と対象ルールを、Tauriの画面から登録・参照できるようにする。

use std::fs;
use std::path::{Path, PathBuf};

use serde::Serialize;
use tauri::{AppHandle, Manager};
use timeinlay_prototype::projects::{
    CatalogError, CatalogSnapshot, Project, ProjectCatalog, ProjectInput, RuleInput, TargetRule,
};
use timeinlay_prototype::target_rules::same_rank_target_key;

/// 画面で保存済みルール同士を照合するため、案件判定と同じ表記の識別子を付ける。
#[derive(Serialize)]
pub(crate) struct DisplayRule {
    #[serde(flatten)]
    rule: TargetRule,
    same_rank_key: String,
}

impl From<TargetRule> for DisplayRule {
    /// 保存値を保ったまま、同順位の照合に使用する識別子を加える。
    fn from(rule: TargetRule) -> Self {
        let same_rank_key = same_rank_target_key(&rule.target);
        Self {
            rule,
            same_rank_key,
        }
    }
}

/// 画面で利用する案件と対象ルールを、同じ読み取り時点で返す。
#[derive(Serialize)]
pub(crate) struct DisplayCatalog {
    projects: Vec<Project>,
    rules: Vec<DisplayRule>,
}

/// 案件設定と確定済み記録で共通の、ローカルデータベースの場所を返す。
pub(crate) fn catalog_path(app: &AppHandle) -> Result<PathBuf, &'static str> {
    app.path()
        .app_local_data_dir()
        .map(|directory| directory.join("timeinlay.sqlite3"))
        .map_err(|_| "プロジェクトの保存先を確認できませんでした。")
}

/// 案件と記録を保存するローカルデータフォルダーを作成する。
pub(crate) fn prepare_catalog_directory(database: &Path) -> Result<(), &'static str> {
    let directory = database
        .parent()
        .ok_or("データの保存先を確認できませんでした。")?;
    fs::create_dir_all(directory).map_err(|_| "データの保存先を作成できませんでした。")
}

/// アプリのローカルデータフォルダーで、SQLiteの参照・更新を画面と別のスレッドで行う。
async fn run_catalog<T: Send + 'static>(
    app: &AppHandle,
    action: impl FnOnce(&mut ProjectCatalog) -> Result<T, CatalogError> + Send + 'static,
) -> Result<T, &'static str> {
    let database = catalog_path(app)?;
    tauri::async_runtime::spawn_blocking(move || {
        prepare_catalog_directory(&database)?;
        let mut catalog = ProjectCatalog::open(&database).map_err(|error| error.message())?;
        action(&mut catalog).map_err(|error| error.message())
    })
    .await
    .map_err(|_| "プロジェクトの処理が中断されました。もう一度お試しください。")?
}

/// 登録済みの案件とルールを同じ時点の一覧として返す。
#[tauri::command]
pub(crate) async fn get_catalog(app: AppHandle) -> Result<DisplayCatalog, &'static str> {
    run_catalog(&app, |catalog| {
        let CatalogSnapshot { projects, rules } = catalog.snapshot()?;
        Ok(DisplayCatalog {
            projects,
            rules: rules.into_iter().map(DisplayRule::from).collect(),
        })
    })
    .await
}

/// 新規案件または編集内容を保存し、確定した案件を返す。
#[tauri::command]
pub(crate) async fn save_project(
    app: AppHandle,
    input: ProjectInput,
) -> Result<Project, &'static str> {
    run_catalog(&app, move |catalog| catalog.save_project(input)).await
}

/// 計測対象ルールを保存し、確定したルールを返す。
#[tauri::command]
pub(crate) async fn save_target_rule(
    app: AppHandle,
    input: RuleInput,
) -> Result<DisplayRule, &'static str> {
    run_catalog(&app, move |catalog| {
        catalog.save_rule(input).map(DisplayRule::from)
    })
    .await
}

/// 指定のルールだけを削除する。
#[tauri::command]
pub(crate) async fn remove_target_rule(app: AppHandle, id: i64) -> Result<(), &'static str> {
    run_catalog(&app, move |catalog| catalog.remove_rule(id)).await
}
