//! 案件のDBに作業区間を保存し、自動計測の復旧と確定済み記録の履歴を扱う。

mod edits;
mod lifecycle;

pub(crate) use edits::read_entry_for_edit;
pub use edits::{
    RecordingAssignment, RecordingEditError, RecordingRequest, RecordingRevision,
    RecordingRevisionKind, RecordingTargetEdit, RecordingValues, assign_unassigned, revisions,
    save_entry,
};
pub use lifecycle::{RecordingLifecycleAction, change_entry_status};

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{
    Connection, Error, OpenFlags, OptionalExtension, Result, Row, TransactionBehavior, params,
    params_from_iter, types::Value,
};
use serde::{Deserialize, Serialize};

use crate::projects::{
    APPLICATION_ID, CatalogError, CatalogSnapshot, ProjectCatalog, RECORDING_VIEW_SCHEMA_VERSION,
    SCHEMA_VERSION, read_snapshot, schema_identity,
};
use crate::recording_control::{connect_desktop, desktop_connected, stop_generation};
use crate::recording_status::{
    CatalogRecorderHealth, CatalogStatusPublisher, clear_vscode_window_status,
    recording_session_lock_path, vscode_window_lock_path,
};
use crate::report::ReportRanges;
use crate::storage::{GoogleDocument, GoogleDocumentService};
use crate::target_rules::validate_local_path;

/// 一度の履歴照会で表示する確定記録の最大件数。
pub const HISTORY_PAGE_SIZE: usize = 50;
const WRITE_TIMEOUT: Duration = Duration::from_millis(100);
const STARTUP_RECOVERY_ERROR: &str = "保留されている作業記録を復旧できませんでした。";
const REPORT_SPAN_START: &str = "json_extract(span.value, '$.start')";
const REPORT_SPAN_END: &str = "json_extract(span.value, '$.end')";

/// 確認済みの作業対象の種類。対象を指定しない手動記録も表す。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingSource {
    Vscode,
    Terminal,
    Chrome,
    Manual,
}

impl RecordingSource {
    /// 記録に保存する計測元コードを返す。
    fn code(self) -> &'static str {
        match self {
            Self::Vscode => "vscode",
            Self::Terminal => "terminal",
            Self::Chrome => "chrome",
            Self::Manual => "manual",
        }
    }

    /// SQLiteのコードから計測元を復元する。
    pub(crate) fn from_code(code: &str) -> Result<Self> {
        match code {
            "vscode" => Ok(Self::Vscode),
            "terminal" => Ok(Self::Terminal),
            "chrome" => Ok(Self::Chrome),
            "manual" => Ok(Self::Manual),
            _ => Err(Error::InvalidQuery),
        }
    }
}

/// 作業を確認した上で、案件に割り当てられなかった理由。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnassignedReason {
    ConflictingRules,
    UnconfirmedDirectory,
    ManuallyUnassigned,
}

impl UnassignedReason {
    /// 記録に保存する未分類理由のコードを返す。
    fn code(self) -> &'static str {
        match self {
            Self::ConflictingRules => "conflicting_rules",
            Self::UnconfirmedDirectory => "unconfirmed_directory",
            Self::ManuallyUnassigned => "manually_unassigned",
        }
    }

    /// SQLiteのコードから未分類理由を復元する。
    fn from_code(code: &str) -> Result<Self> {
        match code {
            "conflicting_rules" => Ok(Self::ConflictingRules),
            "unconfirmed_directory" => Ok(Self::UnconfirmedDirectory),
            "manually_unassigned" => Ok(Self::ManuallyUnassigned),
            _ => Err(Error::InvalidQuery),
        }
    }
}

/// 区間開始時の対象と案件判定。対象キーはローカル絶対パスまたはGoogle文書の種別とID。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RecordingTarget {
    pub source: RecordingSource,
    pub key: Option<String>,
    pub project_id: Option<i64>,
    pub unassigned_reason: Option<UnassignedReason>,
}

/// ターミナルで同一と確認できたセッションの、端末内だけで使うランダムな識別子。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalSessionKey(String);

impl TerminalSessionKey {
    /// ランダムな16バイトを、保存と伝送に使う小文字の16進数に変換する。
    pub fn from_bytes(bytes: [u8; 16]) -> Self {
        use std::fmt::Write;
        let mut key = String::with_capacity(32);
        for byte in bytes {
            write!(key, "{byte:02x}").expect("文字列への16進数書き込みに失敗しました");
        }
        Self(key)
    }

    /// 連携から受信した値で、固定長の小文字16進数だけを許可する。
    pub fn parse(key: &str) -> Option<Self> {
        is_opaque_identity(key).then(|| Self(key.to_owned()))
    }

    /// 保存と同一セッションの候補表示でだけ使う文字列表現を返す。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// ローカル連携が発行した識別子として安全な固定長の表記かを確認する。
pub(crate) fn is_opaque_identity(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

impl RecordingTarget {
    /// 計測元に適したキーを確認し、URL全体や未確認のパスが保存されることを防ぐ。
    fn has_valid_key(&self) -> bool {
        match (self.source, self.key.as_deref()) {
            (RecordingSource::Vscode | RecordingSource::Terminal, Some(path)) => {
                validate_local_path(path)
            }
            (RecordingSource::Chrome, Some(key)) => {
                key.split_once(':').is_some_and(|(service, id)| {
                    GoogleDocumentService::from_code(service)
                        .and_then(|service| GoogleDocument::new(service, id))
                        .is_some()
                })
            }
            (RecordingSource::Terminal, None) => true,
            (RecordingSource::Manual, None) => true,
            _ => false,
        }
    }
}

/// 区間を作成した方法。時刻や案件を編集した後も維持される。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingOrigin {
    Auto,
    Manual,
}

impl RecordingOrigin {
    /// SQLiteのコードから区間を作成した方法を復元する。
    fn from_code(code: &str) -> Result<Self> {
        match code {
            "auto" => Ok(Self::Auto),
            "manual" => Ok(Self::Manual),
            _ => Err(Error::InvalidQuery),
        }
    }
}

/// 確定済みの区間と編集版。時刻はUnixエポックからのUTCミリ秒。
#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RecordingEntry {
    pub id: i64,
    pub origin: RecordingOrigin,
    pub revision: i64,
    pub target: RecordingTarget,
    pub started_at_utc_ms: i64,
    pub ended_at_utc_ms: i64,
    #[serde(default)]
    pub deleted_at_utc_ms: Option<i64>,
    #[serde(default)]
    pub is_edited: bool,
}

/// 開始時刻が同じ記録も区別して、次のページを読み始める位置を表す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HistoryCursor {
    pub started_at_utc_ms: i64,
    pub id: i64,
}

/// 確定済み区間と、その区間に保存された案件の現在の名前。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryRecord {
    pub entry: RecordingEntry,
    pub project_name: Option<String>,
    pub terminal_session: Option<TerminalSessionKey>,
}

/// 新しい開始時刻から並べた確定区間と、後続がある場合の照会位置。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryPage {
    pub records: Vec<HistoryRecord>,
    pub next: Option<HistoryCursor>,
}

/// 表示する一覧ごとに、ページングの前に適用する記録の状態。
enum HistoryScope<'a> {
    Active,
    Deleted,
    Unassigned,
    Report {
        ranges: &'a ReportRanges,
        projects: &'a [i64],
        generation: &'a str,
    },
}

/// 一つの計測元の接続を保持し、案件DBの途中保存に必要な全体の使用権を管理する。
pub struct CatalogRecording {
    connection: Connection,
    writer: Option<File>,
    session: Option<RecordingSession>,
    stop_generation_at_start: i64,
    desktop: Option<PathBuf>,
}

/// 同じ計測元の重複接続を防ぐ使用権と、区間の書き込み時に利用する全体の使用権の場所。
struct RecordingSession {
    source: RecordingSource,
    _lock: File,
    writer_path: PathBuf,
    window_lock: Option<PathBuf>,
}

impl Drop for RecordingSession {
    /// 終了したウィンドウだけの観測ファイルを、本体や他のウィンドウへ影響させずに片付ける。
    fn drop(&mut self) {
        if let Some(path) = &self.window_lock {
            clear_vscode_window_status(path);
        }
    }
}

impl CatalogRecording {
    /// 案件DBを開き、使用権を取得してから、残った途中保存を復旧する。
    pub fn open(path: &Path) -> Result<Self> {
        let connection = Self::open_connection(path, false)?;
        let stop_generation_at_start = stop_generation(&connection)?;
        let lock_path = recording_lock_path(path).map_err(|_| open_failure())?;
        let writer = try_acquire_lock(&lock_path)?.ok_or_else(writer_busy)?;
        let mut recording = Self {
            connection,
            writer: Some(writer),
            session: None,
            stop_generation_at_start,
            desktop: None,
        };
        recording.finish_at_checkpoint()?;
        Ok(recording)
    }

    /// VS Codeの接続を開始し、状態表示へ接続と起動時の復旧結果を伝える。
    pub fn open_with_status(path: &Path) -> Result<(Self, CatalogStatusPublisher)> {
        Self::open_with_status_for_source(path, RecordingSource::Vscode)
    }

    /// 利用中のTimeInlay本体に接続し、同じ起動中だけ自動計測を許可する。
    pub fn open_connected_source(
        path: &Path,
        source: RecordingSource,
    ) -> Result<(Self, CatalogStatusPublisher)> {
        let desktop = connect_desktop(path).map_err(|_| open_failure())?;
        let (mut recording, status) = Self::open_with_status_for_source(path, source)?;
        recording.desktop = Some(desktop);
        Ok((recording, status))
    }

    /// 同じ本体に対して、照合済みのVS Codeウィンドウごとに観測を受け付ける。
    pub fn open_connected_vscode_window(
        path: &Path,
        window_key: &str,
    ) -> Result<(Self, CatalogStatusPublisher)> {
        let desktop = connect_desktop(path).map_err(|_| open_failure())?;
        let (mut recording, status) =
            Self::open_session(path, RecordingSource::Vscode, Some(window_key))?;
        recording.desktop = Some(desktop);
        Ok((recording, status))
    }

    /// 計測元の接続を開始する。他の計測元が書き込み中の場合は待機状態で接続する。
    pub fn open_with_status_for_source(
        path: &Path,
        source: RecordingSource,
    ) -> Result<(Self, CatalogStatusPublisher)> {
        Self::open_session(path, source, None)
    }

    /// ソースまたはVS Codeウィンドウの使用権と、全体で共有する確定の使用権を用意する。
    fn open_session(
        path: &Path,
        source: RecordingSource,
        window_key: Option<&str>,
    ) -> Result<(Self, CatalogStatusPublisher)> {
        if source == RecordingSource::Manual {
            return Err(Error::InvalidQuery);
        }
        let connection = Self::open_connection(path, source != RecordingSource::Vscode)?;
        // 案件計測中は保存競合で終了要求や復旧の確認を長時間止めない。
        connection.busy_timeout(WRITE_TIMEOUT)?;
        // 接続が見えた直後の終了要求も取りこぼさないよう、使用権取得前の世代を保持する。
        let stop_generation_at_start = stop_generation(&connection)?;
        let session_path = match window_key {
            Some(key) => vscode_window_lock_path(path, key),
            None => recording_session_lock_path(path, source),
        }
        .map_err(|_| open_failure())?;
        let lock = try_acquire_lock(&session_path)?.ok_or_else(writer_busy)?;
        let writer_path = recording_lock_path(path).map_err(|_| open_failure())?;
        let mut recording = Self {
            connection,
            writer: None,
            session: Some(RecordingSession {
                source,
                _lock: lock,
                writer_path,
                window_lock: window_key.map(|_| session_path.clone()),
            }),
            stop_generation_at_start,
            desktop: None,
        };
        let mut status = CatalogStatusPublisher::from_session_lock(session_path, source);
        if let Err(error) = recording.recover_available_checkpoint() {
            status.publish(CatalogRecorderHealth::StorageError);
            return Err(error);
        }
        status.publish(CatalogRecorderHealth::Healthy);
        if source == RecordingSource::Chrome && !status.published_healthy() {
            return Err(sqlite_failure(rusqlite::ffi::SQLITE_IOERR));
        }
        Ok((recording, status))
    }

    /// 指定された用途に合わせて案件DBを開く。履歴や集計を使う接続とは共有しない。
    fn open_connection(path: &Path, existing_only: bool) -> Result<Connection> {
        let catalog = if existing_only {
            ProjectCatalog::open_existing(path)
        } else {
            ProjectCatalog::open(path)
        };
        let connection = catalog
            .map_err(|error| match error {
                CatalogError::OtherDatabase | CatalogError::UnsupportedVersion => {
                    Error::InvalidQuery
                }
                _ => open_failure(),
            })?
            .into_connection();
        Ok(connection)
    }

    /// 明示された終了要求と、接続していた本体の終了を検出する。
    pub(crate) fn app_shutdown_requested(&self) -> Result<bool> {
        if self
            .desktop
            .as_ref()
            .is_some_and(|desktop| !desktop_connected(desktop).unwrap_or(false))
        {
            return Ok(true);
        }
        Ok(stop_generation(&self.connection)? != self.stop_generation_at_start)
    }

    /// 現在の案件と対象ルールを同じ読み取り時点から取得する。
    pub fn snapshot(&self) -> Result<CatalogSnapshot> {
        read_snapshot(&self.connection)
    }

    /// 復旧や移行を行わず、未削除の確定区間を開始時刻とIDの順に取得する。
    pub fn list(path: &Path) -> Result<Vec<RecordingEntry>> {
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let transaction = connection.transaction()?;
        let version = match schema_identity(&transaction)? {
            (APPLICATION_ID, 1) => return Ok(Vec::new()),
            (APPLICATION_ID, version @ 2..=SCHEMA_VERSION) => version,
            _ => return Err(Error::InvalidQuery),
        };
        let mut statement = transaction.prepare(&format!(
            "SELECT r.id, r.source, r.target_key, r.project_id, r.unassigned_reason,
                    r.started_at_utc_ms, r.ended_at_utc_ms, {}
             FROM recording_entry AS r WHERE {} ORDER BY r.started_at_utc_ms, r.id",
            entry_metadata_columns(version),
            active_entry_filter(version),
        ))?;
        statement.query_map([], read_entry)?.collect()
    }

    /// DBを読み取り専用で開き、未削除の確定区間と保存済みの案件IDに対応する名前を返す。
    pub fn history(path: &Path, before: Option<HistoryCursor>) -> Result<HistoryPage> {
        Self::history_page(path, before, HistoryScope::Active).map(Option::unwrap_or_default)
    }

    /// 削除済みで復元できる記録を、通常の履歴と同じ開始時刻・ID順で取得する。
    pub fn deleted_history(path: &Path, before: Option<HistoryCursor>) -> Result<HistoryPage> {
        Self::history_page(path, before, HistoryScope::Deleted).map(Option::unwrap_or_default)
    }

    /// 未削除かつ未分類の確定記録だけを、通常の履歴と同じ開始時刻・ID順で取得する。
    pub fn unassigned_history(path: &Path, before: Option<HistoryCursor>) -> Result<HistoryPage> {
        Self::history_page(path, before, HistoryScope::Unassigned).map(Option::unwrap_or_default)
    }

    /// 集計時と同じ世代で、選択した案件と半開期間に重なる確定記録を取得する。
    pub(crate) fn report_history(
        path: &Path,
        before: Option<HistoryCursor>,
        ranges: &ReportRanges,
        projects: &[i64],
        generation: &str,
    ) -> Result<Option<HistoryPage>> {
        Self::history_page(
            path,
            before,
            HistoryScope::Report {
                ranges,
                projects,
                generation,
            },
        )
    }

    /// 読み取り専用のスナップショットから、指定された状態の履歴を読み取る。
    fn history_page(
        path: &Path,
        before: Option<HistoryCursor>,
        scope: HistoryScope<'_>,
    ) -> Result<Option<HistoryPage>> {
        if before.is_some_and(|cursor| cursor.id <= 0) {
            return Err(Error::InvalidQuery);
        }
        let Some(mut connection) = read_only_connection(path)? else {
            return Ok(match scope {
                HistoryScope::Report { generation, .. } if generation != "empty" => None,
                _ => Some(HistoryPage::default()),
            });
        };
        let transaction = connection.transaction()?;
        let version = match schema_identity(&transaction)? {
            (APPLICATION_ID, version @ 1..=SCHEMA_VERSION) => version,
            _ => return Err(Error::InvalidQuery),
        };
        if let HistoryScope::Report { generation, .. } = scope
            && generation != recording_generation(&transaction, version)?
        {
            return Ok(None);
        }
        if version == 1 {
            return Ok(Some(HistoryPage::default()));
        }
        let mut bindings = vec![
            Value::from(before.map(|cursor| cursor.started_at_utc_ms)),
            Value::from(before.map(|cursor| cursor.id)),
            Value::from(HISTORY_PAGE_SIZE as i64 + 1),
        ];
        let mut span_join = "";
        let mut started_at = "r.started_at_utc_ms";
        let mut ended_at = "r.ended_at_utc_ms";
        let report_started_at;
        let report_ended_at;
        let report_filter;
        let entry_filter = match scope {
            HistoryScope::Active => active_entry_filter(version),
            HistoryScope::Deleted if version < 4 => return Ok(Some(HistoryPage::default())),
            HistoryScope::Deleted => "r.deleted_at_utc_ms IS NOT NULL",
            HistoryScope::Unassigned if version < 4 => "r.project_id IS NULL",
            HistoryScope::Unassigned => "r.deleted_at_utc_ms IS NULL AND r.project_id IS NULL",
            HistoryScope::Report {
                ranges, projects, ..
            } => {
                let Some((start, end)) = ranges.bounds() else {
                    return Ok(Some(HistoryPage::default()));
                };
                if projects.is_empty() {
                    return Ok(Some(HistoryPage::default()));
                }
                let projects = serde_json::to_string(projects).map_err(|_| Error::InvalidQuery)?;
                let active = active_entry_filter(version);
                if let Some(spans) = ranges.disjoint_json().map_err(|_| Error::InvalidQuery)? {
                    // 選択外の日を挟む記録は、該当する各片をページング前に作る。
                    bindings.extend([Value::from(spans), Value::from(projects)]);
                    span_join = "JOIN json_each(?4) AS span";
                    report_started_at = format!("MAX(r.started_at_utc_ms, {REPORT_SPAN_START})");
                    report_ended_at = format!("MIN(r.ended_at_utc_ms, {REPORT_SPAN_END})");
                    started_at = &report_started_at;
                    ended_at = &report_ended_at;
                    report_filter = format!(
                        "{active} AND r.started_at_utc_ms < {REPORT_SPAN_END}
                         AND r.ended_at_utc_ms > {REPORT_SPAN_START}
                         AND r.project_id IN (SELECT value FROM json_each(?5))"
                    );
                } else {
                    bindings.extend([Value::from(start), Value::from(end), Value::from(projects)]);
                    report_filter = format!(
                        "{active} AND r.started_at_utc_ms < ?5 AND r.ended_at_utc_ms > ?4
                         AND r.project_id IN (SELECT value FROM json_each(?6))"
                    );
                }
                &report_filter
            }
        };
        let mut records = transaction
            .prepare(&format!(
                "SELECT r.id, r.source, r.target_key, r.project_id, r.unassigned_reason,
                        {started_at}, {ended_at}, {}, p.name, {}
                 FROM recording_entry AS r
                 {span_join}
                 LEFT JOIN project AS p ON p.id = r.project_id
                 WHERE {} AND (?1 IS NULL OR ({started_at}, r.id) < (?1, ?2))
                 ORDER BY {started_at} DESC, r.id DESC
                 LIMIT ?3",
                entry_metadata_columns(version),
                if version >= RECORDING_VIEW_SCHEMA_VERSION {
                    "r.terminal_session_key"
                } else {
                    "NULL"
                },
                entry_filter,
            ))?
            .query_map(params_from_iter(bindings), |row| {
                Ok(HistoryRecord {
                    entry: read_entry(row)?,
                    project_name: row.get(11)?,
                    terminal_session: row
                        .get::<_, Option<String>>(12)?
                        .as_deref()
                        .and_then(TerminalSessionKey::parse),
                })
            })?
            .collect::<Result<Vec<_>>>()?;
        transaction.commit()?;

        let next = if records.len() > HISTORY_PAGE_SIZE {
            records.pop();
            records.last().map(|record| HistoryCursor {
                started_at_utc_ms: record.entry.started_at_utc_ms,
                id: record.entry.id,
            })
        } else {
            None
        };
        Ok(Some(HistoryPage { records, next }))
    }

    /// 新しい区間にIDを発行し、対象・案件判定と開始時刻を途中保存する。
    pub fn begin(&mut self, target: &RecordingTarget, at_utc_ms: i64) -> Result<()> {
        self.try_begin(target, at_utc_ms, None)?
            .then_some(())
            .ok_or_else(writer_busy)
    }

    /// 他の計測元が書き込み中なら待機を返す。使用権を取れた場合だけ旧区間を復旧して開始する。
    pub(crate) fn try_begin(
        &mut self,
        target: &RecordingTarget,
        at_utc_ms: i64,
        terminal_session: Option<&TerminalSessionKey>,
    ) -> Result<bool> {
        self.validate_session_target(target)?;
        let taking_writer = self.writer.is_none();
        if !self.try_acquire_writer()? {
            return Ok(false);
        }
        if taking_writer {
            Self::finish_pending(&mut self.connection, None)?;
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::insert_checkpoint(&transaction, target, at_utc_ms, terminal_session)?;
        transaction.commit()?;
        Ok(true)
    }

    /// 失敗した開始と同じ書き込みを確認し、試した区間とID発行をロールバックする。
    pub(crate) fn check_begin(
        &mut self,
        target: &RecordingTarget,
        at_utc_ms: i64,
        terminal_session: Option<&TerminalSessionKey>,
    ) -> Result<()> {
        self.validate_session_target(target)?;
        if !self.try_acquire_writer()? {
            return Err(writer_busy());
        }
        if self.session.is_some() {
            // 取得直後の旧区間の確定が失敗した場合も、この使用権内で先に復旧する。
            Self::finish_pending(&mut self.connection, None)?;
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::insert_checkpoint(&transaction, target, at_utc_ms, terminal_session)?;
        transaction.rollback()?;
        self.release_shared_writer();
        Ok(())
    }

    /// セッションの計測元と、途中保存に書き込む計測元が一致することを確認する。
    fn validate_session_target(&self, target: &RecordingTarget) -> Result<()> {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.source != target.source)
        {
            return Err(Error::InvalidQuery);
        }
        Ok(())
    }

    /// 全体の使用権をノンブロッキングで取得し、既に自分が持つ場合はそのまま使う。
    fn try_acquire_writer(&mut self) -> Result<bool> {
        if self.writer.is_none() {
            let session = self.session.as_ref().ok_or(Error::InvalidQuery)?;
            self.writer = try_acquire_lock(&session.writer_path)?;
        }
        Ok(self.writer.is_some())
    }

    /// 共有計測の確定後は、別の接続が次の区間を開始できるように使用権を解放する。
    fn release_shared_writer(&mut self) {
        if self.session.is_some() {
            self.writer = None;
        }
    }

    /// 接続を開始するときは、ほかの計測元が書き込みをしていない場合だけ途中保存を復旧する。
    fn recover_available_checkpoint(&mut self) -> Result<()> {
        if self.try_acquire_writer()? {
            self.finish_at_checkpoint()?;
        }
        Ok(())
    }

    /// 復旧時は使用権内で確定する。他の計測元が使用中なら書き込み可否だけを確認する。
    pub(crate) fn recover_at_checkpoint(&mut self) -> Result<()> {
        if self.try_acquire_writer()? {
            self.finish_at_checkpoint()
        } else {
            self.connection
                .transaction_with_behavior(TransactionBehavior::Immediate)?
                .commit()
        }
    }

    /// 対象を検証して、トランザクション内で途中保存を作る。
    fn insert_checkpoint(
        connection: &Connection,
        target: &RecordingTarget,
        at_utc_ms: i64,
        terminal_session: Option<&TerminalSessionKey>,
    ) -> Result<()> {
        if target.source == RecordingSource::Manual || !target.has_valid_key() {
            return Err(Error::InvalidQuery);
        }
        connection.execute(
            "INSERT INTO recording_checkpoint
                (source, target_key, project_id, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms, terminal_session_key)
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![target.source.code(), target.key, target.project_id,
                target.unassigned_reason.map(UnassignedReason::code), at_utc_ms,
                terminal_session.map(TerminalSessionKey::as_str)],
        )?;
        Ok(())
    }

    /// 同じ区間IDに、最後に確認した時刻を後戻りさせずに保存する。
    pub fn checkpoint(&mut self, at_utc_ms: i64) -> Result<()> {
        if self.writer.is_none() {
            return Err(Error::InvalidQuery);
        }
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = transaction.execute(
            "UPDATE recording_checkpoint SET last_saved_at_utc_ms = ?1 WHERE last_saved_at_utc_ms <= ?1",
            [at_utc_ms],
        )?;
        if changed != 1 {
            return Err(Error::QueryReturnedNoRows);
        }
        transaction.commit()
    }

    /// 観測できた終了時刻で区間を確定する。
    pub fn finish(&mut self, end_at_utc_ms: i64) -> Result<()> {
        self.finish_owned(Some(end_at_utc_ms))
    }

    /// 観測を失ったときは最後に保存できた時刻までを確定する。
    pub fn finish_at_checkpoint(&mut self) -> Result<()> {
        self.finish_owned(None)
    }

    /// 自分が使用権を持つ区間だけを確定し、失敗時は復旧のために使用権を維持する。
    fn finish_owned(&mut self, end_at_utc_ms: Option<i64>) -> Result<()> {
        if self.writer.is_some() {
            Self::finish_pending(&mut self.connection, end_at_utc_ms)?;
            self.release_shared_writer();
        }
        Ok(())
    }

    /// 1秒以上の区間を同じIDで確定し、途中保存の削除まで同じトランザクションで行う。
    fn finish_pending(connection: &mut Connection, end_at_utc_ms: Option<i64>) -> Result<()> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let last_saved_at_utc_ms: Option<i64> = transaction
            .query_row(
                "SELECT last_saved_at_utc_ms FROM recording_checkpoint",
                [],
                |row| row.get(0),
            )
            .optional()?;
        let Some(last_saved_at_utc_ms) = last_saved_at_utc_ms else {
            return transaction.commit();
        };
        let end_at_utc_ms = end_at_utc_ms.unwrap_or(last_saved_at_utc_ms);
        if end_at_utc_ms < last_saved_at_utc_ms {
            return Err(Error::InvalidQuery);
        }
        let session_column = if schema_identity(&transaction)?.1 >= RECORDING_VIEW_SCHEMA_VERSION {
            ", terminal_session_key"
        } else {
            ""
        };
        transaction.execute(
            &format!("INSERT INTO recording_entry
                (id, source, target_key, project_id, unassigned_reason, started_at_utc_ms, ended_at_utc_ms{session_column})
             SELECT id, source, target_key, project_id, unassigned_reason, started_at_utc_ms, ?1{session_column}
             FROM recording_checkpoint WHERE ?1 - started_at_utc_ms >= 1000"),
            [end_at_utc_ms],
        )?;
        transaction.execute("DELETE FROM recording_checkpoint", [])?;
        transaction.commit()
    }
}

/// UTCの両端で範囲検索し、分断された期間だけは実際の区間と重なる記録に絞るSQL。
pub(crate) fn report_overlap_sql(start: u8, end: u8, spans: u8) -> String {
    format!(
        "r.started_at_utc_ms < ?{end} AND r.ended_at_utc_ms > ?{start}
         AND (?{spans} IS NULL OR EXISTS (
             SELECT 1 FROM json_each(?{spans}) AS span
             WHERE r.started_at_utc_ms < {REPORT_SPAN_END} AND r.ended_at_utc_ms > {REPORT_SPAN_START}
         ))"
    )
}

/// アプリ起動時に、他の計測元が使用していない場合だけ保留中の区間を一度確定する。
pub fn recover_catalog_on_startup(path: &Path) -> std::result::Result<(), &'static str> {
    recover_startup_checkpoint(path).map_err(|_| STARTUP_RECOVERY_ERROR)
}

/// 未作成のDBを作らず、書き込み権の競合時は稼働中の計測に任せる。
fn recover_startup_checkpoint(path: &Path) -> Result<()> {
    let Some(mut connection) = read_only_connection(path)? else {
        return Ok(());
    };
    connection.busy_timeout(WRITE_TIMEOUT)?;
    let transaction = connection.transaction()?;
    match schema_identity(&transaction)? {
        (APPLICATION_ID, 1) => return Ok(()),
        (APPLICATION_ID, 2..=SCHEMA_VERSION) => {}
        (0, 0)
            if !transaction.query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema)",
                [],
                |row| row.get::<_, bool>(0),
            )? =>
        {
            return Ok(());
        }
        _ => return Err(Error::InvalidQuery),
    }
    let pending: bool = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM recording_checkpoint)",
        [],
        |row| row.get(0),
    )?;
    transaction.commit()?;
    if !pending {
        return Ok(());
    }
    let lock_path = recording_lock_path(path).map_err(|_| open_failure())?;
    let Some(_writer) = try_acquire_lock(&lock_path)? else {
        return Ok(());
    };
    let mut recording = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    recording.busy_timeout(WRITE_TIMEOUT)?;
    if !matches!(
        schema_identity(&recording)?,
        (APPLICATION_ID, 2..=SCHEMA_VERSION)
    ) {
        return Err(Error::InvalidQuery);
    }
    recording.pragma_update(None, "foreign_keys", true)?;
    CatalogRecording::finish_pending(&mut recording, None)
}

/// 履歴の状態列を、旧版DBでは移行せずに従来の値から補う。
fn entry_metadata_columns(version: i64) -> &'static str {
    match version {
        2 => "'auto', 0, NULL, 0",
        3 => "r.origin, r.revision, NULL, (r.revision > 0)",
        _ => "r.origin, r.revision, r.deleted_at_utc_ms, r.is_edited",
    }
}

/// 通常の履歴から削除済みを除き、削除状態のない旧版の記録をそのまま返す。
fn active_entry_filter(version: i64) -> &'static str {
    if version < 4 {
        "1"
    } else {
        "r.deleted_at_utc_ms IS NULL"
    }
}

/// DBを作成せずに開き、ファイルが存在しない場合だけ空の結果を返す。
pub(crate) fn read_only_connection(path: &Path) -> Result<Option<Connection>> {
    match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(connection) => Ok(Some(connection)),
        Err(error)
            if error.sqlite_error_code() == Some(rusqlite::ErrorCode::CannotOpen)
                && fs::symlink_metadata(path)
                    .is_err_and(|error| error.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// 途中保存を含めず、確定済み記録が変更された世代を読み取り専用で取得する。
pub fn read_recording_generation(path: &Path) -> Result<String> {
    let Some(mut connection) = read_only_connection(path)? else {
        return Ok("empty".to_owned());
    };
    let transaction = connection.transaction()?;
    match schema_identity(&transaction)? {
        (APPLICATION_ID, version @ 1..=SCHEMA_VERSION) => {
            recording_generation(&transaction, version)
        }
        (0, 0) => Ok("empty".to_owned()),
        _ => Err(Error::InvalidQuery),
    }
}

/// 確定済み記録を読むトランザクションと同じ時点の世代を取得する。
pub(crate) fn recording_generation(connection: &Connection, version: i64) -> Result<String> {
    match version {
        RECORDING_VIEW_SCHEMA_VERSION..=SCHEMA_VERSION => {
            let generation: i64 = connection.query_row(
                "SELECT generation FROM recording_view WHERE slot = 1",
                [],
                |row| row.get(0),
            )?;
            Ok(format!("generation:{generation}"))
        }
        2..RECORDING_VIEW_SCHEMA_VERSION => {
            let last_id: i64 = connection.query_row(
                "SELECT COALESCE(MAX(id), 0) FROM recording_entry",
                [],
                |row| row.get(0),
            )?;
            Ok(format!("legacy:{last_id}"))
        }
        1 => Ok("empty".to_owned()),
        _ => Err(Error::InvalidQuery),
    }
}

/// 同じ案件DBを開く各プロセスが使用する、正規パスに基づくロックファイル名を返す。
pub(crate) fn recording_lock_path(path: &Path) -> std::io::Result<PathBuf> {
    let mut lock_path = path.canonicalize()?.into_os_string();
    lock_path.push(".recording.lock");
    Ok(lock_path.into())
}

/// 使用権を待たずに取得する。すでに使用中の場合は書き込みを行わない。
fn try_acquire_lock(path: &Path) -> Result<Option<File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|_| open_failure())?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(_)) => Err(sqlite_failure(rusqlite::ffi::SQLITE_IOERR_LOCK)),
    }
}

/// 保存先を確認できない場合に、パスを含まないSQLiteのエラーを返す。
fn open_failure() -> Error {
    sqlite_failure(rusqlite::ffi::SQLITE_CANTOPEN)
}

/// 使用権の競合で接続または明示的な区間開始ができないことを伝える。
fn writer_busy() -> Error {
    sqlite_failure(rusqlite::ffi::SQLITE_BUSY)
}

/// DBやロックファイルのパスを含まないSQLiteエラーに変換する。
fn sqlite_failure(code: i32) -> Error {
    Error::SqliteFailure(rusqlite::ffi::Error::new(code), None)
}

/// 確定時のデータから、案件判定も含む一件の区間を復元する。
fn read_entry(row: &Row<'_>) -> Result<RecordingEntry> {
    let source: String = row.get(1)?;
    let reason: Option<String> = row.get(4)?;
    let origin: String = row.get(7)?;
    Ok(RecordingEntry {
        id: row.get(0)?,
        origin: RecordingOrigin::from_code(&origin)?,
        revision: row.get(8)?,
        target: RecordingTarget {
            source: RecordingSource::from_code(&source)?,
            key: row.get(2)?,
            project_id: row.get(3)?,
            unassigned_reason: reason
                .as_deref()
                .map(UnassignedReason::from_code)
                .transpose()?,
        },
        started_at_utc_ms: row.get(5)?,
        ended_at_utc_ms: row.get(6)?,
        deleted_at_utc_ms: row.get(9)?,
        is_edited: row.get(10)?,
    })
}

#[cfg(test)]
mod tests {
    //! 隔離したDBで、互換性、使用権、同じIDの復旧と失敗時の動作を検証する。

    use crate::projects::{ProjectInput, ProjectStatus, RuleInput, RuleTarget};

    use super::*;

    /// 作業が確認でき、現在位置だけ不明なターミナルの区間を作る。
    fn unknown_directory() -> RecordingTarget {
        RecordingTarget {
            source: RecordingSource::Terminal,
            key: None,
            project_id: None,
            unassigned_reason: Some(UnassignedReason::UnconfirmedDirectory),
        }
    }

    /// v1の案件とルールが移行され、別の計測が区間を復旧せず、ルール変更後も元の割当を保持する。
    #[test]
    fn migrates_v1_and_recovers_the_saved_interval_once()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(include_str!("../migrations/catalog/001_initial.sql"))?;
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        connection.pragma_update(None, "user_version", 1_i64)?;
        connection.execute_batch(
            "INSERT INTO project (id, name, status, tracking_enabled) VALUES (7, '架空の案件', 'finished', 1);
             INSERT INTO target_rule (id, project_id, kind, google_service, google_document_id)
             VALUES (4, 7, 'google_document', 'sheets', 'Example_A');",
        )?;
        assert!(CatalogRecording::list(&path)?.is_empty());
        assert_eq!(
            CatalogRecording::history(&path, None)?,
            HistoryPage::default()
        );
        assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, 1));
        drop(connection);

        let mut recording = CatalogRecording::open(&path)?;
        let snapshot = recording.snapshot()?;
        assert_eq!(snapshot.projects[0].id, 7);
        assert_eq!(snapshot.projects[0].status, ProjectStatus::Finished);
        assert!(snapshot.projects[0].tracking_enabled);
        assert_eq!(snapshot.rules[0].id, 4);
        assert_eq!(
            snapshot.rules[0].target,
            RuleTarget::GoogleDocument {
                service: GoogleDocumentService::Sheets,
                document_id: "Example_A".to_owned(),
            }
        );
        let target = RecordingTarget {
            source: RecordingSource::Chrome,
            key: Some("sheets:Example_A".to_owned()),
            project_id: Some(7),
            unassigned_reason: None,
        };
        recording.begin(&target, 1000)?;
        recording.checkpoint(2400)?;
        let id: i64 =
            recording
                .connection
                .query_row("SELECT id FROM recording_checkpoint", [], |row| row.get(0))?;

        let busy = CatalogRecording::open(&path)
            .err()
            .and_then(|error| error.sqlite_error_code());
        assert_eq!(busy, Some(rusqlite::ErrorCode::DatabaseBusy));
        ProjectCatalog::open(&path)?.remove_rule(4)?;
        assert!(recording.snapshot()?.rules.is_empty());
        assert!(CatalogRecording::list(&path)?.is_empty());
        drop(recording);

        drop(CatalogRecording::open(&path)?);
        drop(CatalogRecording::open(&path)?);
        assert_eq!(
            CatalogRecording::list(&path)?,
            [RecordingEntry {
                id,
                origin: RecordingOrigin::Auto,
                revision: 0,
                deleted_at_utc_ms: None,
                is_edited: false,
                target,
                started_at_utc_ms: 1000,
                ended_at_utc_ms: 2400,
            }]
        );
        Ok(())
    }

    /// Chromeは既存DBを使い、同じ計測元の重複だけを接続時に拒否する。
    #[test]
    fn chrome_uses_an_existing_catalog_and_does_not_exclude_other_sources()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        assert!(
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Chrome).is_err()
        );
        assert!(!path.exists());
        fs::write(&path, [])?;
        assert!(
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Chrome).is_err()
        );
        assert_eq!(fs::metadata(&path)?.len(), 0);

        drop(ProjectCatalog::open(&path)?);
        let (chrome, mut status) =
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Chrome)?;
        let duplicate =
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Chrome)
                .err()
                .and_then(|error| error.sqlite_error_code());
        assert_eq!(duplicate, Some(rusqlite::ErrorCode::DatabaseBusy));
        let _vscode = CatalogRecording::open_with_status(&path)?;
        let _terminal =
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Terminal)?;
        assert!(
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Manual).is_err()
        );
        status.publish(CatalogRecorderHealth::Disconnected);
        drop(chrome);
        assert!(
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Chrome).is_ok()
        );
        Ok(())
    }

    /// 確定成功でだけ世代を進め、異常終了から復旧するときもセッションの候補を保つ。
    #[test]
    fn recording_view_changes_only_on_commit_and_keeps_confirmed_terminal_session()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        assert_eq!(read_recording_generation(&path)?, "empty");
        let mut recording = CatalogRecording::open(&path)?;
        let session = TerminalSessionKey::from_bytes([0x4a; 16]);
        assert_eq!(read_recording_generation(&path)?, "generation:0");
        assert!(recording.try_begin(&unknown_directory(), 1_000, Some(&session))?);
        recording.checkpoint(2_500)?;
        assert_eq!(read_recording_generation(&path)?, "generation:0");

        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER block_checkpoint_removal BEFORE DELETE ON recording_checkpoint
             BEGIN SELECT RAISE(ABORT, '試験用の途中保存削除失敗'); END;",
        )?;
        assert!(recording.finish_at_checkpoint().is_err());
        assert_eq!(read_recording_generation(&path)?, "generation:0");
        assert!(
            CatalogRecording::unassigned_history(&path, None)?
                .records
                .is_empty()
        );
        connection.execute_batch("DROP TRIGGER block_checkpoint_removal;")?;
        drop(recording);

        recover_catalog_on_startup(&path)?;
        recover_catalog_on_startup(&path)?;
        let page = CatalogRecording::unassigned_history(&path, None)?;
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].terminal_session.as_ref(), Some(&session));
        assert_eq!(page.records[0].entry.ended_at_utc_ms, 2_500);
        assert_eq!(read_recording_generation(&path)?, "generation:1");
        Ok(())
    }

    /// セッション列を持たない旧版でも、起動時復旧の後にその記録を引き継げる。
    #[test]
    fn recovers_a_legacy_checkpoint_before_recording_view_migration()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("catalog.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(concat!(
            include_str!("../migrations/catalog/001_initial.sql"),
            include_str!("../migrations/catalog/002_auto_recording.sql")
        ))?;
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        connection.pragma_update(None, "user_version", 2)?;
        connection.execute_batch(
            "INSERT INTO recording_checkpoint
               (id, source, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms)
               VALUES (7, 'terminal', 'unconfirmed_directory', 1_000, 2_500);",
        )?;
        assert_eq!(read_recording_generation(&path)?, "legacy:0");
        recover_catalog_on_startup(&path)?;
        assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, 2));
        assert_eq!(read_recording_generation(&path)?, "legacy:7");
        drop(connection);
        drop(ProjectCatalog::open(&path)?);
        let linked = CatalogRecording::unassigned_history(&path, None)?.records;
        assert_eq!(linked.len(), 1);
        assert_eq!(linked[0].entry.id, 7);
        assert_eq!(linked[0].terminal_session, None);
        assert_eq!(read_recording_generation(&path)?, "generation:0");
        Ok(())
    }

    /// 他の連携は接続・再試行できるが、書き込みに失敗した元の区間へは干渉しない。
    #[test]
    fn writer_is_shared_only_after_finalization_succeeds()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        drop(ProjectCatalog::open(&path)?);
        let (mut terminal, _) =
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Terminal)?;
        let mut target = unknown_directory();
        assert!(terminal.try_begin(&target, 1_000, None)?);
        terminal.checkpoint(2_500)?;
        let (mut chrome, _) =
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Chrome)?;
        assert!(chrome.try_begin(&target, 3_000, None).is_err());
        target = RecordingTarget {
            source: RecordingSource::Chrome,
            key: Some("docs:Trial_Handoff".to_owned()),
            project_id: None,
            unassigned_reason: Some(UnassignedReason::ConflictingRules),
        };
        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER block_finalize AFTER DELETE ON recording_checkpoint
             BEGIN SELECT RAISE(FAIL, '試験中の確定失敗'); END;",
        )?;
        assert!(terminal.finish_at_checkpoint().is_err());
        assert!(!chrome.try_begin(&target, 3_000, None)?);
        chrome.finish_at_checkpoint()?;
        chrome.recover_at_checkpoint()?;
        assert!(CatalogRecording::list(&path)?.is_empty());
        let checkpoint: (i64, i64) = connection.query_row(
            "SELECT id, last_saved_at_utc_ms FROM recording_checkpoint",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(checkpoint, (1, 2_500));

        connection.execute_batch("DROP TRIGGER block_finalize;")?;
        terminal.finish_at_checkpoint()?;
        assert!(chrome.try_begin(&target, 3_500, None)?);
        chrome.checkpoint(4_700)?;
        chrome.finish_at_checkpoint()?;
        let records = CatalogRecording::list(&path)?;
        assert_eq!(records.len(), 2);
        assert_eq!(
            (records[0].id, records[0].ended_at_utc_ms),
            (checkpoint.0, checkpoint.1)
        );
        assert_eq!(records[1].target, target);
        assert_eq!(
            (records[1].started_at_utc_ms, records[1].ended_at_utc_ms),
            (3_500, 4_700)
        );
        Ok(())
    }

    /// 起動時の復旧で使用中の区間に干渉せず、終了後は同じIDを一度だけ確定する。
    #[test]
    fn startup_recovery_leaves_missing_idle_and_live_catalogs_untouched()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        recover_catalog_on_startup(&path)?;
        assert_eq!(fs::read_dir(directory.path())?.count(), 0);

        let connection = Connection::open(&path)?;
        connection.execute_batch(include_str!("../migrations/catalog/001_initial.sql"))?;
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        connection.pragma_update(None, "user_version", 1_i64)?;
        drop(connection);
        let initial = fs::read(&path)?;
        recover_catalog_on_startup(&path)?;
        assert_eq!(fs::read(&path)?, initial);
        assert!(!recording_lock_path(&path)?.exists());

        let (mut recorder, _) =
            CatalogRecording::open_with_status_for_source(&path, RecordingSource::Terminal)?;
        assert!(recorder.try_begin(&unknown_directory(), 1_000, None)?);
        recorder.checkpoint(2_500)?;
        recover_catalog_on_startup(&path)?;
        assert!(CatalogRecording::list(&path)?.is_empty());
        drop(recorder);
        recover_catalog_on_startup(&path)?;
        recover_catalog_on_startup(&path)?;
        let records = CatalogRecording::list(&path)?;
        assert_eq!(records.len(), 1);
        assert_eq!(
            (
                records[0].id,
                records[0].started_at_utc_ms,
                records[0].ended_at_utc_ms
            ),
            (1, 1_000, 2_500)
        );
        Ok(())
    }

    /// 起動時に復旧へ失敗した場合は理由を保持し、成功した起動で同じ区間を一度だけ確定する。
    #[cfg(windows)]
    #[test]
    fn reports_failed_startup_recovery_until_next_success()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        use crate::recording_status::{CatalogRecordingStatus, read_catalog_recording_status};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut recording = CatalogRecording::open(&path)?;
        recording.begin(&unknown_directory(), 1000)?;
        recording.checkpoint(2400)?;
        drop(recording);

        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER block_recovery BEFORE INSERT ON recording_entry
             BEGIN
                SELECT RAISE(ABORT, '試験中に区間の復旧を拒否しました');
             END;",
        )?;
        assert!(CatalogRecording::open_with_status(&path).is_err());
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::StorageError
        );
        assert!(CatalogRecording::list(&path)?.is_empty());

        connection.execute_batch("DROP TRIGGER block_recovery;")?;
        let (recording, _) = CatalogRecording::open_with_status(&path)?;
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::Waiting
        );
        drop(recording);
        let entries = CatalogRecording::list(&path)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].started_at_utc_ms, 1000);
        assert_eq!(entries[0].ended_at_utc_ms, 2400);
        assert_eq!(
            read_catalog_recording_status(&path)?,
            CatalogRecordingStatus::NotConnected
        );
        Ok(())
    }

    /// 確定時の失敗や逆向きの時刻では途中保存を破棄せず、同じIDで再試行できる。
    #[test]
    fn rolls_back_a_failed_finalization_and_preserves_the_checkpoint()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut recording = CatalogRecording::open(&path)?;
        let target = unknown_directory();
        recording.begin(&target, 1000)?;
        recording.checkpoint(2300)?;
        assert!(recording.checkpoint(1800).is_err());
        assert!(recording.finish(2000).is_err());
        recording.connection.execute_batch(
            "CREATE TEMP TRIGGER block_checkpoint_deletion AFTER DELETE ON recording_checkpoint
             BEGIN
                SELECT RAISE(FAIL, '試験中に途中保存の削除を拒否しました');
             END;",
        )?;
        assert!(recording.finish(2600).is_err());
        assert!(CatalogRecording::list(&path)?.is_empty());
        let pending: (i64, i64) = recording.connection.query_row(
            "SELECT id, last_saved_at_utc_ms FROM recording_checkpoint",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!(pending.1, 2300);
        recording
            .connection
            .execute_batch("DROP TRIGGER block_checkpoint_deletion;")?;
        recording.finish(2600)?;
        assert_eq!(
            CatalogRecording::list(&path)?,
            [RecordingEntry {
                id: pending.0,
                origin: RecordingOrigin::Auto,
                revision: 0,
                deleted_at_utc_ms: None,
                is_edited: false,
                target,
                started_at_utc_ms: 1000,
                ended_at_utc_ms: 2600,
            }]
        );
        Ok(())
    }

    /// 不正な対象と案件の組を保存せず、短い区間の破棄後も発行済みIDを再利用しない。
    #[test]
    fn validates_recording_targets_and_never_reuses_issued_ids()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut recording = CatalogRecording::open(&path)?;
        let first = unknown_directory();
        assert!(
            recording
                .begin(
                    &RecordingTarget {
                        source: RecordingSource::Vscode,
                        ..first.clone()
                    },
                    0
                )
                .is_err()
        );
        let second = RecordingTarget {
            source: RecordingSource::Chrome,
            key: Some("docs:CaseSensitive_A".to_owned()),
            project_id: None,
            unassigned_reason: Some(UnassignedReason::ConflictingRules),
        };
        assert!(
            recording
                .begin(
                    &RecordingTarget {
                        key: Some("https://docs.google.com/document/d/Example/edit".to_owned()),
                        ..second.clone()
                    },
                    0
                )
                .is_err()
        );
        assert!(
            recording
                .begin(
                    &RecordingTarget {
                        project_id: Some(1),
                        unassigned_reason: None,
                        ..second.clone()
                    },
                    0
                )
                .is_err()
        );

        recording.begin(&first, 1000)?;
        assert!(recording.begin(&second, 1100).is_err());
        let first_id: i64 =
            recording
                .connection
                .query_row("SELECT id FROM recording_checkpoint", [], |row| row.get(0))?;
        recording.finish(1999)?;
        assert!(CatalogRecording::list(&path)?.is_empty());
        recording.begin(&second, 3000)?;
        recording.finish(4000)?;
        let records = CatalogRecording::list(&path)?;
        assert_eq!(records.len(), 1);
        assert!(records[0].id > first_id);
        assert_eq!(records[0].target, second);
        Ok(())
    }

    /// 開始時刻の一致がページ境界にあっても、同じ記録を繰り返さずに続きを返す。
    #[test]
    fn history_paginates_tied_records_by_time_then_id()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut recording = CatalogRecording::open(&path)?;
        let target = unknown_directory();
        recording.begin(&target, 3000)?;
        recording.finish(4000)?;
        for _ in 0..HISTORY_PAGE_SIZE {
            recording.begin(&target, 2000)?;
            recording.finish(3000)?;
        }
        recording.begin(&target, 1000)?;
        recording.finish(2000)?;

        let first = CatalogRecording::history(&path, None)?;
        let expected_ids = std::iter::once(1)
            .chain((3..=HISTORY_PAGE_SIZE as i64 + 1).rev())
            .collect::<Vec<_>>();
        assert_eq!(
            first
                .records
                .iter()
                .map(|record| record.entry.id)
                .collect::<Vec<_>>(),
            expected_ids
        );
        assert_eq!(
            first.next,
            Some(HistoryCursor {
                started_at_utc_ms: 2000,
                id: 3
            })
        );

        let second = CatalogRecording::history(&path, first.next)?;
        assert_eq!(
            second
                .records
                .iter()
                .map(|record| record.entry.id)
                .collect::<Vec<_>>(),
            [2, HISTORY_PAGE_SIZE as i64 + 2]
        );
        assert_eq!(second.next, None);
        Ok(())
    }

    /// ルール削除後も元の案件を使用し、名称変更を表示に反映しながら途中保存を除外する。
    #[test]
    fn history_keeps_saved_assignment_without_recovering_active_recording()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut catalog = ProjectCatalog::open(&path)?;
        let project_input = ProjectInput {
            id: None,
            name: "架空の案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        };
        let project = catalog.save_project(project_input)?;
        let rule = catalog.save_rule(RuleInput {
            id: None,
            project_id: project.id,
            target: RuleTarget::GoogleDocument {
                service: GoogleDocumentService::Sheets,
                document_id: "Example_A".to_owned(),
            },
        })?;
        let target = RecordingTarget {
            source: RecordingSource::Chrome,
            key: Some("sheets:Example_A".to_owned()),
            project_id: Some(project.id),
            unassigned_reason: None,
        };
        let mut recording = CatalogRecording::open(&path)?;
        recording.begin(&target, 1000)?;
        recording.finish(2300)?;
        recording.begin(&target, 3000)?;
        recording.checkpoint(4250)?;
        catalog.remove_rule(rule.id)?;
        let renamed = catalog.save_project(ProjectInput {
            id: Some(project.id),
            name: "変更後の案件名".to_owned(),
            status: project.status,
            tracking_enabled: project.tracking_enabled,
        })?;

        assert_eq!(
            CatalogRecording::history(&path, None)?,
            HistoryPage {
                records: vec![HistoryRecord {
                    entry: RecordingEntry {
                        id: 1,
                        origin: RecordingOrigin::Auto,
                        revision: 0,
                        deleted_at_utc_ms: None,
                        is_edited: false,
                        target,
                        started_at_utc_ms: 1000,
                        ended_at_utc_ms: 2300
                    },
                    project_name: Some(renamed.name),
                    terminal_session: None,
                }],
                next: None,
            }
        );
        let checkpoint: i64 = recording.connection.query_row(
            "SELECT last_saved_at_utc_ms FROM recording_checkpoint",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(checkpoint, 4250);
        Ok(())
    }

    /// 未作成のDBを空として扱い、読み取り不能な既存の場所を空の履歴として扱わない。
    #[test]
    fn history_neither_creates_missing_db_nor_masks_a_bad_path()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        assert_eq!(
            CatalogRecording::history(&path, None)?,
            HistoryPage::default()
        );
        assert_eq!(fs::read_dir(directory.path())?.count(), 0);
        assert!(CatalogRecording::history(directory.path(), None).is_err());
        Ok(())
    }
}
