//! 計測プロセスの使用権と保存済みの途中経過から、表示用の状態を読み取る。

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{Connection, ErrorCode, OptionalExtension};
use serde::Serialize;

use crate::projects::{APPLICATION_ID, SCHEMA_VERSION, schema_identity};
use crate::recordings::{
    RecordingSource, is_opaque_identity, read_only_connection, recording_lock_path,
};
use crate::report::format_duration;

const READ_ERROR: &str = "プロジェクトの計測状態を確認できませんでした。";
const MAX_HEALTH_BYTES: u64 = 32;

/// 案件DBに関連する計測状態と、計測中の場合に表示する最後の途中保存までの経過時間。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CatalogRecordingStatus {
    Recording { elapsed: String },
    Waiting,
    Outside,
    Idle,
    NotConnected,
    RecoveryPending,
    Locked,
    Sleeping,
    ConnectionError,
    PermissionDenied,
    VscodeWindowUnconfirmed,
    NotConfigured,
    StorageError,
    Unavailable,
    Unsupported,
}

/// 案件DB全体の計測状態と、その状態を通知した計測元。
#[derive(Clone)]
pub struct CatalogRecordingSnapshot {
    pub status: CatalogRecordingStatus,
    source: Option<RecordingSource>,
    sessions: Option<[CatalogRecordingStatus; 3]>,
}

pub(crate) const LIVE_RECORDING_SOURCES: [RecordingSource; 3] = [
    RecordingSource::Vscode,
    RecordingSource::Chrome,
    RecordingSource::Terminal,
];

/// 同一の案件DBで、観測を接続中のプロセスが計測元ごとに持つ使用権を返す。
pub(crate) fn recording_session_lock_path(
    path: &Path,
    source: RecordingSource,
) -> io::Result<PathBuf> {
    let name = match source {
        RecordingSource::Vscode => "vscode.lock",
        RecordingSource::Chrome => "chrome.lock",
        RecordingSource::Terminal => "terminal.lock",
        RecordingSource::Manual => return Err(io::ErrorKind::InvalidInput.into()),
    };
    Ok(recording_lock_path(path)?.with_extension(name))
}

/// 同じ案件DBのVS Codeウィンドウだけを識別するファイル名の先頭部分を用意する。
fn vscode_lock_prefix(path: &Path) -> io::Result<PathBuf> {
    Ok(recording_lock_path(path)?.with_extension("vscode-window-"))
}

/// 照合済みの一つのVS Codeウィンドウだけが使用する観測接続の場所。
pub(crate) fn vscode_window_lock_path(path: &Path, key: &str) -> io::Result<PathBuf> {
    if !is_opaque_identity(key) {
        return Err(ErrorKind::InvalidInput.into());
    }
    let mut lock = vscode_lock_prefix(path)?.into_os_string();
    lock.push(key);
    lock.push(".lock");
    Ok(lock.into())
}

/// 案件DBを共有するVS Codeウィンドウの使用権だけを列挙する。
pub(crate) fn vscode_window_locks(path: &Path) -> io::Result<Vec<PathBuf>> {
    let prefix = vscode_lock_prefix(path)?;
    let directory = prefix.parent().ok_or(ErrorKind::InvalidInput)?;
    let prefix = prefix
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(ErrorKind::InvalidInput)?;
    let mut locks = Vec::new();
    for file in fs::read_dir(directory)? {
        let file = file?;
        let name = file.file_name();
        let key = name
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .and_then(|name| name.strip_suffix(".lock"));
        if key.is_some_and(is_opaque_identity) {
            locks.push(file.path());
        }
    }
    Ok(locks)
}

impl CatalogRecordingSnapshot {
    /// 保存先が未作成、未対応、確認不能の場合などの共通状態を作る。
    pub fn new(status: CatalogRecordingStatus) -> Self {
        Self {
            status,
            source: None,
            sessions: None,
        }
    }

    /// 特定の連携を照会した場合は、別の計測元の状態を未接続として返す。
    pub fn for_source(&self, source: Option<RecordingSource>) -> CatalogRecordingStatus {
        if let (Some(source), Some(sessions)) = (source, &self.sessions)
            && let Some(index) = LIVE_RECORDING_SOURCES
                .iter()
                .position(|candidate| *candidate == source)
        {
            return sessions[index].clone();
        }
        if let (Some(requested), Some(owner)) = (source, self.source)
            && requested != owner
        {
            return CatalogRecordingStatus::NotConnected;
        }
        self.status.clone()
    }
}

/// 計測プロセスが直接確認した状態。終了原因となる異常は次の起動で復旧するまで表示する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CatalogRecorderHealth {
    Healthy,
    Outside,
    Idle,
    Locked,
    Sleeping,
    ConnectionError,
    ConnectionLost,
    PermissionDenied,
    VscodeWindowUnconfirmed,
    NotConfigured,
    StorageError,
    Disconnected,
}

impl CatalogRecorderHealth {
    /// SQLiteとは別に保存する異常や一時停止の固定名を選ぶ。
    fn marker(self) -> Option<&'static [u8]> {
        match self {
            Self::Healthy | Self::Disconnected => None,
            Self::Outside => Some(b"outside"),
            Self::Idle => Some(b"idle"),
            Self::Locked => Some(b"locked"),
            Self::Sleeping => Some(b"sleeping"),
            Self::ConnectionError => Some(b"connection_error"),
            Self::ConnectionLost => Some(b"connection_lost"),
            Self::PermissionDenied => Some(b"permission_denied"),
            Self::VscodeWindowUnconfirmed => Some(b"vscode_window_unconfirmed"),
            Self::NotConfigured => Some(b"not_configured"),
            Self::StorageError => Some(b"storage_error"),
        }
    }

    /// 保存した固定の状態名だけを受理する。
    fn from_marker(marker: &[u8]) -> Option<Self> {
        match marker {
            b"outside" => Some(Self::Outside),
            b"idle" => Some(Self::Idle),
            b"locked" => Some(Self::Locked),
            b"sleeping" => Some(Self::Sleeping),
            b"connection_error" => Some(Self::ConnectionError),
            b"connection_lost" => Some(Self::ConnectionLost),
            b"permission_denied" => Some(Self::PermissionDenied),
            b"vscode_window_unconfirmed" => Some(Self::VscodeWindowUnconfirmed),
            b"not_configured" => Some(Self::NotConfigured),
            b"storage_error" => Some(Self::StorageError),
            _ => None,
        }
    }
}

/// 案件DBの使用権を持つ計測プロセスから、表示用の固定状態だけを通知する。
pub struct CatalogStatusPublisher {
    path: Option<PathBuf>,
    source: RecordingSource,
    published: Option<CatalogRecorderHealth>,
    vscode_window_unconfirmed: bool,
}

impl CatalogStatusPublisher {
    /// 使用権の取得直後に呼び出し、終了原因は残して稼働中だけ有効な状態を取り除く。
    pub fn new(path: &Path) -> Self {
        Self::new_for_source(path, RecordingSource::Vscode)
    }

    /// 使用権を取得した計測元と、前回の確定まで残す状態を初期化する。
    pub(crate) fn new_for_source(path: &Path, source: RecordingSource) -> Self {
        let lock = recording_lock_path(path);
        Self::from_lock(lock, source)
    }

    /// 独立した観測接続の状態を、他の計測元に触れず公開する。
    pub(crate) fn from_session_lock(path: PathBuf, source: RecordingSource) -> Self {
        Self::from_lock(Ok(path), source)
    }

    /// 使用権の場所に対応する通知先を選び、終了理由の引き継ぎを行う。
    fn from_lock(lock: io::Result<PathBuf>, source: RecordingSource) -> Self {
        let mut publisher = Self {
            path: lock.ok().map(|lock_path| health_path(&lock_path)),
            source,
            published: None,
            vscode_window_unconfirmed: false,
        };
        let terminal = publisher.path.as_deref().is_some_and(|path| {
            matches!(
                read_health(path),
                Ok(Some(HealthReport {
                    health: CatalogRecorderHealth::StorageError
                        | CatalogRecorderHealth::ConnectionLost,
                    ..
                }))
            )
        });
        if !terminal {
            publisher.publish(CatalogRecorderHealth::Healthy);
        }
        publisher
    }

    /// 使用権を持つ間だけ状態を反映する。通知の書き込み失敗は計測へ波及させない。
    pub fn publish(&mut self, status: CatalogRecorderHealth) {
        use CatalogRecorderHealth as Health;

        match status {
            Health::VscodeWindowUnconfirmed => self.vscode_window_unconfirmed = true,
            Health::Disconnected | Health::ConnectionLost => self.vscode_window_unconfirmed = false,
            _ => {}
        }
        // 背面に移ると照合を保留するため、確認し直すまでは直前の案内を残す。
        let status = match status {
            Health::Healthy | Health::ConnectionError if self.vscode_window_unconfirmed => {
                Health::VscodeWindowUnconfirmed
            }
            _ => status,
        };
        if self.published == Some(status)
            || self.published == Some(Health::StorageError)
            || (self.published == Some(Health::ConnectionLost) && status != Health::StorageError)
        {
            return;
        }
        if let Some(path) = &self.path
            && write_health(path, self.source, status).is_ok()
        {
            self.published = Some(status);
        }
    }

    /// 同じVS Codeウィンドウを前面で照合できた場合に、保留中の案内を解除する。
    pub fn publish_confirmed_vscode_window(&mut self, status: CatalogRecorderHealth) {
        self.vscode_window_unconfirmed = false;
        self.publish(status);
    }

    /// 新しい接続の使用権を表示側で識別できることを確認する。
    pub(crate) fn published_healthy(&self) -> bool {
        self.published == Some(CatalogRecorderHealth::Healthy)
    }

    /// 同じ計測プロセスで保存と復旧が成功した後に、保存異常を現在の状態へ切り替える。
    pub fn publish_recovered(&mut self, status: CatalogRecorderHealth) {
        if self.published == Some(CatalogRecorderHealth::StorageError) {
            self.published = None;
        }
        self.publish(status);
    }
}

/// 通知で報告された状態と、その通知を発行した計測元。
#[derive(Clone, Copy, PartialEq, Eq)]
struct HealthReport {
    source: RecordingSource,
    health: CatalogRecorderHealth,
}

/// SQLiteの正常な読み取りだけでは分からない、使用権と明示状態の観測結果。
#[derive(PartialEq, Eq)]
struct HealthObservation {
    busy: bool,
    health: Option<HealthReport>,
}

impl HealthObservation {
    /// 使用権を保持せずに、状態通知と使用権を続けて照会する。
    fn read(lock_path: &Path, status_path: &Path) -> io::Result<Self> {
        let busy = recording_lock_is_busy(lock_path)?;
        let health = match read_health(status_path) {
            Ok(health) => health,
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self { busy, health })
    }

    /// 稼働中だけ有効な状態を区別し、終了理由となる異常を復旧まで表示する。
    fn explicit_status(&self) -> Option<CatalogRecordingSnapshot> {
        use CatalogRecorderHealth as Health;
        use CatalogRecordingStatus as Status;

        let HealthReport { source, health } = self.health?;
        let status = match (self.busy, health) {
            (true, Health::Outside) => Status::Outside,
            (true, Health::Idle) => Status::Idle,
            (true, Health::Locked) => Status::Locked,
            (true, Health::Sleeping) => Status::Sleeping,
            (true, Health::ConnectionError) | (_, Health::ConnectionLost) => {
                Status::ConnectionError
            }
            (_, Health::StorageError) => Status::StorageError,
            (_, Health::PermissionDenied) => Status::PermissionDenied,
            (true, Health::VscodeWindowUnconfirmed) => Status::VscodeWindowUnconfirmed,
            (_, Health::NotConfigured) => Status::NotConfigured,
            (true, Health::Disconnected) => Status::NotConnected,
            _ => return None,
        };
        Some(CatalogRecordingSnapshot {
            status,
            source: Some(source),
            sessions: None,
        })
    }
}

/// DBと使用権の状態を参照し、途中保存の復旧、更新、作成を行わずに表示用の状態を返す。
pub fn read_catalog_recording_status(path: &Path) -> Result<CatalogRecordingStatus, &'static str> {
    read_catalog_recording_snapshot(path).map(|snapshot| snapshot.status)
}

/// 使用権と途中保存に加え、通知の計測元を一緒に取得する。
pub fn read_catalog_recording_snapshot(
    path: &Path,
) -> Result<CatalogRecordingSnapshot, &'static str> {
    let mut current = read_shared_recording_snapshot(path)?;
    if !path.is_file() {
        return Ok(current);
    }

    let mut session_statuses = [const { CatalogRecordingStatus::NotConnected }; 3];
    let mut has_sessions = false;
    for (index, source) in LIVE_RECORDING_SOURCES.into_iter().enumerate() {
        let lock = recording_session_lock_path(path, source).map_err(|_| READ_ERROR)?;
        let notification = health_path(&lock);
        if !lock.exists() && !notification.exists() {
            session_statuses[index] = current.for_source(Some(source));
            continue;
        }
        has_sessions = true;
        match HealthObservation::read(&lock, &notification) {
            Ok(session) => {
                session_statuses[index] = if let Some(status) = session.explicit_status() {
                    status.status
                } else if current.source == Some(source)
                    && matches!(
                        current.status,
                        CatalogRecordingStatus::Recording { .. }
                            | CatalogRecordingStatus::RecoveryPending
                    )
                {
                    current.status.clone()
                } else if session.busy {
                    CatalogRecordingStatus::Waiting
                } else {
                    CatalogRecordingStatus::NotConnected
                };
            }
            Err(_) => session_statuses[index] = CatalogRecordingStatus::Unavailable,
        }
    }
    let mut observed_vscode = None;
    let windows = vscode_window_locks(path).unwrap_or_else(|_| {
        observed_vscode = Some(CatalogRecordingStatus::Unavailable);
        Vec::new()
    });
    for lock in windows {
        let Ok(session) = HealthObservation::read(&lock, &health_path(&lock)) else {
            observed_vscode.get_or_insert(CatalogRecordingStatus::Unavailable);
            continue;
        };
        if session.busy {
            let status = session
                .explicit_status()
                .map_or(CatalogRecordingStatus::Waiting, |view| view.status);
            if observed_vscode
                .as_ref()
                .is_none_or(|previous| status_priority(previous) < status_priority(&status))
            {
                observed_vscode = Some(status);
            }
        }
    }
    if let Some(status) = observed_vscode {
        has_sessions = true;
        let vscode = &mut session_statuses[0];
        if matches!(status, CatalogRecordingStatus::StorageError) {
            *vscode = status;
        } else if current.source == Some(RecordingSource::Vscode)
            && matches!(
                current.status,
                CatalogRecordingStatus::Recording { .. } | CatalogRecordingStatus::RecoveryPending
            )
            && !matches!(
                status,
                CatalogRecordingStatus::Locked | CatalogRecordingStatus::Sleeping
            )
        {
            *vscode = current.status.clone();
        } else if status_priority(vscode) < status_priority(&status) {
            *vscode = status;
        }
    }
    if has_sessions {
        current.status = session_statuses
            .iter()
            .max_by_key(|status| status_priority(status))
            .cloned()
            .unwrap_or(CatalogRecordingStatus::NotConnected);
        current.sessions = Some(session_statuses);
    }
    Ok(current)
}

/// 設定や権限を確認できなかった計測元だけに、確認済みの理由を表示する。
pub fn report_recording_configuration(
    path: &Path,
    source: RecordingSource,
    health: CatalogRecorderHealth,
) -> Result<(), &'static str> {
    if !matches!(
        health,
        CatalogRecorderHealth::PermissionDenied | CatalogRecorderHealth::NotConfigured
    ) {
        return Err(READ_ERROR);
    }
    let lock = recording_session_lock_path(path, source).map_err(|_| READ_ERROR)?;
    let handle = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)
        .map_err(|_| READ_ERROR)?;
    match handle.try_lock() {
        Ok(()) => write_health(&health_path(&lock), source, health).map_err(|_| READ_ERROR),
        Err(TryLockError::WouldBlock) => Ok(()),
        Err(TryLockError::Error(_)) => Err(READ_ERROR),
    }
}

/// 通常の記録状態を優先し、他の計測元が切れた場合も稼働中の状態を表示する。
fn status_priority(status: &CatalogRecordingStatus) -> u8 {
    use CatalogRecordingStatus as Status;
    match status {
        Status::Recording { .. } => 10,
        Status::StorageError => 9,
        Status::RecoveryPending => 8,
        Status::Sleeping => 7,
        Status::Locked => 6,
        Status::Idle => 5,
        Status::Outside => 4,
        Status::VscodeWindowUnconfirmed => 3,
        Status::Waiting => 2,
        Status::ConnectionError | Status::PermissionDenied | Status::Unavailable => 1,
        Status::NotConfigured | Status::NotConnected | Status::Unsupported => 0,
    }
}

/// 保存する区間の使用権と、従来方式の単一接続を読み取る。
fn read_shared_recording_snapshot(path: &Path) -> Result<CatalogRecordingSnapshot, &'static str> {
    let connection = match read_only_connection(path) {
        Ok(None) => {
            return Ok(CatalogRecordingSnapshot::new(
                CatalogRecordingStatus::NotConnected,
            ));
        }
        other => other,
    };
    let lock_path = recording_lock_path(path).map_err(|_| READ_ERROR)?;
    let status_path = health_path(&lock_path);
    let before = HealthObservation::read(&lock_path, &status_path).map_err(|_| READ_ERROR)?;
    let saved_interval = connection.and_then(|connection| {
        connection.map_or(Ok(None), |mut connection| {
            read_saved_interval(&mut connection)
        })
    });
    let after = HealthObservation::read(&lock_path, &status_path).map_err(|_| READ_ERROR)?;
    if before != after {
        return Ok(CatalogRecordingSnapshot::new(
            CatalogRecordingStatus::Unavailable,
        ));
    }
    if matches!(saved_interval, Err(rusqlite::Error::InvalidQuery)) {
        return Err(READ_ERROR);
    }
    if let Some(status) = after.explicit_status() {
        return Ok(status);
    }
    let saved_interval = match saved_interval {
        Ok(interval) => interval,
        Err(error) => return read_failure(error).map(CatalogRecordingSnapshot::new),
    };

    if after.busy
        && let Some(interval) = saved_interval
        && after
            .health
            .is_some_and(|report| report.source != interval.source)
    {
        // 計測元を切り替えた直後の途中保存は、新しい連携の計測中として表示しない。
        return Ok(CatalogRecordingSnapshot {
            status: CatalogRecordingStatus::RecoveryPending,
            source: Some(interval.source),
            sessions: None,
        });
    }
    let source = if after.busy {
        after
            .health
            .map(|report| report.source)
            .or_else(|| saved_interval.map(|interval| interval.source))
            .or(Some(RecordingSource::Vscode))
    } else {
        saved_interval.map(|interval| interval.source)
    };
    let status = match (after.busy, saved_interval) {
        (
            true,
            Some(SavedInterval {
                start, last_saved, ..
            }),
        ) => {
            let duration = last_saved
                .checked_sub(start)
                .filter(|duration| *duration >= 0)
                .ok_or(READ_ERROR)?;
            CatalogRecordingStatus::Recording {
                elapsed: format_duration(duration / 1000),
            }
        }
        (true, None) => CatalogRecordingStatus::Waiting,
        (false, Some(_)) => CatalogRecordingStatus::RecoveryPending,
        (false, None) => CatalogRecordingStatus::NotConnected,
    };
    Ok(CatalogRecordingSnapshot {
        status,
        source,
        sessions: None,
    })
}

/// 同じ正規化済み案件DBに対応する使用権ファイルから、通知の保存先を求める。
fn health_path(lock_path: &Path) -> PathBuf {
    lock_path.with_extension("status")
}

/// 終了するウィンドウ専用の状態だけを、同じ使用権を保持している間に取り除く。
pub(crate) fn clear_vscode_window_status(lock_path: &Path) {
    let _ = fs::remove_file(health_path(lock_path));
    let _ = fs::remove_file(lock_path);
}

/// 固定の計測元と状態名だけを一時ファイルから原子的に入れ替える。
fn write_health(
    path: &Path,
    source: RecordingSource,
    status: CatalogRecorderHealth,
) -> io::Result<()> {
    let chrome = source == RecordingSource::Chrome;
    let marker = match (chrome, status) {
        (true, CatalogRecorderHealth::Healthy) => Some(b"healthy".as_slice()),
        // 使用権の解放前も、終了するChromeを別の計測元として表示しない。
        (true, CatalogRecorderHealth::Disconnected) => Some(b"disconnected".as_slice()),
        _ => status.marker(),
    };
    if let Some(marker) = marker {
        let directory = path
            .parent()
            .ok_or(io::Error::from(ErrorKind::InvalidInput))?;
        let mut temporary = tempfile::NamedTempFile::new_in(directory)?;
        if chrome {
            temporary.write_all(b"chrome:")?;
        }
        temporary.write_all(marker)?;
        temporary.persist(path).map_err(|error| error.error)?;
        return Ok(());
    }
    match fs::remove_file(path) {
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// 通知を作成せず、保存した長さ以下の固定状態だけを読む。
fn read_health(path: &Path) -> io::Result<Option<HealthReport>> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Ok(None);
    }
    let mut marker = Vec::new();
    File::open(path)?
        .take(MAX_HEALTH_BYTES)
        .read_to_end(&mut marker)?;
    let (source, marker) = match marker.strip_prefix(b"chrome:") {
        Some(marker) => (RecordingSource::Chrome, marker),
        None => (RecordingSource::Vscode, marker.as_slice()),
    };
    let health = match (source, marker) {
        (RecordingSource::Chrome, b"healthy") => Some(CatalogRecorderHealth::Healthy),
        (RecordingSource::Chrome, b"disconnected") => Some(CatalogRecorderHealth::Disconnected),
        _ => CatalogRecorderHealth::from_marker(marker),
    };
    Ok(health.map(|health| HealthReport { source, health }))
}

/// 使用権が別のハンドルにあるかを待たずに確認する。取得できた場合はその場で解放する。
fn recording_lock_is_busy(path: &Path) -> io::Result<bool> {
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

/// 途中保存に記録された計測元、開始時刻、最後に保存できた時刻。
#[derive(Clone, Copy)]
struct SavedInterval {
    source: RecordingSource,
    start: i64,
    last_saved: i64,
}

/// 対象名や案件情報を取得せず、計測元と時刻だけを同じ読み取り時点で取得する。
fn read_saved_interval(connection: &mut Connection) -> rusqlite::Result<Option<SavedInterval>> {
    // 画面更新用の照会では、SQLiteの書き込み完了を待たない。
    connection.busy_timeout(Duration::ZERO)?;
    let transaction = connection.transaction()?;
    match schema_identity(&transaction)? {
        (APPLICATION_ID, 1) => Ok(None),
        (APPLICATION_ID, 2..=SCHEMA_VERSION) => transaction
            .query_row(
                "SELECT source, started_at_utc_ms, last_saved_at_utc_ms FROM recording_checkpoint WHERE slot = 1",
                [],
                |row| Ok(SavedInterval {
                    source: RecordingSource::from_code(&row.get::<_, String>(0)?)?,
                    start: row.get(1)?,
                    last_saved: row.get(2)?,
                }),
            )
            .optional(),
        _ => Err(rusqlite::Error::InvalidQuery),
    }
}

/// 競合は次の照会で確認し直し、保存先などに関する内部情報は画面へ出さない。
fn read_failure(error: rusqlite::Error) -> Result<CatalogRecordingStatus, &'static str> {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
            Ok(CatalogRecordingStatus::Unavailable)
        }
        _ => Err(READ_ERROR),
    }
}

#[cfg(test)]
mod tests {
    //! 隔離された案件DBを用いて、使用権と途中保存の組み合わせを確認する。

    use std::fs;

    use crate::recordings::{CatalogRecording, RecordingSource, RecordingTarget, UnassignedReason};

    use super::*;

    /// VS Codeの別ウィンドウが待機していても、記録中の区間を1件だけ表示する。
    #[test]
    fn reports_shared_vscode_recording_before_other_window_states()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::projects::ProjectCatalog;
        use crate::recording_control::DesktopRecordingConnection;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        drop(ProjectCatalog::open(&path)?);
        let _desktop = DesktopRecordingConnection::publish(&path)?;
        let (mut first, mut first_status) =
            CatalogRecording::open_connected_vscode_window(&path, &"1".repeat(32))?;
        let (mut second, mut second_status) =
            CatalogRecording::open_connected_vscode_window(&path, &"2".repeat(32))?;
        first_status.publish(CatalogRecorderHealth::Idle);
        second_status.publish(CatalogRecorderHealth::Outside);
        let source_status = || {
            read_catalog_recording_snapshot(&path)
                .map(|status| status.for_source(Some(RecordingSource::Vscode)))
        };
        assert_eq!(source_status()?, CatalogRecordingStatus::Idle);
        first_status.publish(CatalogRecorderHealth::Healthy);
        assert_eq!(source_status()?, CatalogRecordingStatus::Outside);
        second_status.publish(CatalogRecorderHealth::VscodeWindowUnconfirmed);
        assert_eq!(
            source_status()?,
            CatalogRecordingStatus::VscodeWindowUnconfirmed
        );
        second_status.publish_confirmed_vscode_window(CatalogRecorderHealth::Outside);

        let target = RecordingTarget {
            source: RecordingSource::Vscode,
            key: Some(
                directory
                    .path()
                    .canonicalize()?
                    .join("fixture.txt")
                    .to_string_lossy()
                    .trim_start_matches(r"\\?\")
                    .to_owned(),
            ),
            project_id: None,
            unassigned_reason: Some(UnassignedReason::ConflictingRules),
        };
        first.begin(&target, 1_000)?;
        first.checkpoint(3_000)?;
        assert!(!second.try_begin(&target, 3_500, None)?);
        assert_eq!(
            source_status()?,
            CatalogRecordingStatus::Recording {
                elapsed: "00:00:02".to_owned()
            }
        );
        first.finish_at_checkpoint()?;
        assert_eq!(source_status()?, CatalogRecordingStatus::Outside);
        drop(second);
        assert_eq!(source_status()?, CatalogRecordingStatus::Waiting);
        Ok(())
    }

    /// VS Codeの表示項目を確認できない案内は、背面への移動や別ウィンドウの確認では消さない。
    #[test]
    fn vscode_window_warning_waits_for_its_own_confirmation_or_stop()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::projects::ProjectCatalog;
        use crate::recording_control::DesktopRecordingConnection;
        use CatalogRecorderHealth as Health;
        use CatalogRecordingStatus as Status;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        drop(ProjectCatalog::open(&path)?);
        let _desktop = DesktopRecordingConnection::publish(&path)?;
        let (first, mut first_status) =
            CatalogRecording::open_connected_vscode_window(&path, &"1".repeat(32))?;
        let (_second, mut second_status) =
            CatalogRecording::open_connected_vscode_window(&path, &"2".repeat(32))?;
        let vscode_status = || {
            read_catalog_recording_snapshot(&path)
                .map(|status| status.for_source(Some(RecordingSource::Vscode)))
        };
        first_status.publish(Health::VscodeWindowUnconfirmed);
        first_status.publish(Health::Healthy);
        first_status.publish(Health::ConnectionError);
        second_status.publish_confirmed_vscode_window(Health::Healthy);
        assert_eq!(vscode_status()?, Status::VscodeWindowUnconfirmed);

        first_status.publish(Health::Locked);
        assert_eq!(vscode_status()?, Status::Locked);
        first_status.publish(Health::Healthy);
        assert_eq!(vscode_status()?, Status::VscodeWindowUnconfirmed);
        first_status.publish(Health::StorageError);
        first_status.publish(Health::Healthy);
        assert_eq!(vscode_status()?, Status::StorageError);
        first_status.publish_recovered(Health::Healthy);
        assert_eq!(vscode_status()?, Status::VscodeWindowUnconfirmed);

        first_status.publish_confirmed_vscode_window(Health::Outside);
        assert_eq!(vscode_status()?, Status::Outside);
        first_status.publish(Health::Healthy);
        assert_eq!(vscode_status()?, Status::Waiting);

        first_status.publish(Health::VscodeWindowUnconfirmed);
        assert_eq!(vscode_status()?, Status::VscodeWindowUnconfirmed);
        first_status.publish_confirmed_vscode_window(Health::Healthy);
        assert_eq!(vscode_status()?, Status::Waiting);

        first_status.publish(Health::VscodeWindowUnconfirmed);
        first_status.publish(Health::Disconnected);
        first_status.publish(Health::Healthy);
        assert_eq!(vscode_status()?, Status::Waiting);
        drop(first);
        assert_eq!(vscode_status()?, Status::Waiting);
        Ok(())
    }

    /// Chromeの使用権と終了理由は、VS Codeの状態とは別に返す。
    #[test]
    fn reports_chrome_only_to_its_own_status_view() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let mut recorder = CatalogRecording::open(&path)?;
        let mut publisher = CatalogStatusPublisher::new_for_source(&path, RecordingSource::Chrome);
        let chrome = Some(RecordingSource::Chrome);
        let vscode = Some(RecordingSource::Vscode);

        let snapshot = read_catalog_recording_snapshot(&path)?;
        assert_eq!(snapshot.for_source(chrome), CatalogRecordingStatus::Waiting);
        assert_eq!(
            snapshot.for_source(vscode),
            CatalogRecordingStatus::NotConnected
        );
        assert_eq!(snapshot.for_source(None), CatalogRecordingStatus::Waiting);

        recorder.begin(
            &RecordingTarget {
                source: RecordingSource::Vscode,
                key: Some(
                    directory
                        .path()
                        .join("sample.txt")
                        .to_string_lossy()
                        .into_owned(),
                ),
                project_id: None,
                unassigned_reason: Some(UnassignedReason::ConflictingRules),
            },
            100,
        )?;
        let snapshot = read_catalog_recording_snapshot(&path)?;
        assert_eq!(
            snapshot.for_source(vscode),
            CatalogRecordingStatus::RecoveryPending
        );
        assert_eq!(
            snapshot.for_source(chrome),
            CatalogRecordingStatus::NotConnected
        );
        recorder.finish_at_checkpoint()?;

        publisher.publish(CatalogRecorderHealth::Disconnected);
        let snapshot = read_catalog_recording_snapshot(&path)?;
        assert_eq!(
            snapshot.for_source(chrome),
            CatalogRecordingStatus::NotConnected
        );
        assert_eq!(
            snapshot.for_source(vscode),
            CatalogRecordingStatus::NotConnected
        );

        publisher.publish(CatalogRecorderHealth::StorageError);
        drop(recorder);
        let snapshot = read_catalog_recording_snapshot(&path)?;
        assert_eq!(
            snapshot.for_source(chrome),
            CatalogRecordingStatus::StorageError
        );
        assert_eq!(
            snapshot.for_source(vscode),
            CatalogRecordingStatus::NotConnected
        );

        let _recorder = CatalogRecording::open(&path)?;
        let mut publisher = CatalogStatusPublisher::new(&path);
        publisher.publish(CatalogRecorderHealth::Healthy);
        let snapshot = read_catalog_recording_snapshot(&path)?;
        assert_eq!(
            snapshot.for_source(chrome),
            CatalogRecordingStatus::NotConnected
        );
        assert_eq!(snapshot.for_source(vscode), CatalogRecordingStatus::Waiting);
        Ok(())
    }

    /// 保存先や使用権ファイルの無い環境では、何も作らず未接続を返す。
    #[test]
    fn absent_catalog_remains_absent() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("missing").join("catalog.sqlite3");
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::NotConnected
        );
        assert_eq!(fs::read_dir(directory.path())?.count(), 0);
        Ok(())
    }

    /// 計測中は途中保存の経過だけを返し、使用権解放後も途中保存を確定しない。
    #[test]
    fn uses_saved_elapsed_and_does_not_recover() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let mut recorder = CatalogRecording::open(&path)?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );
        recorder.begin(
            &RecordingTarget {
                source: RecordingSource::Terminal,
                key: None,
                project_id: None,
                unassigned_reason: Some(UnassignedReason::UnconfirmedDirectory),
            },
            100,
        )?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Recording {
                elapsed: "00:00:00".to_owned(),
            }
        );
        recorder.checkpoint(90_062_199)?;
        let status = read_catalog_recording_status(&path)?;
        assert_eq!(
            status,
            CatalogRecordingStatus::Recording {
                elapsed: "25:01:02".to_owned(),
            }
        );
        assert_eq!(
            serde_json::to_value(status)?,
            serde_json::json!({ "kind": "recording", "elapsed": "25:01:02" }),
        );

        drop(recorder);
        let before = fs::read(&path)?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::RecoveryPending
        );
        assert_eq!(fs::read(&path)?, before);
        assert!(CatalogRecording::list(&path)?.is_empty());

        let recorder = CatalogRecording::open(&path)?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );
        drop(recorder);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::NotConnected
        );
        Ok(())
    }

    /// 途中保存を持たないv1の案件DBを読み取り、新しいファイルを作らずに照会する。
    #[test]
    fn legacy_catalog_is_not_migrated() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(include_str!("../migrations/catalog/001_initial.sql"))?;
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        connection.pragma_update(None, "user_version", 1)?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::NotConnected
        );
        assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, 1));
        assert!(!recording_lock_path(&path)?.exists());
        Ok(())
    }

    /// SQLiteの競合をOSのロックや計測停止とは区別し、不明なDBは別のエラーとして扱う。
    #[test]
    fn distinguishes_busy_and_unrelated_catalogs() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch("CREATE TABLE unrelated (id INTEGER);")?;
        assert_eq!(read_catalog_recording_status(&path), Err(READ_ERROR));
        assert!(!recording_lock_path(&path)?.exists());

        connection.execute_batch("BEGIN EXCLUSIVE;")?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Unavailable
        );
        connection.execute_batch("ROLLBACK;")?;
        assert_eq!(read_catalog_recording_status(&path), Err(READ_ERROR));
        Ok(())
    }

    /// ロック・スリープ・接続異常の通知は、計測の使用権が解放されたら効力を失う。
    #[test]
    fn uses_live_health_only_while_recorder_owns_lock() -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let recorder = CatalogRecording::open(&path)?;
        let status_path = health_path(&recording_lock_path(&path)?);
        let mut publisher = CatalogStatusPublisher::new(&path);
        assert!(!status_path.exists());
        for (health, status, marker, kind) in [
            (
                CatalogRecorderHealth::Locked,
                CatalogRecordingStatus::Locked,
                b"locked".as_slice(),
                "locked",
            ),
            (
                CatalogRecorderHealth::Sleeping,
                CatalogRecordingStatus::Sleeping,
                b"sleeping".as_slice(),
                "sleeping",
            ),
            (
                CatalogRecorderHealth::ConnectionError,
                CatalogRecordingStatus::ConnectionError,
                b"connection_error".as_slice(),
                "connection_error",
            ),
        ] {
            publisher.publish(health);
            assert_eq!(read_catalog_recording_status(&path)?, status);
            assert_eq!(
                serde_json::to_value(status)?,
                serde_json::json!({ "kind": kind })
            );
            assert_eq!(fs::read(&status_path)?, marker);
        }
        publisher.publish(CatalogRecorderHealth::Healthy);
        assert!(!status_path.exists());
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );

        // 強制終了後に通知が残っても、稼働中だけの状態を表示しない。
        publisher.publish(CatalogRecorderHealth::ConnectionError);
        drop(recorder);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::NotConnected
        );
        assert_eq!(fs::read(&status_path)?, b"connection_error");
        Ok(())
    }

    /// 終了理由はSQLiteの競合中や使用権の解放後も表示し、復旧が成功した時点で解消する。
    #[test]
    fn terminal_health_survives_unreadable_database_and_recorder_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let recorder = CatalogRecording::open(&path)?;
        let mut publisher = CatalogStatusPublisher::new(&path);
        publisher.publish(CatalogRecorderHealth::ConnectionLost);
        drop(recorder);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::ConnectionError
        );

        let recorder = CatalogRecording::open(&path)?;
        let mut publisher = CatalogStatusPublisher::new(&path);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::ConnectionError
        );
        publisher.publish(CatalogRecorderHealth::Healthy);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );
        publisher.publish(CatalogRecorderHealth::StorageError);
        publisher.publish(CatalogRecorderHealth::Disconnected);
        let exclusive = Connection::open(&path)?;
        exclusive.execute_batch("BEGIN EXCLUSIVE;")?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::StorageError
        );
        drop(recorder);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::StorageError
        );
        exclusive.execute_batch("ROLLBACK;")?;

        let recorder = CatalogRecording::open(&path)?;
        let mut publisher = CatalogStatusPublisher::new(&path);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::StorageError
        );
        publisher.publish(CatalogRecorderHealth::Healthy);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );
        drop(recorder);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::NotConnected
        );
        Ok(())
    }

    /// 稼働中の復旧成功でだけ保存エラーを解除し、現在のロック状態を公開する。
    #[test]
    fn live_recovery_clears_storage_error_and_keeps_current_blocker()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let _recorder = CatalogRecording::open(&path)?;
        let mut publisher = CatalogStatusPublisher::new(&path);
        publisher.publish(CatalogRecorderHealth::StorageError);
        publisher.publish(CatalogRecorderHealth::Locked);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::StorageError
        );

        publisher.publish_recovered(CatalogRecorderHealth::Locked);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Locked
        );
        publisher.publish(CatalogRecorderHealth::Healthy);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );
        Ok(())
    }

    /// 不明な通知は表示せず、照会自体は通知ファイルを修正しない。
    #[test]
    fn invalid_marker_uses_checkpoint_and_lock_fallback() -> Result<(), Box<dyn std::error::Error>>
    {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let _recorder = CatalogRecording::open(&path)?;
        let status_path = health_path(&recording_lock_path(&path)?);
        fs::write(&status_path, b"storage_error\n")?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );
        assert_eq!(fs::read(&status_path)?, b"storage_error\n");
        Ok(())
    }

    /// Windowsで通知ファイルにアクセスできない場合は、待機と判定しない。
    #[cfg(windows)]
    #[test]
    fn inaccessible_marker_reports_unavailable() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::windows::fs::OpenOptionsExt;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let _recorder = CatalogRecording::open(&path)?;
        let mut publisher = CatalogStatusPublisher::new(&path);
        publisher.publish(CatalogRecorderHealth::Locked);
        let access = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(health_path(&recording_lock_path(&path)?))?;
        assert_eq!(read_catalog_recording_status(&path), Err(READ_ERROR));
        drop(access);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Locked
        );
        Ok(())
    }
}
