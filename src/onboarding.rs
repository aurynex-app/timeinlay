//! 初回設定の完了を端末の案件DBに保存し、旧版の利用状況を考慮して初期表示を決める。

use std::path::Path;

use rusqlite::{Connection, Error, TransactionBehavior};

use crate::input_activity::DEFAULT_IDLE_THRESHOLD_SECONDS;
use crate::projects::{APPLICATION_ID, ProjectCatalog, SCHEMA_VERSION, schema_identity};
use crate::recordings::read_only_connection;

pub(crate) const SETUP_SCHEMA_VERSION: i64 = 8;
const SETUP_MIGRATION: &str = include_str!("../migrations/catalog/008_setup_state.sql");
const READ_ERROR: &str = "初回設定の完了状態を確認できませんでした。";
const SAVE_ERROR: &str = "初回設定の完了を保存できませんでした。もう一度お試しください。";

/// 保存先を作成・移行せず、現在の初回設定の完了状態を読み取る。
pub fn read_setup_completed(path: &Path) -> Result<bool, &'static str> {
    let Some(mut connection) = read_only_connection(path).map_err(|_| READ_ERROR)? else {
        return Ok(false);
    };
    let transaction = connection.transaction().map_err(|_| READ_ERROR)?;
    let identity = schema_identity(&transaction).map_err(|_| READ_ERROR)?;
    match identity {
        (APPLICATION_ID, SETUP_SCHEMA_VERSION..=SCHEMA_VERSION) => {
            read_explicit_completion(&transaction).map_err(|_| READ_ERROR)
        }
        (APPLICATION_ID, version @ 1..SETUP_SCHEMA_VERSION) => {
            read_legacy_completion(&transaction, version).map_err(|_| READ_ERROR)
        }
        (0, 0) => {
            let has_schema: bool = transaction
                .query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema)", [], |row| {
                    row.get(0)
                })
                .map_err(|_| READ_ERROR)?;
            if has_schema {
                Err(READ_ERROR)
            } else {
                Ok(false)
            }
        }
        _ => Err(READ_ERROR),
    }
}

/// 完了操作を保存する。完了済みの状態では更新せず、確定した場合だけ成功を返す。
pub fn complete_setup(path: &Path) -> Result<(), &'static str> {
    complete_setup_with_time_zone(path, "UTC")
}

/// 初回設定の完了とOSの集計タイムゾーンの初期値を同じ操作で確定する。
pub fn complete_setup_with_time_zone(
    path: &Path,
    initial_time_zone: &str,
) -> Result<(), &'static str> {
    let mut connection = ProjectCatalog::open(path)
        .map_err(|_| SAVE_ERROR)?
        .into_connection();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|_| SAVE_ERROR)?;
    crate::report_preferences::initialize_time_zone(
        &transaction,
        crate::report_preferences::initial_zone(initial_time_zone),
    )
    .map_err(|_| SAVE_ERROR)?;
    transaction
        .execute(
            "UPDATE setup_state SET completed = 1 WHERE slot = 1 AND completed = 0",
            [],
        )
        .map_err(|_| SAVE_ERROR)?;
    if !read_explicit_completion(&transaction).map_err(|_| SAVE_ERROR)? {
        return Err(SAVE_ERROR);
    }
    transaction.commit().map_err(|_| SAVE_ERROR)
}

/// 既存データを利用していた旧版の状態を、新しい完了行へ移行する。
pub(crate) fn migrate_setup_state(connection: &Connection, version: i64) -> rusqlite::Result<()> {
    let completed = version > 0 && read_legacy_completion(connection, version)?;
    connection.execute_batch(SETUP_MIGRATION)?;
    connection.execute(
        "INSERT INTO setup_state (slot, completed) VALUES (1, ?1)",
        [completed],
    )?;
    Ok(())
}

/// 初回設定機能の追加前に、このDBで実際に使われていた案件・記録・設定を調べる。
fn read_legacy_completion(connection: &Connection, version: i64) -> rusqlite::Result<bool> {
    let mut query = String::from("SELECT EXISTS (SELECT 1 FROM project)");
    if version >= 2 {
        query.push_str(" OR EXISTS (SELECT 1 FROM recording_entry)");
        query.push_str(" OR EXISTS (SELECT 1 FROM recording_checkpoint)");
    }
    if version >= 5 {
        // 当時は、初期値として保存したタイムゾーンも明示的な設定と同じ行に保存された。
        query.push_str(" OR EXISTS (SELECT 1 FROM report_preference)");
    }
    if version >= 6 {
        query.push_str(
            " OR EXISTS (SELECT 1 FROM tracking_preference WHERE idle_threshold_seconds <> ?1)",
        );
        connection.query_row(&query, [DEFAULT_IDLE_THRESHOLD_SECONDS], |row| row.get(0))
    } else {
        connection.query_row(&query, [], |row| row.get(0))
    }
}

/// 新しいDBでは保存済みの完了行だけを採用する。
fn read_explicit_completion(connection: &Connection) -> rusqlite::Result<bool> {
    let completed: i64 = connection.query_row(
        "SELECT completed FROM setup_state WHERE slot = 1",
        [],
        |row| row.get(0),
    )?;
    match completed {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(Error::IntegralValueOutOfRange(0, completed)),
    }
}

#[cfg(test)]
mod tests {
    //! 一時DBで、旧版の利用状況と明示的な完了操作の移行・再起動時の読み取りを検証する。

    use std::fs;

    use crate::projects::{ProjectInput, ProjectStatus};
    use crate::recordings::CatalogRecording;
    use crate::report_preferences::{load_application_settings, save_application_settings};

    use super::*;

    const LEGACY_MIGRATIONS: [&str; 7] = [
        include_str!("../migrations/catalog/001_initial.sql"),
        include_str!("../migrations/catalog/002_auto_recording.sql"),
        include_str!("../migrations/catalog/003_recording_edits.sql"),
        include_str!("../migrations/catalog/004_recording_deletion.sql"),
        include_str!("../migrations/catalog/005_report_preference.sql"),
        include_str!("../migrations/catalog/006_tracking_preference.sql"),
        include_str!("../migrations/catalog/007_recording_control.sql"),
    ];

    /// 指定版までの旧スキーマを構築する。現行版への移行処理は通さない。
    fn create_legacy_catalog(path: &Path, version: usize) -> rusqlite::Result<Connection> {
        let connection = Connection::open(path)?;
        for migration in LEGACY_MIGRATIONS.iter().take(version) {
            connection.execute_batch(migration)?;
        }
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        connection.pragma_update(None, "user_version", version as i64)?;
        Ok(connection)
    }

    /// 現行版で案件や設定を入力しても、完了操作をするまで初回設定の入口を維持する。
    #[test]
    fn new_catalog_requires_explicit_completion_across_reopens()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("catalog.sqlite3");
        assert!(!read_setup_completed(&path)?);
        assert!(!path.exists());

        assert_eq!(
            load_application_settings(&path, "Europe/Paris")?.time_zone,
            "Europe/Paris"
        );
        assert!(path.exists());
        assert!(!read_setup_completed(&path)?);

        let mut catalog = ProjectCatalog::open(&path)?;
        catalog.save_project(ProjectInput {
            id: None,
            name: "試験用の案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        save_application_settings(&path, "Asia/Tokyo", Some(20))?;
        drop(catalog);

        assert!(!read_setup_completed(&path)?);
        assert_eq!(ProjectCatalog::open(&path)?.snapshot()?.projects.len(), 1);
        assert_eq!(
            load_application_settings(&path, "UTC")?.idle_threshold_seconds,
            20
        );
        complete_setup(&path)?;
        assert!(read_setup_completed(&path)?);
        let before = fs::read(&path)?;
        complete_setup(&path)?;
        assert_eq!(fs::read(&path)?, before);
        assert!(read_setup_completed(&path)?);
        Ok(())
    }

    /// 自動作成される既定行だけの旧版DBは、参照時も移行後も設定未完了として扱う。
    #[test]
    fn empty_legacy_catalogs_remain_incomplete() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        for version in 1..=LEGACY_MIGRATIONS.len() {
            let path = dir.path().join(format!("catalog-{version}.sqlite3"));
            drop(create_legacy_catalog(&path, version)?);
            let before = fs::read(&path)?;
            assert!(!read_setup_completed(&path)?);
            assert_eq!(fs::read(&path)?, before);
            let catalog = ProjectCatalog::open(&path)?;
            assert_eq!(
                schema_identity(&catalog.into_connection())?,
                (APPLICATION_ID, SCHEMA_VERSION)
            );
            assert!(!read_setup_completed(&path)?);
        }
        Ok(())
    }

    /// 案件・作業区間・設定のいずれかを使っていた旧版の判定を、移行後も維持する。
    #[test]
    fn used_legacy_catalogs_migrate_as_completed() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let examples = [
            (1, "INSERT INTO project (name, status, tracking_enabled) VALUES ('試験用', 'ongoing', 0)"),
            (2, "INSERT INTO recording_entry (id, source, unassigned_reason, started_at_utc_ms, ended_at_utc_ms)
                 VALUES (1, 'terminal', 'unconfirmed_directory', 1000, 2000)"),
            (3, "INSERT INTO recording_checkpoint (source, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms)
                 VALUES ('terminal', 'unconfirmed_directory', 1000, 2000)"),
            (5, "INSERT INTO report_preference (slot, time_zone) VALUES (1, 'Asia/Tokyo')"),
            (7, "UPDATE tracking_preference SET idle_threshold_seconds = 30 WHERE slot = 1"),
        ];
        for (version, data) in examples {
            let path = dir.path().join(format!("used-{version}.sqlite3"));
            let connection = create_legacy_catalog(&path, version)?;
            connection.execute_batch(data)?;
            drop(connection);
            let before = fs::read(&path)?;
            assert!(read_setup_completed(&path)?);
            assert_eq!(fs::read(&path)?, before);

            let catalog = ProjectCatalog::open(&path)?;
            assert!(read_setup_completed(&path)?);
            let connection = catalog.into_connection();
            match version {
                1 => assert_eq!(
                    connection.query_row("SELECT name FROM project", [], |row| row
                        .get::<_, String>(0))?,
                    "試験用"
                ),
                2 => assert_eq!(CatalogRecording::list(&path)?[0].ended_at_utc_ms, 2_000),
                3 => assert_eq!(
                    connection.query_row(
                        "SELECT last_saved_at_utc_ms FROM recording_checkpoint",
                        [],
                        |row| row.get::<_, i64>(0)
                    )?,
                    2_000
                ),
                5 => assert_eq!(
                    load_application_settings(&path, "UTC")?.time_zone,
                    "Asia/Tokyo"
                ),
                7 => assert_eq!(
                    load_application_settings(&path, "UTC")?.idle_threshold_seconds,
                    30
                ),
                _ => unreachable!("旧版カタログの試験例は明示した版だけを使う"),
            }
        }
        Ok(())
    }

    /// 保存失敗時は未完了のままにし、競合のない状態での再実行を許す。
    #[test]
    fn completion_is_not_reported_before_successful_commit()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("catalog.sqlite3");
        let connection = ProjectCatalog::open(&path)?.into_connection();
        connection.execute_batch(
            "CREATE TRIGGER block_setup_completion AFTER UPDATE OF completed ON setup_state
             BEGIN SELECT RAISE(FAIL, '試験用の保存失敗'); END;",
        )?;
        assert_eq!(
            complete_setup_with_time_zone(&path, "Asia/Tokyo"),
            Err(SAVE_ERROR)
        );
        assert!(!read_setup_completed(&path)?);
        assert_eq!(
            connection.query_row("SELECT COUNT(*) FROM report_preference", [], |row| row
                .get::<_, i64>(0))?,
            0
        );
        connection.execute_batch("DROP TRIGGER block_setup_completion;")?;
        complete_setup_with_time_zone(&path, "Asia/Tokyo")?;
        assert!(read_setup_completed(&path)?);
        complete_setup_with_time_zone(&path, "America/New_York")?;
        assert_eq!(
            load_application_settings(&path, "UTC")?.time_zone,
            "Asia/Tokyo"
        );
        Ok(())
    }

    /// 新しい空のSQLiteファイルは未完了にし、異なるアプリや未来版のDBを変更しない。
    #[test]
    fn rejects_unrelated_or_newer_catalogs_without_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("unrelated.sqlite3");
        let connection = Connection::open(&path)?;
        assert!(!read_setup_completed(&path)?);
        connection.execute_batch("CREATE TABLE unrelated (id INTEGER)")?;
        let before = fs::read(&path)?;
        assert_eq!(read_setup_completed(&path), Err(READ_ERROR));
        assert_eq!(complete_setup(&path), Err(SAVE_ERROR));
        assert_eq!(fs::read(&path)?, before);

        let path = dir.path().join("newer.sqlite3");
        let connection = ProjectCatalog::open(&path)?.into_connection();
        connection.pragma_update(None, "user_version", SCHEMA_VERSION + 1)?;
        let before = fs::read(&path)?;
        assert_eq!(read_setup_completed(&path), Err(READ_ERROR));
        assert_eq!(complete_setup(&path), Err(SAVE_ERROR));
        assert_eq!(fs::read(&path)?, before);
        Ok(())
    }
}
