//! 同じ案件DBを使う計測に終了を要求し、途中保存が確定するまで待つ。

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use rusqlite::{Connection, Error, ErrorCode, OpenFlags, TransactionBehavior};

use crate::projects::{APPLICATION_ID, SCHEMA_VERSION, schema_identity};
use crate::recording_status::{
    LIVE_RECORDING_SOURCES, recording_session_lock_path, vscode_window_locks,
};
use crate::recordings::{read_only_connection, recording_lock_path};

const CONTROL_SCHEMA_VERSION: i64 = 7;
const CHECK_INTERVAL: Duration = Duration::from_millis(25);
const CONTROL_ERROR: &str = "プロジェクトの計測に終了を通知できませんでした。";
const TIMEOUT_ERROR: &str = "プロジェクトの計測が終了したことを確認できませんでした。";
const PENDING_ERROR: &str = "確定できていない区間があります。";
const LEGACY_ERROR: &str =
    "起動中の計測はアプリからの終了要求に対応していません。使用中の計測元で停止してください。";
const DESKTOP_PREFIX: &str = ".timeinlay-desktop-";

/// 本体が開いている間だけ、現在のアプリ起動に対応する使用権を保持する。
pub struct DesktopRecordingConnection {
    _lease: tempfile::NamedTempFile,
}

impl DesktopRecordingConnection {
    /// 案件DBを作成せず、接続できるアプリの起動世代を原子的に公開する。
    pub fn publish(path: &Path) -> io::Result<Self> {
        let marker = desktop_marker(path)?;
        let directory = marker.parent().ok_or(ErrorKind::InvalidInput)?;
        let previous = match desktop_generation(path) {
            Ok(previous) => previous,
            Err(error) if error.kind() == ErrorKind::InvalidData => None,
            Err(error) => return Err(error),
        };
        let lease = tempfile::Builder::new()
            .prefix(DESKTOP_PREFIX)
            .tempfile_in(directory)?;
        lease.as_file().lock()?;
        let name = lease
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(ErrorKind::InvalidData)?;
        let mut notification = tempfile::NamedTempFile::new_in(directory)?;
        notification.write_all(name.as_bytes())?;
        notification.persist(marker)?;
        if let Some(previous) = previous
            && !file_lock_is_busy(&previous).unwrap_or(true)
        {
            let _ = fs::remove_file(previous);
        }
        Ok(Self { _lease: lease })
    }
}

/// 現在のアプリ起動に接続し、プロセスの終了と起動し直しを区別する。
pub(crate) fn connect_desktop(path: &Path) -> io::Result<PathBuf> {
    let generation = desktop_generation(path)?.ok_or(ErrorKind::NotConnected)?;
    if file_lock_is_busy(&generation)? {
        Ok(generation)
    } else {
        Err(ErrorKind::NotConnected.into())
    }
}

/// 本体が未起動の場合だけ、起動時の自動接続を待てる状態とする。
pub fn desktop_waiting(path: &Path) -> io::Result<bool> {
    match connect_desktop(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == ErrorKind::NotConnected => Ok(true),
        Err(error) => Err(error),
    }
}

/// 接続したときのアプリがまだ使用権を保持しているかだけを確認する。
pub(crate) fn desktop_connected(generation: &Path) -> io::Result<bool> {
    file_lock_is_busy(generation)
}

/// 案件DBに対応する現在の起動世代の通知ファイルを取得する。
fn desktop_marker(path: &Path) -> io::Result<PathBuf> {
    let name = path.file_name().ok_or(ErrorKind::InvalidInput)?;
    let mut marker = name.to_os_string();
    marker.push(".desktop");
    Ok(path.with_file_name(marker))
}

/// 世代通知は同じディレクトリ内の専用ファイル名としてだけ使う。
fn desktop_generation(path: &Path) -> io::Result<Option<PathBuf>> {
    let marker = desktop_marker(path)?;
    let file = match File::open(&marker) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut name = String::new();
    file.take(128).read_to_string(&mut name)?;
    if name.strip_prefix(DESKTOP_PREFIX).is_some_and(|token| {
        !token.is_empty() && token.bytes().all(|byte| byte.is_ascii_alphanumeric())
    }) {
        Ok(Some(marker.with_file_name(name)))
    } else {
        Err(ErrorKind::InvalidData.into())
    }
}

/// アプリからの終了要求を区別する、案件DBごとの最新の世代を取得する。
pub(crate) fn stop_generation(connection: &Connection) -> rusqlite::Result<i64> {
    connection.query_row(
        "SELECT stop_generation FROM recording_control WHERE slot = 1",
        [],
        |row| row.get(0),
    )
}

/// 対象DBの計測だけに終了を要求し、使用権の解放と途中保存の確定を期限まで待つ。
pub fn stop_catalog_recording(path: &Path, timeout: Duration) -> Result<(), &'static str> {
    let deadline = Instant::now().checked_add(timeout).ok_or(TIMEOUT_ERROR)?;
    let Some(reader) = read_only_connection(path).map_err(control_error)? else {
        return Ok(());
    };
    if !recording_in_use(path)? {
        // 本体との接続が切れたことを先に検知し、計測側が使用権を解放している場合も確認する。
        return verify_finished(&reader, deadline);
    }

    set_busy_timeout(&reader, deadline)?;
    if catalog_version(&reader)? < CONTROL_SCHEMA_VERSION {
        return Err(LEGACY_ERROR);
    }
    let mut writer = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        .map_err(control_error)?;
    set_busy_timeout(&writer, deadline)?;
    let request = writer
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(control_error)?;
    if !recording_in_use(path)? {
        // トランザクションの取得を待つ間に終了した場合は、世代を更新せず確定を確認する。
        drop(request);
        return verify_finished(&reader, deadline);
    }
    if catalog_version(&request)? < CONTROL_SCHEMA_VERSION {
        return Err(LEGACY_ERROR);
    }
    set_busy_timeout(&request, deadline)?;
    let changed = request
        .execute(
            "UPDATE recording_control SET stop_generation = stop_generation + 1 WHERE slot = 1",
            [],
        )
        .map_err(control_error)?;
    if changed != 1 {
        return Err(CONTROL_ERROR);
    }
    set_busy_timeout(&request, deadline)?;
    request.commit().map_err(control_error)?;
    drop(writer);

    loop {
        if !recording_in_use(path)? {
            return verify_finished(&reader, deadline);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(TIMEOUT_ERROR);
        }
        thread::sleep(remaining.min(CHECK_INTERVAL));
    }
}

/// SQLiteが他の操作を待つ時間にも、現在の終了期限を適用する。
fn set_busy_timeout(connection: &Connection, deadline: Instant) -> Result<(), &'static str> {
    connection
        .busy_timeout(
            deadline
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(i32::MAX as u64)),
        )
        .map_err(control_error)
}

/// 観測のみで待機している連携も含め、終了すべき計測が残っているか確認する。
fn recording_in_use(path: &Path) -> Result<bool, &'static str> {
    if lock_is_busy(&recording_lock_path(path).map_err(|_| CONTROL_ERROR)?)? {
        return Ok(true);
    }
    for source in LIVE_RECORDING_SOURCES {
        let lock = recording_session_lock_path(path, source).map_err(|_| CONTROL_ERROR)?;
        if lock_is_busy(&lock)? {
            return Ok(true);
        }
    }
    for lock in vscode_window_locks(path).map_err(|_| CONTROL_ERROR)? {
        if lock_is_busy(&lock)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 既存の使用権が他のプロセスにあるか、ファイルを作らずに確認する。
fn lock_is_busy(path: &Path) -> Result<bool, &'static str> {
    file_lock_is_busy(path).map_err(|_| CONTROL_ERROR)
}

/// 既存のファイルに使用権があるか、OSのロックで確認する。
fn file_lock_is_busy(path: &Path) -> io::Result<bool> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// 空のDBを版0とし、判別できる案件DBだけを終了確認に使う。
fn catalog_version(connection: &Connection) -> Result<i64, &'static str> {
    match schema_identity(connection).map_err(control_error)? {
        (0, 0) => Ok(0),
        (APPLICATION_ID, version @ 1..=SCHEMA_VERSION) => Ok(version),
        _ => Err(CONTROL_ERROR),
    }
}

/// 使用権を解放した計測の途中保存が残っていないことを、読み取りだけで確認する。
fn verify_finished(connection: &Connection, deadline: Instant) -> Result<(), &'static str> {
    set_busy_timeout(connection, deadline)?;
    if catalog_version(connection)? < 2 {
        return Ok(());
    }
    set_busy_timeout(connection, deadline)?;
    let pending: bool = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM recording_checkpoint)",
            [],
            |row| row.get(0),
        )
        .map_err(control_error)?;
    if pending { Err(PENDING_ERROR) } else { Ok(()) }
}

/// SQLiteのロック待ちとその他の保存先の問題を、別の通知として扱う。
fn control_error(error: Error) -> &'static str {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => TIMEOUT_ERROR,
        _ => CONTROL_ERROR,
    }
}

#[cfg(test)]
mod tests {
    //! 隔離した案件DBの使用権と途中保存を使い、正常終了と保存失敗を検証する。

    use std::fs;

    use crate::projects::ProjectCatalog;
    use crate::recordings::{CatalogRecording, RecordingSource, RecordingTarget, UnassignedReason};

    use super::*;

    const TEST_TIMEOUT: Duration = Duration::from_secs(3);

    /// 本体が一度終了すると、前の起動に接続した計測は新しい起動を引き継がない。
    #[test]
    fn product_recording_requires_the_same_running_desktop()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        assert!(desktop_waiting(&path)?);
        assert!(CatalogRecording::open_connected_source(&path, RecordingSource::Vscode).is_err());
        assert!(!path.exists());
        drop(ProjectCatalog::open(&path)?);
        assert!(CatalogRecording::open_connected_source(&path, RecordingSource::Chrome).is_err());

        fs::write(desktop_marker(&path)?, b"../invalid")?;
        assert_eq!(
            desktop_waiting(&path).err().map(|error| error.kind()),
            Some(ErrorKind::InvalidData)
        );
        let desktop = DesktopRecordingConnection::publish(&path)?;
        assert!(!desktop_waiting(&path)?);
        let (vscode, _) = CatalogRecording::open_connected_source(&path, RecordingSource::Vscode)?;
        let (chrome, _) = CatalogRecording::open_connected_source(&path, RecordingSource::Chrome)?;
        assert!(!vscode.app_shutdown_requested()?);
        assert!(!chrome.app_shutdown_requested()?);
        drop(desktop);
        assert!(desktop_waiting(&path)?);
        assert!(vscode.app_shutdown_requested()?);
        assert!(chrome.app_shutdown_requested()?);
        let _restarted = DesktopRecordingConnection::publish(&path)?;
        assert!(vscode.app_shutdown_requested()?);
        drop(vscode);
        let (vscode, _) = CatalogRecording::open_connected_source(&path, RecordingSource::Vscode)?;
        assert!(!vscode.app_shutdown_requested()?);
        Ok(())
    }

    /// ファイルを実際に読み取らずに、試験の確定可能な区間を途中保存する。
    fn checkpoint(path: &Path) -> rusqlite::Result<CatalogRecording> {
        let key = if cfg!(windows) {
            r"C:\TimeInlay-test\A.txt"
        } else {
            "/tmp/TimeInlay-test/A.txt"
        };
        let mut recorder = CatalogRecording::open(path)?;
        recorder.begin(
            &RecordingTarget {
                source: RecordingSource::Vscode,
                key: Some(key.to_owned()),
                project_id: None,
                unassigned_reason: Some(UnassignedReason::ConflictingRules),
            },
            1_000,
        )?;
        recorder.checkpoint(2_500)?;
        Ok(recorder)
    }

    /// 別スレッドの要求が保存されたことを確認してから、終了処理を進める。
    fn await_request(recorder: &CatalogRecording) -> Result<(), Box<dyn std::error::Error>> {
        let started = Instant::now();
        while !recorder.app_shutdown_requested()? {
            if started.elapsed() >= TEST_TIMEOUT {
                return Err("試験用の終了要求を確認できませんでした。".into());
            }
            thread::sleep(CHECK_INTERVAL);
        }
        Ok(())
    }

    /// 途中保存を持たずに待っている複数の連携にも、同じDBの終了を通知する。
    #[test]
    fn stop_notifies_all_waiting_sources() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        drop(ProjectCatalog::open(&path)?);
        let _desktop = DesktopRecordingConnection::publish(&path)?;
        let first_window = "1".repeat(32);
        let second_window = "2".repeat(32);
        let (vscode, _) = CatalogRecording::open_connected_vscode_window(&path, &first_window)?;
        assert!(CatalogRecording::open_connected_vscode_window(&path, &first_window).is_err());
        let (second_vscode, _) =
            CatalogRecording::open_connected_vscode_window(&path, &second_window)?;
        let (chrome, _) =
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Chrome)?;
        thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            let request = scope.spawn(|| stop_catalog_recording(&path, TEST_TIMEOUT));
            await_request(&vscode)?;
            await_request(&second_vscode)?;
            await_request(&chrome)?;
            drop(vscode);
            drop(second_vscode);
            drop(chrome);
            request
                .join()
                .map_err(|_| "試験用の終了処理が中断されました。")??;
            Ok(())
        })?;
        assert!(CatalogRecording::list(&path)?.is_empty());
        Ok(())
    }

    /// 計測側が先に使用権を解放しても、途中保存を残したことを読み取り専用で通知する。
    #[test]
    fn inactive_catalog_stop_is_read_only() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("catalog.sqlite3");
        stop_catalog_recording(&path, TEST_TIMEOUT)?;
        assert!(!path.exists());
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);

        drop(File::create(&path)?);
        stop_catalog_recording(&path, TEST_TIMEOUT)?;
        assert!(fs::read(&path)?.is_empty());

        drop(ProjectCatalog::open(&path)?);
        let before = fs::read(&path)?;
        stop_catalog_recording(&path, TEST_TIMEOUT)?;
        assert!(!recording_lock_path(&path)?.exists());
        assert_eq!(fs::read(&path)?, before);

        drop(checkpoint(&path)?);
        let with_checkpoint = fs::read(&path)?;
        assert_eq!(
            stop_catalog_recording(&path, TEST_TIMEOUT),
            Err(PENDING_ERROR)
        );
        assert_eq!(fs::read(&path)?, with_checkpoint);
        assert!(CatalogRecording::list(&path)?.is_empty());
        Ok(())
    }

    /// 同じDBの途中保存を一度だけ確定し、以前の終了要求を次の計測に引き継がない。
    #[test]
    fn active_catalog_stop_finishes_once_and_ignores_old_requests()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("catalog.sqlite3");
        let mut recorder = checkpoint(&path)?;
        let different_path = dir.path().join("other.sqlite3");
        let other = CatalogRecording::open(&different_path)?;
        let path_ref = path.as_path();

        thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            let request = scope.spawn(|| stop_catalog_recording(path_ref, TEST_TIMEOUT));
            await_request(&recorder)?;
            assert!(!other.app_shutdown_requested()?);
            recorder.finish_at_checkpoint()?;
            drop(recorder);
            request
                .join()
                .map_err(|_| "試験用の終了処理が中断されました。")??;
            Ok(())
        })?;

        let rec = CatalogRecording::open(&path)?;
        assert!(!rec.app_shutdown_requested()?);
        let entries = CatalogRecording::list(&path)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].id, 1);
        assert_eq!(
            (entries[0].started_at_utc_ms, entries[0].ended_at_utc_ms),
            (1_000, 2_500)
        );
        Ok(())
    }

    /// 終了時の書き込み失敗を成功にせず、最後の途中保存を次回の復旧まで保持する。
    #[test]
    fn failed_finalization_is_reported_and_recovers_later() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("catalog.sqlite3");
        let mut recorder = checkpoint(&path)?;
        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER fail_finish BEFORE INSERT ON recording_entry
             BEGIN SELECT RAISE(ABORT, '試験用の書き込み失敗'); END;",
        )?;
        let path_ref = path.as_path();

        thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
            let request = scope.spawn(|| stop_catalog_recording(path_ref, TEST_TIMEOUT));
            await_request(&recorder)?;
            assert!(recorder.finish_at_checkpoint().is_err());
            drop(recorder);
            assert_eq!(
                request
                    .join()
                    .map_err(|_| "試験用の終了処理が中断されました。")?,
                Err(PENDING_ERROR)
            );
            Ok(())
        })?;

        assert!(CatalogRecording::list(&path)?.is_empty());
        assert_eq!(
            stop_catalog_recording(&path, TEST_TIMEOUT),
            Err(PENDING_ERROR)
        );
        assert!(CatalogRecording::list(&path)?.is_empty());
        connection.execute_batch("DROP TRIGGER fail_finish;")?;
        for _ in 0..2 {
            let rec = CatalogRecording::open(&path)?;
            assert!(!rec.app_shutdown_requested()?);
            let entries = CatalogRecording::list(&path)?;
            assert_eq!(entries.len(), 1);
            assert_eq!((entries[0].id, entries[0].ended_at_utc_ms), (1, 2_500));
        }
        Ok(())
    }
}
