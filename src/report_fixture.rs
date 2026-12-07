//! 集計の受入用に、架空の確定記録から試験集計を作る。

use chrono::{DateTime, NaiveDate};
use rusqlite::{Connection, params};

use crate::report::{Project, Report, WorkEntry, summarize};
pub use crate::report_csv::export_csv_new;

/// 独立したインメモリ DB の確定記録から、日またぎの試験集計を作る。
pub fn generate_fixture_report() -> Result<Report, &'static str> {
    let database = fixture_database()?;
    let (projects, entries) =
        read_confirmed(&database).map_err(|_| "試験記録を読み取れませんでした。")?;
    let from =
        NaiveDate::from_ymd_opt(2026, 1, 16).ok_or("試験の開始日を設定できませんでした。")?;
    let end = NaiveDate::from_ymd_opt(2026, 1, 18).ok_or("試験の終了日を設定できませんでした。")?;
    summarize(&entries, &projects, from, end, chrono_tz::Asia::Tokyo)
}

/// 試験で使う2案件と、その自動・手動の確定記録を保存する。
fn fixture_database() -> Result<Connection, &'static str> {
    let setup_error = "集計の試験データを用意できませんでした。";
    let database = Connection::open_in_memory().map_err(|_| setup_error)?;
    database
        .execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE project (
                id INTEGER PRIMARY KEY,
                name TEXT NOT NULL
             );
             CREATE TABLE confirmed_entry (
                id INTEGER PRIMARY KEY,
                project_id INTEGER REFERENCES project (id),
                origin TEXT NOT NULL CHECK (origin IN ('automatic', 'manual')),
                started_at_utc_ms INTEGER NOT NULL,
                ended_at_utc_ms INTEGER NOT NULL CHECK (ended_at_utc_ms > started_at_utc_ms),
                deleted_at_utc_ms INTEGER
             );
             INSERT INTO project VALUES (1, '試験案件 A'), (2, '試験案件 B');",
        )
        .map_err(|_| setup_error)?;
    for (project, origin, start, end) in [
        (
            1,
            "automatic",
            "2026-01-16T23:58:00+09:00",
            "2026-01-17T00:04:00+09:00",
        ),
        (
            2,
            "manual",
            "2026-01-17T00:01:00+09:00",
            "2026-01-17T00:03:00+09:00",
        ),
    ] {
        let start = DateTime::parse_from_rfc3339(start).map_err(|_| setup_error)?;
        let end = DateTime::parse_from_rfc3339(end).map_err(|_| setup_error)?;
        database
            .execute(
                "INSERT INTO confirmed_entry (project_id, origin, started_at_utc_ms, ended_at_utc_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![project, origin, start.timestamp_millis(), end.timestamp_millis()],
            )
            .map_err(|_| setup_error)?;
    }
    Ok(database)
}

/// 集計対象の案件と、未削除かつ案件に割り当てられた確定記録を読む。
fn read_confirmed(database: &Connection) -> rusqlite::Result<(Vec<Project>, Vec<WorkEntry>)> {
    let mut projects = database.prepare("SELECT id, name FROM project ORDER BY id")?;
    let projects = projects
        .query_map([], |row| {
            Ok(Project {
                id: row.get(0)?,
                name: row.get(1)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let mut entries = database.prepare(
        "SELECT project_id, started_at_utc_ms, ended_at_utc_ms
         FROM confirmed_entry
         WHERE deleted_at_utc_ms IS NULL AND project_id IS NOT NULL",
    )?;
    let entries = entries
        .query_map([], |row| {
            Ok(WorkEntry {
                project_id: row.get(0)?,
                started_at_utc_ms: row.get(1)?,
                ended_at_utc_ms: row.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok((projects, entries))
}

#[cfg(test)]
mod tests {
    //! SQLite の試験データを使い、暦日別の表示と期間 CSV を照合する。

    use super::*;
    use std::fs;

    /// 日またぎと重複を含む報告を保存し、期間表示と CSV の値が一致することを確認する。
    #[test]
    fn fixture_display_matches_csv() -> Result<(), Box<dyn std::error::Error>> {
        let report = generate_fixture_report()?;
        assert_eq!(report.projects[0].time, "00:06:00");
        assert_eq!(report.projects[1].time, "00:02:00");
        assert_eq!(report.days[0].actual_time, "00:02:00");
        assert_eq!(report.days[1].actual_time, "00:04:00");
        assert_eq!(report.actual_time, "00:06:00");

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("試験集計.csv");
        export_csv_new(&path, &report)?;
        let saved = fs::read(&path)?;
        assert!(saved.starts_with(b"\xEF\xBB\xBF"));
        let mut reader = csv::Reader::from_reader(saved.as_slice());
        assert_eq!(reader.headers()?.get(0), Some("開始日"));
        let rows = reader.into_records().collect::<csv::Result<Vec<_>>>()?;
        assert_eq!(rows.len(), 3);
        for (project, row) in report.projects.iter().zip(&rows) {
            assert_eq!(row.get(3), Some("案件別工数"));
            assert_eq!(row.get(4), Some(project.name.as_str()));
            assert_eq!(row.get(5), Some(project.time.as_str()));
        }
        assert_eq!(rows[2].get(3), Some("実作業時間"));
        assert_eq!(rows[2].get(5), Some(report.actual_time.as_str()));
        assert!(export_csv_new(&path, &report).is_err());
        assert_eq!(fs::read(&path)?, saved);
        Ok(())
    }
}
