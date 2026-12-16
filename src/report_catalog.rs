//! 案件DBに保存された確定記録から、選択期間の集計と未分類の件数を読み取る。

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use chrono::NaiveDate;
use chrono_tz::Tz;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::projects::{APPLICATION_ID, SCHEMA_VERSION, schema_identity};
use crate::recordings::{
    read_only_connection, read_recording_generation, recording_generation, report_overlap_sql,
};
use crate::report::{
    Project, Report, ReportDay, ReportPeriod, ReportRanges, WorkEntry, summarize_period,
};

const READ_ERROR: &str = "集計に使用するプロジェクトや記録を読み取れませんでした。";
const MISSING_PROJECT: &str = "選択したプロジェクトが見つかりません。";
const INVALID_DAY: &str = "集計期間内の日付を指定してください。";

/// 現地の開始日・終了日をともに含む期間と、集計に加える案件のID。
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReportInput {
    pub from_date: String,
    pub through_date: String,
    pub time_zone: String,
    pub project_ids: Vec<String>,
}

/// 集計画面で選べる案件。IDは桁落ちしない文字列で返す。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ReportProject {
    pub id: String,
    pub name: String,
}

/// 各ページが同じ確定記録を参照するよう、集計した条件と世代を保持する。
#[derive(Clone)]
pub struct ReportDetailsScope {
    pub(crate) ranges: ReportRanges,
    pub(crate) project_ids: Vec<i64>,
    pub(crate) time_zone: Tz,
    pub(crate) generation: String,
    first_day: NaiveDate,
    through_day: NaiveDate,
    actual: Arc<ReportRanges>,
}

/// 集計と設定で共通に使うタイムゾーン名を検証する。
pub fn parse_report_time_zone(value: &str) -> Result<Tz, &'static str> {
    value
        .parse()
        .map_err(|_| "集計タイムゾーンを正しく指定してください。")
}

/// 案件と確定済み記録を同じ時点から読み、選択期間の表示用集計を作る。
pub fn generate_catalog_report(path: &Path, input: &ReportInput) -> Result<Report, &'static str> {
    generate_catalog_report_with_details(path, input).map(|(report, _)| report)
}

/// 画面の集計値と、明細の照会に使う期間・案件・読み取り世代を一度に取得する。
pub fn generate_catalog_report_with_details(
    path: &Path,
    input: &ReportInput,
) -> Result<(Report, ReportDetailsScope), &'static str> {
    let first_day = parse_date(&input.from_date, "集計の開始日を正しく指定してください。")?;
    let through_day = parse_date(
        &input.through_date,
        "集計の終了日を正しく指定してください。",
    )?;
    if first_day > through_day {
        return Err("集計の終了日は開始日以降に指定してください。");
    }
    let end_day = through_day
        .succ_opt()
        .ok_or("集計の終了日を正しく指定してください。")?;
    let time_zone = parse_report_time_zone(&input.time_zone)?;
    let period = ReportPeriod::new(first_day, end_day, time_zone)?;
    let project_ids = parse_project_ids(&input.project_ids)?;
    let (projects, entries, unassigned_count, generation) =
        if let Some(mut connection) = read_only_connection(path).map_err(|_| READ_ERROR)? {
            let transaction = connection.transaction().map_err(|_| READ_ERROR)?;
            let version = catalog_version(&transaction)?;
            let generation = recording_generation(&transaction, version).map_err(|_| READ_ERROR)?;
            let mut projects_by_id: HashMap<_, _> = read_projects(&transaction)
                .map_err(|_| READ_ERROR)?
                .into_iter()
                .map(|project| (project.id, project))
                .collect();
            let projects = project_ids
                .iter()
                .map(|id| projects_by_id.remove(id).ok_or(MISSING_PROJECT))
                .collect::<Result<Vec<_>, _>>()?;
            let (entries, unassigned_count) = if version == 1 {
                (Vec::new(), 0)
            } else {
                read_period(&transaction, version, period.ranges(), &project_ids)?
            };
            transaction.commit().map_err(|_| READ_ERROR)?;
            (projects, entries, unassigned_count, generation)
        } else {
            (Vec::new(), Vec::new(), 0, "empty".to_owned())
        };
    let (mut report, actual) = summarize_period(&entries, &projects, &period)?;
    report.unassigned_count = unassigned_count;
    let scope = ReportDetailsScope {
        ranges: period.ranges().clone(),
        project_ids,
        time_zone,
        generation,
        first_day,
        through_day,
        actual: Arc::new(actual),
    };
    Ok((report, scope))
}

/// 指定日の時間帯だけを取り出し、集計後に確定記録が変更されていたら失効を伝える。
pub fn read_report_day(
    path: &Path,
    date: &str,
    scope: &ReportDetailsScope,
) -> Result<Option<ReportDay>, &'static str> {
    let day = parse_date(date, INVALID_DAY)?;
    if !(scope.first_day..=scope.through_day).contains(&day) {
        return Err(INVALID_DAY);
    }
    let details = scope.actual.day_details(day, scope.time_zone)?;
    let generation = read_recording_generation(path).map_err(|_| READ_ERROR)?;
    Ok((generation == scope.generation).then_some(details))
}

/// 過去の記録を集計できるように、進行状態や自動計測可否に関わらず案件を選択肢として返す。
pub fn report_projects(path: &Path) -> Result<Vec<ReportProject>, &'static str> {
    let Some(mut connection) = read_only_connection(path).map_err(|_| READ_ERROR)? else {
        return Ok(Vec::new());
    };
    let transaction = connection.transaction().map_err(|_| READ_ERROR)?;
    catalog_version(&transaction)?;
    let projects = read_projects(&transaction).map_err(|_| READ_ERROR)?;
    transaction.commit().map_err(|_| READ_ERROR)?;
    Ok(projects
        .into_iter()
        .map(|project| ReportProject {
            id: project.id.to_string(),
            name: project.name,
        })
        .collect())
}

/// 画面の日付を、固定の年月日表記から暦日として確認する。
fn parse_date(input: &str, error: &'static str) -> Result<NaiveDate, &'static str> {
    let date = NaiveDate::parse_from_str(input, "%Y-%m-%d").map_err(|_| error)?;
    if input.len() != 10 || date.to_string() != input {
        return Err(error);
    }
    Ok(date)
}

/// 保存済みIDの文字列表記を検査し、選択順を保持する。
fn parse_project_ids(ids: &[String]) -> Result<Vec<i64>, &'static str> {
    let mut seen = HashSet::with_capacity(ids.len());
    let mut selected = Vec::with_capacity(ids.len());
    for value in ids {
        let id = value.parse::<i64>().map_err(|_| MISSING_PROJECT)?;
        if id <= 0 || id.to_string() != *value {
            return Err(MISSING_PROJECT);
        }
        if !seen.insert(id) {
            return Err("同じプロジェクトが複数選択されています。");
        }
        selected.push(id);
    }
    Ok(selected)
}

/// 既存DBの種別と読める版を確認する。参照のために移行は行わない。
fn catalog_version(connection: &Connection) -> Result<i64, &'static str> {
    match schema_identity(connection).map_err(|_| READ_ERROR)? {
        (APPLICATION_ID, version @ 1..=SCHEMA_VERSION) => Ok(version),
        _ => Err(READ_ERROR),
    }
}

/// 同じ読み取り時点にある案件のIDと表示名だけを取得する。
fn read_projects(connection: &Connection) -> rusqlite::Result<Vec<Project>> {
    let mut projects = connection.prepare("SELECT id, name FROM project ORDER BY id")?;
    projects
        .query_map([], |row| {
            Ok(Project {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        })?
        .collect()
}

/// 半開区間が集計期間に重なる確定記録から、選択案件の時刻と未分類の全件数を取得する。
fn read_period(
    connection: &Connection,
    version: i64,
    ranges: &ReportRanges,
    project_ids: &[i64],
) -> Result<(Vec<WorkEntry>, u64), &'static str> {
    let Some((start_ms, end_ms)) = ranges.bounds() else {
        return Ok((Vec::new(), 0));
    };
    let disjoint = ranges.disjoint_json().map_err(|_| READ_ERROR)?;
    let overlap = report_overlap_sql(1, 2, 3);
    let filter = if version >= 4 {
        "deleted_at_utc_ms IS NULL"
    } else {
        "1"
    };
    let unassigned_count: i64 = connection
        .query_row(
            &format!(
                "SELECT COUNT(*) FROM recording_entry AS r
                 WHERE {filter} AND project_id IS NULL AND {overlap}"
            ),
            params![start_ms, end_ms, disjoint],
            |row| row.get(0),
        )
        .map_err(|_| READ_ERROR)?;
    let unassigned_count = u64::try_from(unassigned_count).map_err(|_| READ_ERROR)?;
    if project_ids.is_empty() {
        return Ok((Vec::new(), unassigned_count));
    }
    let project_ids = serde_json::to_string(project_ids).map_err(|_| READ_ERROR)?;
    let mut entries = connection
        .prepare(&format!(
            "SELECT project_id, started_at_utc_ms, ended_at_utc_ms FROM recording_entry AS r
             WHERE {filter} AND {overlap}
               AND project_id IN (SELECT value FROM json_each(?4))",
        ))
        .map_err(|_| READ_ERROR)?;
    let entries = entries
        .query_map(params![start_ms, end_ms, disjoint, project_ids], |row| {
            Ok(WorkEntry {
                project_id: row.get(0)?,
                started_at_utc_ms: row.get(1)?,
                ended_at_utc_ms: row.get(2)?,
            })
        })
        .map_err(|_| READ_ERROR)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| READ_ERROR)?;
    Ok((entries, unassigned_count))
}

#[cfg(test)]
mod tests {
    //! 現物の案件DBで期間境界、保存状態、ミリ秒の集計を検証する。

    use chrono::DateTime;

    use crate::history::read_report_history;
    use crate::projects::{ProjectCatalog, ProjectInput, ProjectStatus};
    use crate::recordings::{
        CatalogRecording, RecordingEditError, RecordingEntry, RecordingLifecycleAction,
        RecordingRequest, RecordingSource, RecordingTarget, RecordingValues, change_entry_status,
        save_entry,
    };
    use crate::report_csv::export_csv_new;

    use super::*;

    /// 2日間の日本時間で、指定された案件を集計する条件を作る。
    fn input(project_ids: &[i64]) -> ReportInput {
        ReportInput {
            from_date: "2026-01-16".into(),
            through_date: "2026-01-17".into(),
            time_zone: "Asia/Tokyo".into(),
            project_ids: project_ids.iter().map(i64::to_string).collect(),
        }
    }

    /// 期間の午前0時を表す試験時刻をUTCミリ秒で返す。
    fn start_ms() -> i64 {
        DateTime::parse_from_rfc3339("2026-01-16T00:00:00+09:00")
            .unwrap()
            .timestamp_millis()
    }

    /// 期間に重なる手動区間を保存する。
    fn manual(
        path: &Path,
        project_id: Option<i64>,
        from: i64,
        through: i64,
    ) -> Result<RecordingEntry, RecordingEditError> {
        save_entry(
            path,
            RecordingRequest::CreateManual {
                values: RecordingValues {
                    started_at_utc_ms: from,
                    ended_at_utc_ms: through,
                    project_id,
                },
                target: None,
            },
            through,
        )
    }

    /// 日別の時間帯は日付境界で切り、重複と隣接をまとめて、稼働していない隙間を残す。
    #[test]
    fn reports_only_the_selected_days_work_and_invalidates_it_after_edits()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("calendar.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let mut create = |name: &str| {
            catalog.save_project(ProjectInput {
                id: None,
                name: name.into(),
                status: ProjectStatus::Ongoing,
                tracking_enabled: true,
            })
        };
        let a = create("A")?;
        let b = create("B")?;
        let other = create("選択外")?;
        let midnight = start_ms() + 86_400_000;
        let minute = 60_000;
        for (project, start, end) in [
            (Some(b.id), 10, 11),
            (Some(b.id), 1, 3),
            (Some(a.id), -2, 4),
            (Some(a.id), 11, 12),
            (Some(other.id), 4, 10),
            (None, 4, 10),
        ] {
            manual(
                &path,
                project,
                midnight + start * minute,
                midnight + end * minute,
            )?;
        }
        let (report, scope) = generate_catalog_report_with_details(&path, &input(&[a.id, b.id]))?;
        assert!(
            serde_json::to_value(&report)?["days"][0]
                .get("intervals")
                .is_none()
        );
        let first = read_report_day(&path, "2026-01-16", &scope)?.ok_or("初日が失効しました。")?;
        assert_eq!(first.actual_time, report.days[0].actual_time);
        assert_eq!(first.intervals.len(), 1);
        assert_eq!(first.intervals[0].start, "23:58:00");
        assert_eq!(first.intervals[0].end, "24:00:00");
        let last = read_report_day(&path, "2026-01-17", &scope)?.ok_or("翌日が失効しました。")?;
        assert_eq!(last.actual_time, report.days[1].actual_time);
        assert_eq!(
            serde_json::to_value(last)?,
            serde_json::json!({
                "date": "2026-01-17",
                "time_zone": "Asia/Tokyo",
                "actual_time": "00:06:00",
                "intervals": [
                    {"start": "00:00:00", "end": "00:04:00", "duration": "00:04:00",
                     "start_offset": "+09:00", "end_offset": "+09:00"},
                    {"start": "00:10:00", "end": "00:12:00", "duration": "00:02:00",
                     "start_offset": "+09:00", "end_offset": "+09:00"},
                ],
            })
        );
        for invalid in ["2026-01-15", "2026-01-18", "2026-1-16", "2026-02-29"] {
            assert_eq!(
                read_report_day(&path, invalid, &scope).unwrap_err(),
                INVALID_DAY
            );
        }
        manual(
            &path,
            Some(a.id),
            midnight + 4 * minute,
            midnight + 6 * minute,
        )?;
        assert!(read_report_day(&path, "2026-01-17", &scope)?.is_none());
        Ok(())
    }

    /// ミリ秒で区切り・加算し、未分類・削除済み・未確定を時間の値に加えない。
    #[test]
    fn summarizes_saved_records_before_converting_display_totals_to_seconds()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let mut create = |name: &str| {
            catalog.save_project(ProjectInput {
                id: None,
                name: name.into(),
                status: ProjectStatus::Finished,
                tracking_enabled: false,
            })
        };
        let a = create("案件A")?;
        let b = create("案件B")?;
        let c = create("案件C")?;
        let start = start_ms();
        let midnight = start + 86_400_000;
        let end = midnight + 86_400_000;
        for (project_id, from, through) in [
            (Some(a.id), start - 700, start + 600),
            (Some(a.id), start + 300, start + 1100),
            (Some(b.id), midnight - 400, midnight + 400),
            (Some(b.id), midnight + 400, midnight + 1050),
            (Some(b.id), end - 450, end + 500),
            (Some(c.id), start + 1200, end),
            (None, start - 999, start + 1),
            (None, start + 2000, start + 2500),
            (None, start - 1000, start),
            (None, end, end + 1000),
        ] {
            manual(&path, project_id, from, through)?;
        }
        for project in [None, Some(a.id)] {
            let entry = manual(&path, project, start, end)?;
            change_entry_status(
                &path,
                entry.id,
                entry.revision,
                RecordingLifecycleAction::Delete,
                end,
            )?;
        }
        let mut recorder = CatalogRecording::open(&path)?;
        recorder.begin(
            &RecordingTarget {
                source: RecordingSource::Chrome,
                key: Some("docs:Example".into()),
                project_id: Some(a.id),
                unassigned_reason: None,
            },
            start + 4000,
        )?;
        recorder.checkpoint(start + 15_050)?;

        let (report, scope) = generate_catalog_report_with_details(&path, &input(&[b.id, a.id]))?;
        assert_eq!(report.projects[0].name, "案件B");
        assert_eq!(report.projects[0].time, "00:00:01");
        assert_eq!(report.projects[1].name, "案件A");
        assert_eq!(report.projects[1].time, "00:00:01");
        assert_eq!(report.days.len(), 2);
        assert_eq!(report.days[0].actual_time, "00:00:01");
        assert_eq!(report.days[1].actual_time, "00:00:01");
        assert_eq!(report.actual_time, "00:00:03");
        assert_eq!(report.unassigned_count, 2);
        for total in &report.days {
            let day =
                read_report_day(&path, &total.date, &scope)?.ok_or("日別集計が失効しました。")?;
            assert_eq!(day.actual_time, total.actual_time);
            assert_eq!(day.intervals.len(), 2);
            assert_eq!(day.intervals[1].end, "24:00:00");
        }
        let empty = generate_catalog_report(&path, &input(&[]))?;
        assert!(empty.projects.is_empty());
        assert_eq!(empty.actual_time, "00:00:00");
        assert_eq!(empty.unassigned_count, 2);

        let csv_file = directory.path().join("試験集計.csv");
        export_csv_new(&csv_file, &report)?;
        let mut csv = csv::Reader::from_path(csv_file)?;
        let rows = csv.records().collect::<csv::Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].get(5), Some(report.projects[0].time.as_str()));
        assert_eq!(rows[1].get(5), Some(report.projects[1].time.as_str()));
        assert_eq!(rows[2].get(5), Some(report.actual_time.as_str()));
        assert!(csv.headers()?.iter().all(|value| value != "未分類"));
        recorder.finish_at_checkpoint()?;
        Ok(())
    }

    /// 暦日が丸一日飛ぶ場合に、境界をまたぐ記録をその日だけの集計や明細に含めない。
    #[test]
    fn keeps_a_skipped_civil_date_empty() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "架空案件".into(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        let transition_ms =
            DateTime::parse_from_rfc3339("2011-12-30T10:00:00Z")?.timestamp_millis();
        let start = transition_ms - 120_000;
        let end = transition_ms + 120_000;
        manual(&path, Some(project.id), start, end)?;
        manual(&path, None, start, end)?;
        let mut selection = ReportInput {
            from_date: "2011-12-29".into(),
            through_date: "2011-12-31".into(),
            time_zone: "Pacific/Apia".into(),
            project_ids: vec![project.id.to_string()],
        };
        let report = generate_catalog_report(&path, &selection)?;
        assert_eq!(report.actual_time, "00:04:00");
        assert_eq!(report.projects[0].time, "00:04:00");
        assert_eq!(report.unassigned_count, 1);
        assert_eq!(
            report
                .days
                .iter()
                .map(|day| day.actual_time.as_str())
                .collect::<Vec<_>>(),
            ["00:02:00", "00:00:00", "00:02:00"],
        );

        selection.from_date = "2011-12-30".into();
        selection.through_date = selection.from_date.clone();
        let (empty, scope) = generate_catalog_report_with_details(&path, &selection)?;
        assert!(scope.ranges.bounds().is_none());
        assert_eq!(empty.actual_time, "00:00:00");
        assert_eq!(empty.projects[0].time, "00:00:00");
        assert_eq!(empty.unassigned_count, 0);
        assert_eq!(empty.days.len(), 1);
        assert_eq!(empty.days[0].actual_time, "00:00:00");
        let skipped =
            read_report_day(&path, &selection.from_date, &scope)?.ok_or("日付が失効しました。")?;
        assert!(skipped.intervals.is_empty());
        assert_eq!(skipped.actual_time, empty.days[0].actual_time);
        let page = CatalogRecording::report_history(
            &path,
            None,
            &scope.ranges,
            &scope.project_ids,
            &scope.generation,
        )?
        .ok_or("試験集計と同じ世代の明細を確認できませんでした。")?;
        assert!(page.records.is_empty());
        assert!(page.next.is_none());
        let csv_file = directory.path().join("試験集計.csv");
        export_csv_new(&csv_file, &empty)?;
        let rows = csv::Reader::from_path(csv_file)?
            .records()
            .collect::<csv::Result<Vec<_>>>()?;
        assert_eq!(rows[0].get(5), Some(empty.projects[0].time.as_str()));
        assert_eq!(rows[1].get(5), Some(empty.actual_time.as_str()));
        Ok(())
    }

    /// 暦日をまたぐ巻き戻しでは、両方の単日と複数日で実際の現地日付に配分する。
    #[test]
    fn repeated_midnight_filters_reports_csv_and_details_by_local_date()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let project = catalog.save_project(ProjectInput {
            id: None,
            name: "架空案件".into(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        let first_midnight =
            DateTime::parse_from_rfc3339("2009-11-01T02:30:00Z")?.timestamp_millis();
        let minute = 60_000;
        let crossing = manual(
            &path,
            Some(project.id),
            first_midnight - 30_000,
            first_midnight + 2 * minute,
        )?;
        manual(
            &path,
            Some(project.id),
            first_midnight + 5 * minute,
            first_midnight + 6 * minute,
        )?;
        manual(
            &path,
            Some(project.id),
            first_midnight + 61 * minute,
            first_midnight + 62 * minute,
        )?;
        manual(
            &path,
            Some(project.id),
            first_midnight + 10_000,
            first_midnight + 25_000,
        )?;
        manual(
            &path,
            None,
            first_midnight - 20_000,
            first_midnight + 3 * minute,
        )?;
        manual(
            &path,
            None,
            first_midnight + 20_000,
            first_midnight + 40_000,
        )?;
        let mut selection = ReportInput {
            from_date: "2009-10-31".into(),
            through_date: "2009-10-31".into(),
            time_zone: "America/St_Johns".into(),
            project_ids: vec![project.id.to_string()],
        };
        let (previous, scope) = generate_catalog_report_with_details(&path, &selection)?;
        assert_eq!(previous.actual_time, "00:02:30");
        assert_eq!(previous.projects[0].time, "00:02:30");
        assert_eq!(previous.days[0].actual_time, "00:02:30");
        assert_eq!(previous.unassigned_count, 1);
        let details = serde_json::to_value(read_report_history(&path, None, &scope)?)?;
        let details = details["rows"]
            .as_array()
            .ok_or("試験集計の明細がありません。")?;
        assert_eq!(details.len(), 3);
        assert_eq!(details[1]["id"], crossing.id.to_string());
        assert_eq!(details[1]["started_at"], "2009-10-31 23:01:00 -03:30");
        assert_eq!(details[1]["duration"], "00:01:00");
        assert_eq!(details[2]["id"], crossing.id.to_string());
        assert_eq!(details[2]["ended_at"], "2009-11-01 00:00:00 -02:30");
        assert_eq!(details[2]["duration"], "00:00:30");
        let csv_file = directory.path().join("試験集計.csv");
        export_csv_new(&csv_file, &previous)?;
        let rows = csv::Reader::from_path(csv_file)?
            .records()
            .collect::<csv::Result<Vec<_>>>()?;
        assert_eq!(rows[0].get(5), Some("00:02:30"));
        assert_eq!(rows[1].get(5), Some("00:02:30"));

        selection.through_date = "2009-11-01".into();
        let (both, both_scope) = generate_catalog_report_with_details(&path, &selection)?;
        assert_eq!(both.actual_time, "00:04:30");
        assert_eq!(both.projects[0].time, "00:04:45");
        assert_eq!(both.days[0].actual_time, "00:02:30");
        assert_eq!(both.days[1].actual_time, "00:02:00");
        assert_eq!(both.unassigned_count, 2);
        let october =
            read_report_day(&path, "2009-10-31", &both_scope)?.ok_or("月末が失効しました。")?;
        let november =
            read_report_day(&path, "2009-11-01", &both_scope)?.ok_or("月初が失効しました。")?;
        assert_eq!(october.actual_time, both.days[0].actual_time);
        assert_eq!(october.intervals.len(), 3);
        assert_eq!(october.intervals[0].end, "24:00:00");
        assert_eq!(october.intervals[1].start, "23:01:00");
        assert_eq!(november.actual_time, both.days[1].actual_time);
        assert_eq!(november.intervals.len(), 2);
        assert_eq!(november.intervals[0].end, "00:01:00");
        assert_eq!(november.intervals[0].end_offset, "-02:30");
        assert_eq!(november.intervals[1].start_offset, "-03:30");

        selection.from_date = selection.through_date.clone();
        let (next, scope) = generate_catalog_report_with_details(&path, &selection)?;
        assert_eq!(next.actual_time, "00:02:00");
        assert_eq!(next.projects[0].time, "00:02:15");
        assert_eq!(next.days[0].actual_time, "00:02:00");
        assert_eq!(next.unassigned_count, 2);
        let details = serde_json::to_value(read_report_history(&path, None, &scope)?)?;
        let details = details["rows"]
            .as_array()
            .ok_or("試験集計の明細がありません。")?;
        assert_eq!(details.len(), 3);
        assert_eq!(details[2]["id"], crossing.id.to_string());
        assert_eq!(details[2]["started_at"], "2009-11-01 00:00:00 -02:30");
        assert_eq!(details[2]["duration"], "00:01:00");
        assert!(CatalogRecording::list(&path)?.contains(&crossing));

        selection.from_date = "2009-10-31".into();
        selection.through_date = selection.from_date.clone();
        for _ in 0..25 {
            manual(
                &path,
                Some(project.id),
                crossing.started_at_utc_ms,
                crossing.ended_at_utc_ms,
            )?;
        }
        let (_, scope) = generate_catalog_report_with_details(&path, &selection)?;
        let read_page = |before| {
            CatalogRecording::report_history(
                &path,
                before,
                &scope.ranges,
                &scope.project_ids,
                &scope.generation,
            )
        };
        let first = read_page(None)?.ok_or("試験明細の1ページ目がありません。")?;
        let last = read_page(first.next)?.ok_or("試験明細の2ページ目がありません。")?;
        assert_eq!(first.records.len(), 50);
        assert_eq!(last.records.len(), 3);
        assert!(last.next.is_none());
        let crossing_starts: Vec<_> = first
            .records
            .iter()
            .chain(&last.records)
            .filter(|record| record.entry.id == crossing.id)
            .map(|record| record.entry.started_at_utc_ms)
            .collect();
        assert_eq!(
            crossing_starts,
            [first_midnight + minute, first_midnight - 30_000]
        );
        Ok(())
    }

    /// v1からv4までの旧版を、移行せずに集計し、保存済みの案件名を取得する。
    #[test]
    fn reads_legacy_catalogs_without_migrating_or_recovering()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(include_str!("../migrations/catalog/001_initial.sql"))?;
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        connection.pragma_update(None, "user_version", 1_i64)?;
        connection.execute(
            "INSERT INTO project VALUES (9007199254740993, '架空の終了案件', 'finished', 0)",
            [],
        )?;
        let selection = input(&[9_007_199_254_740_993]);
        let initial = generate_catalog_report(&path, &selection)?;
        assert_eq!(initial.projects[0].time, "00:00:00");
        assert_eq!(
            report_projects(&path)?,
            [ReportProject {
                id: "9007199254740993".into(),
                name: "架空の終了案件".into()
            }]
        );
        assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, 1));

        for (version, migration) in [
            (
                2_i64,
                include_str!("../migrations/catalog/002_auto_recording.sql"),
            ),
            (
                3_i64,
                include_str!("../migrations/catalog/003_recording_edits.sql"),
            ),
            (
                4_i64,
                include_str!("../migrations/catalog/004_recording_deletion.sql"),
            ),
        ] {
            connection.execute_batch(migration)?;
            connection.pragma_update(None, "user_version", version)?;
            if version == 2 {
                let start = start_ms();
                connection.execute(
                    "INSERT INTO recording_entry (id, source, target_key, project_id, started_at_utc_ms, ended_at_utc_ms)
                     VALUES (1, 'chrome', 'docs:Example', 9007199254740993, ?1, ?2)",
                    params![start, start + 1000],
                )?;
                connection.execute(
                    "INSERT INTO recording_checkpoint (id, source, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms)
                     VALUES (2, 'terminal', 'unconfirmed_directory', ?1, ?2)",
                    params![start, start + 1200],
                )?;
            }
            if version == 4 {
                connection.execute(
                    "UPDATE recording_entry SET deleted_at_utc_ms = ended_at_utc_ms",
                    [],
                )?;
            }
            let report = generate_catalog_report(&path, &selection)?;
            assert_eq!(
                report.actual_time,
                if version == 4 { "00:00:00" } else { "00:00:01" }
            );
            assert_eq!(report.unassigned_count, 0);
            assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, version));
        }
        let pending: i64 =
            connection.query_row("SELECT COUNT(*) FROM recording_checkpoint", [], |row| {
                row.get(0)
            })?;
        assert_eq!(pending, 1);
        Ok(())
    }

    /// 未作成DBを読み取り時に作らず、同日を許可し、不正な期間・タイムゾーンを拒否する。
    #[test]
    fn validates_the_inclusive_range_and_keeps_missing_database_empty()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut selection = input(&[]);
        selection.through_date = selection.from_date.clone();
        assert_eq!(generate_catalog_report(&path, &selection)?.days.len(), 1);
        assert!(report_projects(&path)?.is_empty());
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);

        selection.through_date = "2026-01-15".into();
        assert_eq!(
            generate_catalog_report(&path, &selection).err(),
            Some("集計の終了日は開始日以降に指定してください。")
        );
        selection.through_date = "2026-02-31".into();
        assert!(generate_catalog_report(&path, &selection).is_err());
        assert!(parse_report_time_zone("JST+09:00").is_err());
        assert_eq!(std::fs::read_dir(directory.path())?.count(), 0);
        Ok(())
    }
}
