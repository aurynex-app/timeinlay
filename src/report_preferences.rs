//! 集計タイムゾーンと無操作の閾値を、端末の案件DBに保存する。

use std::path::Path;

use chrono_tz::Tz;
use rusqlite::{Connection, Error, OptionalExtension, TransactionBehavior};
use serde::Serialize;

pub use crate::input_activity::{DEFAULT_IDLE_THRESHOLD_SECONDS, MAX_IDLE_THRESHOLD_SECONDS};
use crate::projects::{APPLICATION_ID, ProjectCatalog, SCHEMA_VERSION, schema_identity};
use crate::recordings::read_only_connection;
use crate::report_catalog::parse_report_time_zone;

const PREFERENCE_ERROR: &str = "集計タイムゾーンの設定を保存・参照できませんでした。";
const SETTINGS_ERROR: &str = "アプリ設定を保存・参照できませんでした。";
const IDLE_READ_ERROR: &str = "無操作の閾値を読み取れませんでした。";
const INVALID_IDLE_THRESHOLD: &str = "無操作の閾値は1秒以上2,147,483秒以下で指定してください。";

/// 保存済みの集計タイムゾーンと、入力を待つ時間の秒数。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ApplicationSettings {
    pub time_zone: String,
    pub idle_threshold_seconds: u32,
}

/// 指定候補を使って未設定の集計タイムゾーンを初期化し、現在の設定を返す。
pub fn load_application_settings(
    path: &Path,
    initial_time_zone: &str,
) -> Result<ApplicationSettings, &'static str> {
    let initial = initial_zone(initial_time_zone);
    let mut connection = ProjectCatalog::open(path)
        .map_err(|_| SETTINGS_ERROR)?
        .into_connection();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| SETTINGS_ERROR)?;
    initialize_time_zone(&transaction, initial).map_err(|_| SETTINGS_ERROR)?;
    let settings = read_settings(&transaction).map_err(|_| SETTINGS_ERROR)?;
    transaction.commit().map_err(|_| SETTINGS_ERROR)?;
    Ok(settings)
}

/// タイムゾーンと指定された閾値を同じトランザクションで保存し、確定した値を返す。
pub fn save_application_settings(
    path: &Path,
    time_zone: &str,
    idle_threshold_seconds: Option<u32>,
) -> Result<ApplicationSettings, &'static str> {
    let time_zone = parse_report_time_zone(time_zone)?.name();
    if idle_threshold_seconds.is_some_and(|value| !valid_idle_threshold(value)) {
        return Err(INVALID_IDLE_THRESHOLD);
    }

    let mut connection = ProjectCatalog::open(path)
        .map_err(|_| SETTINGS_ERROR)?
        .into_connection();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| SETTINGS_ERROR)?;
    save_time_zone(&transaction, time_zone).map_err(|_| SETTINGS_ERROR)?;
    if let Some(seconds) = idle_threshold_seconds {
        let changed = transaction
            .execute(
                "UPDATE tracking_preference SET idle_threshold_seconds = ?1 WHERE slot = 1",
                [i64::from(seconds)],
            )
            .map_err(|_| SETTINGS_ERROR)?;
        if changed != 1 {
            return Err(SETTINGS_ERROR);
        }
    }
    let settings = read_settings(&transaction).map_err(|_| SETTINGS_ERROR)?;
    transaction.commit().map_err(|_| SETTINGS_ERROR)?;
    Ok(settings)
}

/// 計測開始時にDBを変更せずに閾値を読み、設定のない旧版や未作成DBなら初期値を返す。
pub fn read_idle_threshold_seconds(path: &Path) -> Result<u32, &'static str> {
    let Some(mut connection) = read_only_connection(path).map_err(|_| IDLE_READ_ERROR)? else {
        return Ok(DEFAULT_IDLE_THRESHOLD_SECONDS);
    };
    let transaction = connection.transaction().map_err(|_| IDLE_READ_ERROR)?;
    match schema_identity(&transaction).map_err(|_| IDLE_READ_ERROR)? {
        (APPLICATION_ID, 1..=5) => Ok(DEFAULT_IDLE_THRESHOLD_SECONDS),
        (APPLICATION_ID, 6..=SCHEMA_VERSION) => {
            read_idle_threshold(&transaction).map_err(|_| IDLE_READ_ERROR)
        }
        _ => Err(IDLE_READ_ERROR),
    }
}

/// DBを作成・更新せず、履歴の表示と編集に使う保存済みのタイムゾーンを取得する。
pub(crate) fn read_saved_report_time_zone(path: &Path) -> Result<Tz, &'static str> {
    let Some(mut connection) = read_only_connection(path).map_err(|_| PREFERENCE_ERROR)? else {
        return Ok(chrono_tz::UTC);
    };
    let transaction = connection.transaction().map_err(|_| PREFERENCE_ERROR)?;
    match schema_identity(&transaction).map_err(|_| PREFERENCE_ERROR)? {
        (APPLICATION_ID, 1..=4) => Ok(chrono_tz::UTC),
        (APPLICATION_ID, 5..=SCHEMA_VERSION) => {
            let saved = read_time_zone(&transaction)
                .optional()
                .map_err(|_| PREFERENCE_ERROR)?;
            parse_report_time_zone(saved.as_deref().unwrap_or("UTC"))
        }
        _ => Err(PREFERENCE_ERROR),
    }
}

/// 最初の集計で端末のタイムゾーンを保存し、以後は保存済みの値を返す。
pub fn load_report_time_zone(path: &Path, initial_time_zone: &str) -> Result<String, &'static str> {
    let initial = initial_zone(initial_time_zone);
    let catalog = ProjectCatalog::open(path).map_err(|_| PREFERENCE_ERROR)?;
    let connection = catalog.into_connection();
    initialize_time_zone(&connection, initial).map_err(|_| PREFERENCE_ERROR)?;
    read_time_zone(&connection).map_err(|_| PREFERENCE_ERROR)
}

/// 利用者が集計に適用した有効なタイムゾーンを、次回の初期表示に使えるよう保存する。
pub fn save_report_time_zone(path: &Path, time_zone: &str) -> Result<(), &'static str> {
    let time_zone = parse_report_time_zone(time_zone)?.name();
    let connection = ProjectCatalog::open(path)
        .map_err(|_| PREFERENCE_ERROR)?
        .into_connection();
    save_time_zone(&connection, time_zone).map_err(|_| PREFERENCE_ERROR)?;
    Ok(())
}

/// 最初のタイムゾーン候補を検証し、取得できない場合はUTCを使う。
pub(crate) fn initial_zone(candidate: &str) -> &'static str {
    parse_report_time_zone(candidate).map_or("UTC", |zone| zone.name())
}

/// 設定が存在しない場合に、タイムゾーンの初期値を保存する。
pub(crate) fn initialize_time_zone(
    connection: &Connection,
    initial: &str,
) -> rusqlite::Result<usize> {
    connection.execute(
        "INSERT INTO report_preference (slot, time_zone) VALUES (1, ?1)
         ON CONFLICT(slot) DO NOTHING",
        [initial],
    )
}

/// 利用者が指定したタイムゾーンを、集計と設定で共通の行へ保存する。
fn save_time_zone(connection: &Connection, time_zone: &str) -> rusqlite::Result<usize> {
    connection.execute(
        "INSERT INTO report_preference (slot, time_zone) VALUES (1, ?1)
         ON CONFLICT(slot) DO UPDATE SET time_zone = excluded.time_zone
         WHERE report_preference.time_zone <> excluded.time_zone",
        [time_zone],
    )
}

/// SQLiteに保存済みのタイムゾーンを読み取る。
fn read_time_zone(connection: &Connection) -> rusqlite::Result<String> {
    connection.query_row(
        "SELECT time_zone FROM report_preference WHERE slot = 1",
        [],
        |row| row.get(0),
    )
}

/// ミリ秒に換算して比較できる正の秒数を検証する。
fn valid_idle_threshold(seconds: u32) -> bool {
    (1..=MAX_IDLE_THRESHOLD_SECONDS).contains(&seconds)
}

/// 現在のDBから無操作の閾値を読み、列の型と数値の範囲を確認する。
fn read_idle_threshold(connection: &Connection) -> rusqlite::Result<u32> {
    let seconds: i64 = connection.query_row(
        "SELECT idle_threshold_seconds FROM tracking_preference WHERE slot = 1",
        [],
        |row| row.get(0),
    )?;
    u32::try_from(seconds)
        .ok()
        .filter(|seconds| valid_idle_threshold(*seconds))
        .ok_or(Error::IntegralValueOutOfRange(0, seconds))
}

/// 同じ時点の2つの設定を読み、タイムゾーンの保存値も検証する。
fn read_settings(connection: &Connection) -> rusqlite::Result<ApplicationSettings> {
    let time_zone = read_time_zone(connection)?;
    if parse_report_time_zone(&time_zone).is_err() {
        return Err(Error::InvalidQuery);
    }
    Ok(ApplicationSettings {
        time_zone,
        idle_threshold_seconds: read_idle_threshold(connection)?,
    })
}

#[cfg(test)]
mod tests {
    //! 端末のタイムゾーンを最初に保存し、次回は利用者の設定を保持することを確認する。

    use super::*;

    /// 起動時の候補が変わっても設定を保持し、不正な値は保存しない。
    #[test]
    fn retains_the_saved_zone_across_reopenings() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        assert_eq!(load_report_time_zone(&path, "Asia/Tokyo")?, "Asia/Tokyo");
        assert_eq!(
            load_report_time_zone(&path, "America/New_York")?,
            "Asia/Tokyo"
        );
        save_report_time_zone(&path, "Europe/Paris")?;
        assert!(save_report_time_zone(&path, "Invalid/Time_Zone").is_err());
        assert_eq!(load_report_time_zone(&path, "UTC")?, "Europe/Paris");
        assert_eq!(
            load_report_time_zone(&directory.path().join("empty.sqlite3"), "Invalid/Time_Zone")?,
            "UTC"
        );
        Ok(())
    }

    /// 旧版と未作成DBを読み取るだけなら、5秒を返してDBを作成・移行しない。
    #[test]
    fn read_only_defaults_for_missing_and_legacy_catalogs() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        assert_eq!(read_idle_threshold_seconds(&path)?, 5);
        assert!(!path.exists());

        let connection = Connection::open(&path)?;
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        let migrations = [
            include_str!("../migrations/catalog/001_initial.sql"),
            include_str!("../migrations/catalog/002_auto_recording.sql"),
            include_str!("../migrations/catalog/003_recording_edits.sql"),
            include_str!("../migrations/catalog/004_recording_deletion.sql"),
            include_str!("../migrations/catalog/005_report_preference.sql"),
        ];
        for (version, migration) in (1_i64..=5).zip(migrations) {
            connection.execute_batch(migration)?;
            connection.pragma_update(None, "user_version", version)?;
            assert_eq!(read_idle_threshold_seconds(&path)?, 5);
            assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, version));
        }
        connection.execute("INSERT INTO report_preference VALUES (1, 'Asia/Tokyo')", [])?;
        assert_eq!(read_idle_threshold_seconds(&path)?, 5);
        assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, 5));

        let initial = load_application_settings(&path, "America/New_York")?;
        assert_eq!(initial.time_zone, "Asia/Tokyo");
        assert_eq!(initial.idle_threshold_seconds, 5);
        assert_eq!(
            schema_identity(&connection)?,
            (APPLICATION_ID, SCHEMA_VERSION)
        );
        let changed = save_application_settings(&path, "Europe/Paris", Some(30))?;
        assert_eq!(changed.time_zone, "Europe/Paris");
        assert_eq!(read_idle_threshold_seconds(&path)?, 30);
        assert_eq!(load_report_time_zone(&path, "UTC")?, "Europe/Paris");
        let zone_only = save_application_settings(&path, "UTC", None)?;
        assert_eq!(zone_only.time_zone, "UTC");
        assert_eq!(zone_only.idle_threshold_seconds, 30);
        save_report_time_zone(&path, "Asia/Tokyo")?;
        assert_eq!(
            load_application_settings(&path, "UTC")?.time_zone,
            "Asia/Tokyo"
        );
        assert_eq!(read_idle_threshold_seconds(&path)?, 30);
        Ok(())
    }

    /// 値の検証エラーや後から起きたSQLiteエラーでも、先に処理した設定を変更しない。
    #[test]
    fn stores_both_settings_atomically() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let original = save_application_settings(&path, "Asia/Tokyo", Some(1))?;
        assert!(save_application_settings(&path, "Wrong/Zone", Some(30)).is_err());
        assert_eq!(
            save_application_settings(&path, "Europe/Paris", Some(0)),
            Err(INVALID_IDLE_THRESHOLD)
        );
        assert_eq!(
            save_application_settings(&path, "Europe/Paris", Some(MAX_IDLE_THRESHOLD_SECONDS + 1)),
            Err(INVALID_IDLE_THRESHOLD)
        );
        assert_eq!(load_application_settings(&path, "UTC")?, original);

        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER reject_tracking_update AFTER UPDATE ON tracking_preference
             BEGIN SELECT RAISE(FAIL, '試験用の設定保存エラー'); END;",
        )?;
        assert_eq!(
            save_application_settings(&path, "Europe/Paris", Some(30)),
            Err(SETTINGS_ERROR)
        );
        assert_eq!(load_application_settings(&path, "UTC")?, original);
        connection.execute_batch("DROP TRIGGER reject_tracking_update;")?;
        assert_eq!(
            save_application_settings(&path, "Europe/Paris", Some(MAX_IDLE_THRESHOLD_SECONDS))?
                .idle_threshold_seconds,
            MAX_IDLE_THRESHOLD_SECONDS
        );
        Ok(())
    }

    /// 設定が破損している場合は取得エラーにし、タイムゾーンの更新にも反映させない。
    #[test]
    fn rejects_corrupt_tracking_rows_and_unrelated_databases()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        load_application_settings(&path, "Asia/Tokyo")?;
        let connection = Connection::open(&path)?;
        let fractional =
            "UPDATE tracking_preference SET idle_threshold_seconds = 2.5 WHERE slot = 1";
        assert!(connection.execute(fractional, []).is_err());
        connection.pragma_update(None, "ignore_check_constraints", true)?;
        connection.execute(fractional, [])?;
        assert_eq!(read_idle_threshold_seconds(&path), Err(IDLE_READ_ERROR));
        connection.execute("DELETE FROM tracking_preference", [])?;
        assert_eq!(read_idle_threshold_seconds(&path), Err(IDLE_READ_ERROR));
        assert_eq!(
            save_application_settings(&path, "Europe/Paris", None),
            Err(SETTINGS_ERROR)
        );
        assert_eq!(load_report_time_zone(&path, "UTC")?, "Asia/Tokyo");

        let unrelated = directory.path().join("different.sqlite3");
        Connection::open(&unrelated)?.execute_batch("CREATE TABLE unrelated (id INT);")?;
        assert_eq!(
            read_idle_threshold_seconds(&unrelated),
            Err(IDLE_READ_ERROR)
        );
        Ok(())
    }
}
