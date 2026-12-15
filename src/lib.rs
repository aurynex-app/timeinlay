//! 試作の計測、保存、集計、OS観測を実行ファイル間で共有する。

pub mod history;
pub mod input_activity;
pub mod local_path;
pub mod onboarding;
pub mod projects;
pub mod recording_control;
pub mod recording_status;
pub mod recordings;
pub mod report;
pub mod report_catalog;
pub mod report_csv;
pub mod report_fixture;
pub mod report_preferences;
pub mod storage;
pub mod target_rules;
pub mod tracking;
#[cfg(windows)]
pub mod windows_lifecycle;
#[cfg(windows)]
pub mod windows_session;
