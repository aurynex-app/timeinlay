//! 試作計測の途中保存と確定記録を、端末内の SQLite に保存する。

use std::path::Path;

use rusqlite::{Connection, Error, OpenFlags, Result, TransactionBehavior, params};

const INITIAL_MIGRATION: &str = include_str!("../migrations/001_initial.sql");
const UNCLASSIFIED_MIGRATION: &str = include_str!("../migrations/002_allow_unclassified_trial.sql");
const GOOGLE_DOCUMENTS_MIGRATION: &str =
    include_str!("../migrations/003_allow_google_documents_trial.sql");
const MAX_GOOGLE_DOCUMENT_ID_BYTES: usize = 4_096;

/// URLのサービス部分と対応し、文書IDの識別範囲を決める種別。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GoogleDocumentService {
    Docs,
    Sheets,
    Slides,
}

impl GoogleDocumentService {
    /// 連携と保存に共通で使うサービス種別のコードを返す。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Docs => "docs",
            Self::Sheets => "sheets",
            Self::Slides => "slides",
        }
    }

    /// 連携または保存されたコードから、対応しているサービス種別を取得する。
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "docs" => Some(Self::Docs),
            "sheets" => Some(Self::Sheets),
            "slides" => Some(Self::Slides),
            _ => None,
        }
    }
}

/// Google文書をサービス種別と大文字・小文字を保持した文書IDで識別する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GoogleDocument {
    service: GoogleDocumentService,
    document_id: String,
}

impl GoogleDocument {
    /// 連携で扱う文字と長さに収まる文書IDを受け付ける。
    pub fn new(service: GoogleDocumentService, document_id: impl Into<String>) -> Option<Self> {
        let document_id = document_id.into();
        if document_id.is_empty()
            || document_id.len() > MAX_GOOGLE_DOCUMENT_ID_BYTES
            || !document_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(Self {
            service,
            document_id,
        })
    }

    /// 文書が属するサービス種別を返す。
    pub fn service(&self) -> GoogleDocumentService {
        self.service
    }

    /// URLのクエリなどに依存しない文書IDを返す。
    pub fn document_id(&self) -> &str {
        &self.document_id
    }
}

/// 試作対象の識別子と、対象が分からない観測の区分。実際のパスは保持しない。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    A,
    B,
    Unclassified,
    GoogleDocument(GoogleDocument),
}

impl Target {
    /// 確定記録の確認に使う試験対象または区分の表示名を返す。
    pub fn label(&self) -> &'static str {
        match self {
            Self::A => "A",
            Self::B => "B",
            Self::Unclassified => "未分類",
            Self::GoogleDocument(document) => match document.service() {
                GoogleDocumentService::Docs => "Google ドキュメント",
                GoogleDocumentService::Sheets => "Google スプレッドシート",
                GoogleDocumentService::Slides => "Google スライド",
            },
        }
    }

    /// 旧版と同じ試験対象コードを使い、Google文書の場合だけ種別とIDを併記する。
    fn storage_fields(&self) -> (i64, Option<&str>, Option<&str>) {
        match self {
            Self::A => (1, None, None),
            Self::B => (2, None, None),
            Self::Unclassified => (3, None, None),
            Self::GoogleDocument(document) => (
                4,
                Some(document.service().as_str()),
                Some(document.document_id()),
            ),
        }
    }

    /// 保存された対象コードと文書の列から、計測対象を復元する。
    fn from_storage_fields(
        code: i64,
        service: Option<String>,
        document_id: Option<String>,
    ) -> Result<Self> {
        match code {
            1 => Ok(Self::A),
            2 => Ok(Self::B),
            3 => Ok(Self::Unclassified),
            4 => {
                let service = service
                    .as_deref()
                    .and_then(GoogleDocumentService::from_code)
                    .ok_or(Error::InvalidQuery)?;
                let document_id = document_id.ok_or(Error::InvalidQuery)?;
                GoogleDocument::new(service, document_id)
                    .map(Self::GoogleDocument)
                    .ok_or(Error::InvalidQuery)
            }
            code => Err(Error::IntegralValueOutOfRange(1, code)),
        }
    }
}

/// 確定済みの試作記録。時刻は Unix エポックからの UTC ミリ秒。
#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: i64,
    pub target: Target,
    pub started_at_utc_ms: i64,
    pub ended_at_utc_ms: i64,
}

/// 直列化された計測処理が所有する SQLite 接続。
pub struct Storage {
    connection: Connection,
}

impl Storage {
    /// 試作 DB を開き、前回の途中保存があれば最後の保存時刻までを確定する。
    pub fn open(path: &Path) -> Result<Self> {
        Self::initialize(Connection::open(path)?)
    }

    /// スキーマを現在の版へ移行した後、途中保存があれば確定する。
    fn initialize(mut connection: Connection) -> Result<Self> {
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if !(0..=3).contains(&version) {
            return Err(Error::InvalidQuery);
        }
        if version == 0 {
            transaction.execute_batch(INITIAL_MIGRATION)?;
        }
        if version < 2 {
            transaction.execute_batch(UNCLASSIFIED_MIGRATION)?;
        }
        if version < 3 {
            transaction.execute_batch(GOOGLE_DOCUMENTS_MIGRATION)?;
        }
        transaction.commit()?;

        let mut storage = Self { connection };
        storage.finish_at_checkpoint()?;
        Ok(storage)
    }

    /// DB を変更せず、途中保存を含まない確定記録を開始順で取得する。
    pub fn list(path: &Path) -> Result<Vec<Entry>> {
        let mut connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let transaction = connection.transaction()?;
        let version: i64 = transaction.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let query = match version {
            1 | 2 => {
                "SELECT id, target, started_at_utc_ms, ended_at_utc_ms, NULL, NULL
                 FROM work_entry ORDER BY started_at_utc_ms, id"
            }
            3 => {
                "SELECT id, target, started_at_utc_ms, ended_at_utc_ms, google_service, google_document_id
                 FROM work_entry ORDER BY started_at_utc_ms, id"
            }
            _ => return Err(Error::InvalidQuery),
        };
        let mut statement = transaction.prepare(query)?;
        statement
            .query_map([], |row| {
                Ok(Entry {
                    id: row.get(0)?,
                    target: Target::from_storage_fields(row.get(1)?, row.get(4)?, row.get(5)?)?,
                    started_at_utc_ms: row.get(2)?,
                    ended_at_utc_ms: row.get(3)?,
                })
            })?
            .collect()
    }

    /// 新しい区間に ID を割り当て、開始時刻を途中保存する。
    pub(crate) fn begin(&mut self, target: &Target, at_utc_ms: i64) -> Result<()> {
        let (code, service, document_id) = target.storage_fields();
        self.connection.execute(
            "INSERT INTO active_checkpoint (
                target, started_at_utc_ms, last_saved_at_utc_ms, google_service, google_document_id
             ) VALUES (?1, ?2, ?2, ?3, ?4)",
            params![code, at_utc_ms, service, document_id],
        )?;
        Ok(())
    }

    /// 開いている区間を同じ ID のまま、最後に確認できた時刻まで途中保存する。
    pub(crate) fn checkpoint(&mut self, at_utc_ms: i64) -> Result<()> {
        let changed = self.connection.execute(
            "UPDATE active_checkpoint SET last_saved_at_utc_ms = ?1",
            [at_utc_ms],
        )?;
        if changed == 1 {
            Ok(())
        } else {
            Err(Error::QueryReturnedNoRows)
        }
    }

    /// 観測できた終了時刻で区間を確定する。
    pub(crate) fn finish(&mut self, end_at_utc_ms: i64) -> Result<()> {
        self.finish_pending(Some(end_at_utc_ms))
    }

    /// 確認時刻が取得できないとき、最後に保存できた時刻までの区間を確定する。
    pub(crate) fn finish_at_checkpoint(&mut self) -> Result<()> {
        self.finish_pending(None)
    }

    /// 1 秒以上の区間を元の ID で確定し、途中保存を同じトランザクションで削除する。
    fn finish_pending(&mut self, end_at_utc_ms: Option<i64>) -> Result<()> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        transaction.execute(
            "INSERT INTO work_entry (
                id, target, started_at_utc_ms, ended_at_utc_ms, google_service, google_document_id
             )
             SELECT id, target, started_at_utc_ms, COALESCE(?1, last_saved_at_utc_ms),
                    google_service, google_document_id
             FROM active_checkpoint
             WHERE COALESCE(?1, last_saved_at_utc_ms) - started_at_utc_ms >= 1000",
            [end_at_utc_ms],
        )?;
        transaction.execute("DELETE FROM active_checkpoint", [])?;
        transaction.commit()
    }
}

#[cfg(test)]
mod tests {
    //! 中途半端な確定の防止と、保存済み時刻を使う復旧を確認する。

    use super::*;

    /// 旧版の一覧は読み取り専用で取得でき、更新後も途中保存の ID・時刻を復旧する。
    #[test]
    fn migrates_v1_records_and_recovers_pending_checkpoint_once()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("trial.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(INITIAL_MIGRATION)?;
        connection.execute_batch(
            "INSERT INTO work_entry (id, target, started_at_utc_ms, ended_at_utc_ms)
             VALUES (1, 1, 1000, 2300);
             INSERT INTO active_checkpoint (id, target, started_at_utc_ms, last_saved_at_utc_ms)
             VALUES (3, 2, 3000, 4500);",
        )?;

        let saved = Entry {
            id: 1,
            target: Target::A,
            started_at_utc_ms: 1000,
            ended_at_utc_ms: 2300,
        };
        assert_eq!(
            Storage::list(&path)?.as_slice(),
            std::slice::from_ref(&saved)
        );
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, 1);
        drop(connection);

        drop(Storage::open(&path)?);
        let mut storage = Storage::open(&path)?;
        let version: i64 = storage
            .connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))?;
        assert_eq!(version, 3);
        assert_eq!(
            Storage::list(&path)?,
            [
                saved,
                Entry {
                    id: 3,
                    target: Target::B,
                    started_at_utc_ms: 3000,
                    ended_at_utc_ms: 4500,
                }
            ]
        );
        storage.begin(&Target::Unclassified, 5000)?;
        storage.finish(6200)?;
        assert_eq!(
            Storage::list(&path)?.last(),
            Some(&Entry {
                id: 4,
                target: Target::Unclassified,
                started_at_utc_ms: 5000,
                ended_at_utc_ms: 6200,
            })
        );
        Ok(())
    }

    /// 版2で短い区間を破棄した後の発行済み ID を、途中保存が空でも再利用しない。
    #[test]
    fn migration_preserves_id_sequence_when_the_checkpoint_is_empty() -> Result<()> {
        let connection = Connection::open_in_memory()?;
        connection.execute_batch(INITIAL_MIGRATION)?;
        connection.execute_batch(UNCLASSIFIED_MIGRATION)?;
        connection.execute_batch(
            "INSERT INTO active_checkpoint (id, target, started_at_utc_ms, last_saved_at_utc_ms)
             VALUES (9, 3, 1000, 1200);
             DELETE FROM active_checkpoint;",
        )?;

        let mut storage = Storage::initialize(connection)?;
        storage.begin(&Target::Unclassified, 2000)?;
        let id: i64 =
            storage
                .connection
                .query_row("SELECT id FROM active_checkpoint", [], |row| row.get(0))?;
        assert_eq!(id, 10);
        Ok(())
    }

    /// 文書種別とIDを確定・復旧経路で保持し、未確定行と同じ区間IDを一度だけ確定する。
    #[test]
    fn round_trips_google_document_keys_and_recovers_the_last_checkpoint()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("trial.sqlite3");
        let docs = Target::GoogleDocument(
            GoogleDocument::new(GoogleDocumentService::Docs, "AbC_0-1")
                .ok_or(Error::InvalidQuery)?,
        );
        let sheets = Target::GoogleDocument(
            GoogleDocument::new(GoogleDocumentService::Sheets, "AbC_0-1")
                .ok_or(Error::InvalidQuery)?,
        );
        let mut storage = Storage::open(&path)?;
        storage.begin(&docs, 1000)?;
        storage.finish(2300)?;
        storage.begin(&sheets, 3000)?;
        storage.checkpoint(4500)?;
        let id: i64 =
            storage
                .connection
                .query_row("SELECT id FROM active_checkpoint", [], |row| row.get(0))?;
        assert_eq!(Storage::list(&path)?.len(), 1);
        drop(storage);

        drop(Storage::open(&path)?);
        drop(Storage::open(&path)?);
        assert_eq!(
            Storage::list(&path)?,
            [
                Entry {
                    id: 1,
                    target: docs,
                    started_at_utc_ms: 1000,
                    ended_at_utc_ms: 2300,
                },
                Entry {
                    id,
                    target: sheets,
                    started_at_utc_ms: 3000,
                    ended_at_utc_ms: 4500,
                },
            ]
        );
        Ok(())
    }

    /// 途中保存の削除に失敗した場合、確定行も取り消して同じ ID で再試行できる。
    #[test]
    fn finish_rolls_back_when_checkpoint_deletion_fails() -> Result<()> {
        let mut storage = Storage::initialize(Connection::open_in_memory()?)?;
        storage.begin(&Target::A, 1000)?;
        storage.connection.execute_batch(
            "CREATE TEMP TRIGGER block_checkpoint_deletion
             BEFORE DELETE ON active_checkpoint
             BEGIN
                 SELECT RAISE(ABORT, '途中保存の削除に失敗しました');
             END;",
        )?;

        assert!(storage.finish(2400).is_err());
        let count: i64 =
            storage
                .connection
                .query_row("SELECT COUNT(*) FROM work_entry", [], |row| row.get(0))?;
        assert_eq!(count, 0);
        let pending_id: i64 =
            storage
                .connection
                .query_row("SELECT id FROM active_checkpoint", [], |row| row.get(0))?;

        storage
            .connection
            .execute_batch("DROP TRIGGER block_checkpoint_deletion")?;
        storage.finish(2400)?;
        let recorded_id: i64 =
            storage
                .connection
                .query_row("SELECT id FROM work_entry", [], |row| row.get(0))?;
        assert_eq!(recorded_id, pending_id);
        Ok(())
    }

    /// 復旧を繰り返しても、最後の途中保存で閉じた区間が一件だけ残る。
    #[test]
    fn recovery_records_only_through_last_checkpoint_once() -> Result<()> {
        let mut storage = Storage::initialize(Connection::open_in_memory()?)?;
        storage.begin(&Target::B, 1000)?;
        storage.checkpoint(2300)?;
        storage.finish_at_checkpoint()?;
        storage.finish_at_checkpoint()?;

        let (count, start, end): (i64, i64, i64) = storage.connection.query_row(
            "SELECT COUNT(*), MIN(started_at_utc_ms), MAX(ended_at_utc_ms) FROM work_entry",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        assert_eq!((count, start, end), (1, 1000, 2300));
        Ok(())
    }

    /// 1 秒に達しない区間では確定記録を作らず、次の区間を開始できるようにする。
    #[test]
    fn drops_intervals_of_less_than_one_second() -> Result<()> {
        let mut storage = Storage::initialize(Connection::open_in_memory()?)?;
        storage.begin(&Target::A, 1000)?;
        storage.finish(1000)?;
        storage.begin(&Target::A, 2000)?;
        storage.finish(2999)?;
        storage.begin(&Target::B, 3000)?;
        storage.finish(4000)?;

        let (count, target): (i64, i64) = storage.connection.query_row(
            "SELECT COUNT(*), MIN(target) FROM work_entry",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        assert_eq!((count, target), (1, 2));
        Ok(())
    }
}
