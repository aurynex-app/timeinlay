//! 確定済みの記録と変更履歴を一緒に保存する。計測プロセスの途中保存は復旧しない。

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::projects::{
    APPLICATION_ID, ProjectCatalog, RuleTarget, SCHEMA_VERSION, schema_identity,
};

use super::{
    RecordingEntry, RecordingOrigin, RecordingSource, RecordingTarget, UnassignedReason,
    read_entry, read_only_connection,
};

/// 登録または編集する記録の範囲と案件。時刻はUnixエポックからのUTCミリ秒。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecordingValues {
    pub started_at_utc_ms: i64,
    pub ended_at_utc_ms: i64,
    pub project_id: Option<i64>,
}

/// 既存の対象を引き継ぐか、手動記録の対象を変更するかを指定する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordingTargetEdit {
    Keep,
    Replace(Option<RuleTarget>),
}

/// 手動記録の登録、または表示時の編集版を確認して記録を更新する指示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RecordingRequest {
    CreateManual {
        values: RecordingValues,
        target: Option<RuleTarget>,
    },
    Edit {
        id: i64,
        expected_revision: i64,
        values: RecordingValues,
        target: RecordingTargetEdit,
    },
}

/// 振り分けの対象と、一覧を表示した時点の編集版。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct RecordingAssignment {
    pub id: i64,
    pub expected_revision: i64,
}

/// 確定した変更の時刻と前後の値。手動で新しく作った記録は変更前の値を持たない。
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RecordingRevision {
    pub kind: RecordingRevisionKind,
    pub changed_at_utc_ms: i64,
    pub before: Option<RecordingEntry>,
    pub after: RecordingEntry,
}

/// アプリで記録した変更の種類。
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordingRevisionKind {
    Create,
    Edit,
    Delete,
    Restore,
}

impl RecordingRevisionKind {
    /// SQLiteに保存する変更の種類を返す。
    fn code(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Restore => "restore",
        }
    }

    /// SQLiteから変更の種類を復元する。
    fn from_code(code: &str) -> Result<Self, RecordingEditError> {
        match code {
            "create" => Ok(Self::Create),
            "edit" => Ok(Self::Edit),
            "delete" => Ok(Self::Delete),
            "restore" => Ok(Self::Restore),
            _ => Err(RecordingEditError::Database),
        }
    }
}

/// 記録操作のエラーを、DBの内部情報を含まない区分で返す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingEditError {
    InvalidRange,
    ShortAutomaticRange,
    InvalidRecord,
    MissingRecord,
    MissingProject,
    InvalidTarget,
    AutomaticTarget,
    RevisionConflict,
    DeletedRecord,
    RecordNotDeleted,
    PurgeConfirmationRequired,
    EmptyAssignments,
    DuplicateAssignment,
    AlreadyAssigned,
    Database,
}

impl RecordingEditError {
    /// 画面で利用できる、入力値やDBの情報を含まない定型の日本語を返す。
    pub fn message(&self) -> &'static str {
        match self {
            Self::InvalidRange => "終了は開始より後の時刻にしてください。",
            Self::ShortAutomaticRange => "自動記録は1秒以上の区間にしてください。",
            Self::InvalidRecord => "記録のIDまたは編集版が正しくありません。",
            Self::MissingRecord => "指定した記録が見つかりません。",
            Self::MissingProject => "指定したプロジェクトが見つかりません。",
            Self::InvalidTarget => "対象のローカル絶対パスまたはGoogle文書IDを確認してください。",
            Self::AutomaticTarget => "自動記録で編集できるのは時刻とプロジェクトです。",
            Self::RevisionConflict => "記録が別の操作で更新されました。履歴を開き直してください。",
            Self::DeletedRecord => "削除済みの記録は、復元してから操作してください。",
            Self::RecordNotDeleted => "削除済み一覧にある記録を指定してください。",
            Self::PurgeConfirmationRequired => "完全削除を実行するには確認してください。",
            Self::EmptyAssignments => "振り分ける記録を選択してください。",
            Self::DuplicateAssignment => "同じ記録が複数選択されています。",
            Self::AlreadyAssigned => {
                "プロジェクトが割り当て済みの記録があります。未分類の一覧を開き直してください。"
            }
            Self::Database => "記録または変更履歴を保存・参照できませんでした。",
        }
    }
}

impl fmt::Display for RecordingEditError {
    /// 内部エラーを含まない、画面と共通のメッセージを返す。
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl std::error::Error for RecordingEditError {}

impl From<rusqlite::Error> for RecordingEditError {
    /// SQLiteの生エラーを、ユーザーに表示できる区分に変換する。
    fn from(_: rusqlite::Error) -> Self {
        Self::Database
    }
}

impl From<serde_json::Error> for RecordingEditError {
    /// 前後の値の形式が壊れた場合に、元の値を含まないエラーを返す。
    fn from(_: serde_json::Error) -> Self {
        Self::Database
    }
}

/// 手動記録の作成または既存記録の変更を、監査記録と同じトランザクションで確定する。
pub fn save_entry(
    path: &Path,
    request: RecordingRequest,
    changed_at_utc_ms: i64,
) -> Result<RecordingEntry, RecordingEditError> {
    let values = match &request {
        RecordingRequest::CreateManual { values, .. } => *values,
        RecordingRequest::Edit {
            id,
            expected_revision,
            values,
            ..
        } => {
            if *id <= 0 || *expected_revision < 0 {
                return Err(RecordingEditError::InvalidRecord);
            }
            *values
        }
    };
    if values.ended_at_utc_ms <= values.started_at_utc_ms {
        return Err(RecordingEditError::InvalidRange);
    }

    let mut connection = open_write_connection(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let after = match request {
        RecordingRequest::CreateManual { target, .. } => {
            let target = manual_target(target, values.project_id)?;
            require_project(&transaction, values.project_id)?;
            let after = create_manual(&transaction, values, target)?;
            write_revision(
                &transaction,
                RecordingRevisionKind::Create,
                changed_at_utc_ms,
                None,
                &after,
            )?;
            after
        }
        RecordingRequest::Edit {
            id,
            expected_revision,
            target,
            ..
        } => {
            let before = find_active_entry(&transaction, id, expected_revision)?;
            let after = edited_entry(&before, values, target)?;
            if after == before {
                return Ok(before);
            }
            require_project(&transaction, values.project_id)?;
            write_edit(&transaction, &before, after, changed_at_utc_ms)?
        }
    };
    transaction.commit()?;
    Ok(after)
}

/// 一覧で選んだ未分類の全区間と、それぞれの変更前後の値をまとめて確定する。
pub fn assign_unassigned(
    path: &Path,
    assignments: &[RecordingAssignment],
    project_id: i64,
    changed_at_utc_ms: i64,
) -> Result<(), RecordingEditError> {
    if assignments.is_empty() {
        return Err(RecordingEditError::EmptyAssignments);
    }
    let mut ids = HashSet::with_capacity(assignments.len());
    for assignment in assignments {
        if assignment.id <= 0 || assignment.expected_revision < 0 {
            return Err(RecordingEditError::InvalidRecord);
        }
        if !ids.insert(assignment.id) {
            return Err(RecordingEditError::DuplicateAssignment);
        }
    }
    let mut connection = open_write_connection(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require_project(&transaction, Some(project_id))?;
    for assignment in assignments {
        let before = find_active_entry(&transaction, assignment.id, assignment.expected_revision)?;
        if before.target.project_id.is_some() {
            return Err(RecordingEditError::AlreadyAssigned);
        }
        let mut after = before.clone();
        after.target.project_id = Some(project_id);
        after.target.unassigned_reason = None;
        write_edit(&transaction, &before, after, changed_at_utc_ms)?;
    }
    transaction.commit()?;
    Ok(())
}

/// 既存の記録を確認して、監査履歴を変更版の順で読み取る。
pub fn revisions(path: &Path, id: i64) -> Result<Vec<RecordingRevision>, RecordingEditError> {
    if id <= 0 {
        return Err(RecordingEditError::InvalidRecord);
    }
    let Some(mut connection) = read_only_connection(path)? else {
        return Err(RecordingEditError::MissingRecord);
    };
    let transaction = connection.transaction()?;
    let version = match schema_identity(&transaction)? {
        (APPLICATION_ID, 1) => return Err(RecordingEditError::MissingRecord),
        (APPLICATION_ID, version @ 2..=SCHEMA_VERSION) => version,
        _ => return Err(RecordingEditError::Database),
    };
    let exists = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM recording_entry WHERE id = ?1)",
        [id],
        |row| row.get::<_, bool>(0),
    )?;
    if !exists {
        return Err(RecordingEditError::MissingRecord);
    }
    if version == 2 {
        return Ok(Vec::new());
    }
    let kind_column = if version == 3 {
        "CASE WHEN revision = 0 THEN 'create' ELSE 'edit' END"
    } else {
        "kind"
    };
    let mut statement = transaction.prepare(&format!(
        "SELECT changed_at_utc_ms, before_values, after_values, {kind_column}
         FROM recording_revision WHERE entry_id = ?1 ORDER BY revision",
    ))?;
    let mut rows = statement.query([id])?;
    let mut revisions = Vec::new();
    while let Some(row) = rows.next()? {
        let before: Option<String> = row.get(1)?;
        let after: String = row.get(2)?;
        let kind: String = row.get(3)?;
        revisions.push(RecordingRevision {
            kind: RecordingRevisionKind::from_code(&kind)?,
            changed_at_utc_ms: row.get(0)?,
            before: before
                .as_deref()
                .map(decode_revision_snapshot)
                .transpose()?,
            after: decode_revision_snapshot(&after)?,
        });
    }
    Ok(revisions)
}

/// 以前の監査JSONで省略された状態は、当時の編集版から補う。
fn decode_revision_snapshot(encoded: &str) -> Result<RecordingEntry, RecordingEditError> {
    let value: serde_json::Value = serde_json::from_str(encoded)?;
    let has_edited = value.get("is_edited").is_some();
    let mut entry: RecordingEntry = serde_json::from_value(value)?;
    if !has_edited {
        entry.is_edited = entry.revision > 0;
    }
    Ok(entry)
}

/// 確定記録への操作と同じトランザクションに前後の値を追加する。
pub(super) fn write_revision(
    transaction: &Transaction<'_>,
    kind: RecordingRevisionKind,
    changed_at_utc_ms: i64,
    before: Option<&RecordingEntry>,
    after: &RecordingEntry,
) -> Result<(), RecordingEditError> {
    let before_values = before.map(serde_json::to_string).transpose()?;
    let after_values = serde_json::to_string(after)?;
    transaction.execute(
        "INSERT INTO recording_revision (entry_id, revision, changed_at_utc_ms, before_values, after_values, kind)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![after.id, after.revision, changed_at_utc_ms, before_values, after_values, kind.code()],
    )?;
    Ok(())
}

/// 計測のロックを取得せずに、操作用の接続を初期化する。
pub(super) fn open_write_connection(path: &Path) -> Result<Connection, RecordingEditError> {
    Ok(ProjectCatalog::open(path)
        .map_err(|_| RecordingEditError::Database)?
        .into_connection())
}

/// UIが指定した対象を保存用のキーに変換し、案件を指定しない場合はその理由を付ける。
fn manual_target(
    target: Option<RuleTarget>,
    project_id: Option<i64>,
) -> Result<RecordingTarget, RecordingEditError> {
    let (source, key) = match target {
        None => (RecordingSource::Manual, None),
        Some(RuleTarget::VscodeFile { path }) => (RecordingSource::Vscode, Some(path)),
        Some(RuleTarget::TerminalFolder { path }) => (RecordingSource::Terminal, Some(path)),
        Some(RuleTarget::GoogleDocument {
            service,
            document_id,
        }) => (
            RecordingSource::Chrome,
            Some(format!("{}:{document_id}", service.as_str())),
        ),
        Some(RuleTarget::VscodeFolder { .. }) => return Err(RecordingEditError::InvalidTarget),
    };
    let target = RecordingTarget {
        source,
        key,
        project_id,
        unassigned_reason: unassigned_reason(project_id),
    };
    if !target.has_valid_key() {
        return Err(RecordingEditError::InvalidTarget);
    }
    Ok(target)
}

/// 画面操作で案件を指定しない記録にだけ、未分類の理由を付ける。
fn unassigned_reason(project_id: Option<i64>) -> Option<UnassignedReason> {
    project_id
        .is_none()
        .then_some(UnassignedReason::ManuallyUnassigned)
}

/// 参照する案件を同じトランザクション内で確認する。
fn require_project(
    transaction: &Transaction<'_>,
    id: Option<i64>,
) -> Result<(), RecordingEditError> {
    if let Some(id) = id {
        let exists = transaction.query_row(
            "SELECT EXISTS (SELECT 1 FROM project WHERE id = ?1)",
            [id],
            |row| row.get::<_, bool>(0),
        )?;
        if !exists {
            return Err(RecordingEditError::MissingProject);
        }
    }
    Ok(())
}

/// 編集時点に存在する確定記録を取得する。
pub(super) fn find_entry(
    connection: &Connection,
    id: i64,
) -> Result<RecordingEntry, RecordingEditError> {
    connection
        .query_row(
            "SELECT id, source, target_key, project_id, unassigned_reason,
                started_at_utc_ms, ended_at_utc_ms, origin, revision, deleted_at_utc_ms, is_edited
         FROM recording_entry WHERE id = ?1",
            [id],
            read_entry,
        )
        .optional()?
        .ok_or(RecordingEditError::MissingRecord)
}

/// 一覧を表示した版の未削除記録だけを編集対象として取得する。
fn find_active_entry(
    connection: &Connection,
    id: i64,
    expected_revision: i64,
) -> Result<RecordingEntry, RecordingEditError> {
    let entry = find_entry(connection, id)?;
    if entry.revision != expected_revision {
        return Err(RecordingEditError::RevisionConflict);
    }
    if entry.deleted_at_utc_ms.is_some() {
        return Err(RecordingEditError::DeletedRecord);
    }
    Ok(entry)
}

/// 編集フォームで保持する時刻だけを元の版から取得する。書き込み時にも版を照合する。
pub(crate) fn read_entry_for_edit(
    path: &Path,
    id: i64,
    expected_revision: i64,
) -> Result<RecordingEntry, RecordingEditError> {
    let connection = read_only_connection(path)?.ok_or(RecordingEditError::MissingRecord)?;
    find_active_entry(&connection, id, expected_revision)
}

/// 計測で発行されるIDと同じ上限を繰り上げ、手動区間にIDを予約する。
fn reserve_entry_id(transaction: &Transaction<'_>) -> Result<i64, RecordingEditError> {
    let last_id: i64 = transaction.query_row(
        "SELECT seq FROM sqlite_sequence WHERE name = 'recording_checkpoint'",
        [],
        |row| row.get(0),
    )?;
    let id = last_id.checked_add(1).ok_or(RecordingEditError::Database)?;
    // SQLiteのAUTOINCREMENTは同じseqを次の途中保存で参照する。採番と確定を同じ書き込みで行う。
    // https://www.sqlite.org/autoinc.html
    transaction.execute(
        "UPDATE sqlite_sequence SET seq = ?1 WHERE name = 'recording_checkpoint'",
        [id],
    )?;
    Ok(id)
}

/// 発行したIDで手動記録を登録する。
fn create_manual(
    transaction: &Transaction<'_>,
    values: RecordingValues,
    target: RecordingTarget,
) -> Result<RecordingEntry, RecordingEditError> {
    let id = reserve_entry_id(transaction)?;
    transaction.execute(
        "INSERT INTO recording_entry
            (id, source, target_key, project_id, unassigned_reason, started_at_utc_ms, ended_at_utc_ms, origin)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'manual')",
        params![id, target.source.code(), target.key, target.project_id,
            target.unassigned_reason.map(UnassignedReason::code), values.started_at_utc_ms, values.ended_at_utc_ms],
    )?;
    Ok(RecordingEntry {
        id,
        origin: RecordingOrigin::Manual,
        revision: 0,
        target,
        started_at_utc_ms: values.started_at_utc_ms,
        ended_at_utc_ms: values.ended_at_utc_ms,
        deleted_at_utc_ms: None,
        is_edited: false,
    })
}

/// 由来と自動記録の対象を維持し、変更対象の値だけを組み立てる。
fn edited_entry(
    before: &RecordingEntry,
    values: RecordingValues,
    target: RecordingTargetEdit,
) -> Result<RecordingEntry, RecordingEditError> {
    if before.origin == RecordingOrigin::Auto
        && values
            .ended_at_utc_ms
            .saturating_sub(values.started_at_utc_ms)
            < 1000
    {
        return Err(RecordingEditError::ShortAutomaticRange);
    }
    let target = match target {
        RecordingTargetEdit::Keep => {
            let mut target = before.target.clone();
            if target.project_id != values.project_id {
                target.project_id = values.project_id;
                target.unassigned_reason = unassigned_reason(values.project_id);
            }
            target
        }
        RecordingTargetEdit::Replace(target) if before.origin == RecordingOrigin::Manual => {
            manual_target(target, values.project_id)?
        }
        RecordingTargetEdit::Replace(_) => return Err(RecordingEditError::AutomaticTarget),
    };
    Ok(RecordingEntry {
        id: before.id,
        origin: before.origin,
        revision: before.revision,
        target,
        started_at_utc_ms: values.started_at_utc_ms,
        ended_at_utc_ms: values.ended_at_utc_ms,
        deleted_at_utc_ms: before.deleted_at_utc_ms,
        is_edited: before.is_edited,
    })
}

/// 表示時の版と一致する一件にだけ変更を書き込む。
fn update_entry(
    transaction: &Transaction<'_>,
    entry: &RecordingEntry,
    expected_revision: i64,
) -> Result<(), RecordingEditError> {
    let target = &entry.target;
    let changed = transaction.execute(
        "UPDATE recording_entry
         SET source = ?1, target_key = ?2, project_id = ?3, unassigned_reason = ?4,
             started_at_utc_ms = ?5, ended_at_utc_ms = ?6, revision = ?7, is_edited = 1
         WHERE id = ?8 AND revision = ?9 AND deleted_at_utc_ms IS NULL",
        params![
            target.source.code(),
            target.key,
            target.project_id,
            target.unassigned_reason.map(UnassignedReason::code),
            entry.started_at_utc_ms,
            entry.ended_at_utc_ms,
            entry.revision,
            entry.id,
            expected_revision
        ],
    )?;
    if changed != 1 {
        return Err(RecordingEditError::RevisionConflict);
    }
    Ok(())
}

/// 修正済みの版を記録し、同じトランザクションに前後の値を残す。
fn write_edit(
    transaction: &Transaction<'_>,
    before: &RecordingEntry,
    mut after: RecordingEntry,
    changed_at_utc_ms: i64,
) -> Result<RecordingEntry, RecordingEditError> {
    after.revision = before
        .revision
        .checked_add(1)
        .ok_or(RecordingEditError::Database)?;
    after.is_edited = true;
    update_entry(transaction, &after, before.revision)?;
    write_revision(
        transaction,
        RecordingRevisionKind::Edit,
        changed_at_utc_ms,
        Some(before),
        &after,
    )?;
    Ok(after)
}

#[cfg(test)]
mod tests {
    //! 旧版から移行したID、監査の原子性、編集時に維持する値を確認する。

    use crate::projects::{ProjectInput, ProjectStatus};
    use crate::storage::GoogleDocumentService;

    use super::super::CatalogRecording;
    use super::*;

    /// テスト用の区間を、案件を指定せずに作る。
    fn values(started_at_utc_ms: i64, ended_at_utc_ms: i64) -> RecordingValues {
        RecordingValues {
            started_at_utc_ms,
            ended_at_utc_ms,
            project_id: None,
        }
    }

    /// 入力を一切指定しない手動記録を一件作る。
    fn create_without_target(path: &Path) -> Result<RecordingEntry, RecordingEditError> {
        save_entry(
            path,
            RecordingRequest::CreateManual {
                values: values(2000, 2500),
                target: None,
            },
            10_000,
        )
    }

    /// 旧版の暗黙の自動採番を使った接続が残っても、手動採番と途中保存が競合しない。
    #[test]
    fn migrates_v2_with_a_live_checkpoint_and_shares_legacy_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut legacy = Connection::open(&path)?;
        legacy.execute_batch(include_str!("../../migrations/catalog/001_initial.sql"))?;
        legacy.execute_batch(include_str!(
            "../../migrations/catalog/002_auto_recording.sql"
        ))?;
        legacy.pragma_update(None, "application_id", APPLICATION_ID)?;
        legacy.pragma_update(None, "user_version", 2_i64)?;
        legacy.execute_batch(
            "INSERT INTO recording_entry
                (id, source, unassigned_reason, started_at_utc_ms, ended_at_utc_ms)
             VALUES (8, 'terminal', 'unconfirmed_directory', 500, 1500);
             INSERT INTO recording_checkpoint
                (id, source, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms)
             VALUES (12, 'terminal', 'unconfirmed_directory', 1000, 2500);",
        )?;
        let entries = CatalogRecording::list(&path)?;
        assert_eq!(entries.len(), 1);
        assert_eq!(
            (entries[0].id, entries[0].origin, entries[0].revision),
            (8, RecordingOrigin::Auto, 0)
        );
        assert_eq!(
            CatalogRecording::history(&path, None)?.records[0].entry,
            entries[0]
        );
        assert_eq!(
            CatalogRecording::unassigned_history(&path, None)?.records[0].entry,
            entries[0]
        );
        assert!(revisions(&path, 8)?.is_empty());
        assert_eq!(schema_identity(&legacy)?, (APPLICATION_ID, 2));

        let first_manual = create_without_target(&path)?;
        assert_eq!(first_manual.id, 13);
        assert_eq!(schema_identity(&legacy)?, (APPLICATION_ID, SCHEMA_VERSION));
        let finalize = legacy.transaction_with_behavior(TransactionBehavior::Immediate)?;
        finalize.execute_batch(
            "INSERT INTO recording_entry
                (id, source, target_key, project_id, unassigned_reason, started_at_utc_ms, ended_at_utc_ms)
             SELECT id, source, target_key, project_id, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms
             FROM recording_checkpoint;
             DELETE FROM recording_checkpoint;",
        )?;
        finalize.commit()?;
        legacy.execute_batch(
            "INSERT INTO recording_checkpoint
                (source, unassigned_reason, started_at_utc_ms, last_saved_at_utc_ms)
             VALUES ('terminal', 'unconfirmed_directory', 3000, 4400);",
        )?;
        assert_eq!(legacy.last_insert_rowid(), 14);
        let second_manual = create_without_target(&path)?;
        assert_eq!(second_manual.id, 15);
        drop(legacy);
        drop(CatalogRecording::open(&path)?);

        let mut entries = CatalogRecording::list(&path)?;
        entries.sort_unstable_by_key(|entry| entry.id);
        assert_eq!(
            entries
                .iter()
                .map(|entry| (entry.id, entry.origin))
                .collect::<Vec<_>>(),
            [
                (8, RecordingOrigin::Auto),
                (12, RecordingOrigin::Auto),
                (13, RecordingOrigin::Manual),
                (14, RecordingOrigin::Auto),
                (15, RecordingOrigin::Manual),
            ]
        );
        assert_eq!(entries[1].ended_at_utc_ms, 2500);
        assert_eq!(entries[3].ended_at_utc_ms, 4400);
        Ok(())
    }

    /// 同じ版の実変更だけを監査し、監査の保存エラーなら確定記録と採番も元へ戻す。
    #[test]
    fn audits_edits_with_noop_and_conflict_and_rolls_back_failed_audit()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let first = create_without_target(&path)?;
        assert_eq!(
            (first.origin, first.target.source, first.revision),
            (RecordingOrigin::Manual, RecordingSource::Manual, 0)
        );
        let request = RecordingRequest::Edit {
            id: first.id,
            expected_revision: 0,
            values: values(2000, 2500),
            target: RecordingTargetEdit::Keep,
        };
        assert_eq!(save_entry(&path, request.clone(), 11_000)?, first);

        let edited = save_entry(
            &path,
            RecordingRequest::Edit {
                id: first.id,
                expected_revision: 0,
                values: values(2300, 2800),
                target: RecordingTargetEdit::Replace(Some(RuleTarget::GoogleDocument {
                    service: GoogleDocumentService::Sheets,
                    document_id: "AbC_0-1".to_owned(),
                })),
            },
            12_000,
        )?;
        assert_eq!(
            (edited.origin, edited.revision),
            (RecordingOrigin::Manual, 1)
        );
        assert_eq!(edited.target.key.as_deref(), Some("sheets:AbC_0-1"));
        assert_eq!(
            save_entry(&path, request, 13_000),
            Err(RecordingEditError::RevisionConflict)
        );
        let audit = [
            RecordingRevision {
                kind: RecordingRevisionKind::Create,
                changed_at_utc_ms: 10_000,
                before: None,
                after: first.clone(),
            },
            RecordingRevision {
                kind: RecordingRevisionKind::Edit,
                changed_at_utc_ms: 12_000,
                before: Some(first),
                after: edited.clone(),
            },
        ];
        assert_eq!(revisions(&path, edited.id)?, audit);

        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER reject_audit AFTER INSERT ON recording_revision
             BEGIN SELECT RAISE(FAIL, '試験中の監査保存エラー'); END;",
        )?;
        assert_eq!(
            save_entry(
                &path,
                RecordingRequest::Edit {
                    id: edited.id,
                    expected_revision: 1,
                    values: values(5000, 5500),
                    target: RecordingTargetEdit::Keep,
                },
                14_000
            ),
            Err(RecordingEditError::Database)
        );
        assert_eq!(
            create_without_target(&path),
            Err(RecordingEditError::Database)
        );
        assert_eq!(
            CatalogRecording::list(&path)?.as_slice(),
            std::slice::from_ref(&edited)
        );
        assert_eq!(revisions(&path, edited.id)?, audit);
        connection.execute_batch("DROP TRIGGER reject_audit;")?;
        assert_eq!(create_without_target(&path)?.id, edited.id + 1);
        Ok(())
    }

    /// 自動の対象と理由を時刻変更で維持し、案件変更時だけ未分類の理由を更新する。
    #[test]
    fn keeps_automatic_identity_and_changes_unassigned_reason_only_on_assignment_edit()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let mut recording = CatalogRecording::open(&path)?;
        let target = RecordingTarget {
            source: RecordingSource::Terminal,
            key: None,
            project_id: None,
            unassigned_reason: Some(UnassignedReason::UnconfirmedDirectory),
        };
        recording.begin(&target, 1000)?;
        recording.finish(2300)?;
        let edit = |expected_revision, values, target| RecordingRequest::Edit {
            id: 1,
            expected_revision,
            values,
            target,
        };
        assert_eq!(
            save_entry(
                &path,
                edit(0, values(1000, 1999), RecordingTargetEdit::Keep),
                10_000
            ),
            Err(RecordingEditError::ShortAutomaticRange)
        );
        assert_eq!(
            save_entry(
                &path,
                edit(0, values(1000, 2000), RecordingTargetEdit::Replace(None)),
                10_000
            ),
            Err(RecordingEditError::AutomaticTarget)
        );
        let first = save_entry(
            &path,
            edit(0, values(1000, 2000), RecordingTargetEdit::Keep),
            10_000,
        )?;
        assert_eq!(first.target, target);
        assert_eq!(first.origin, RecordingOrigin::Auto);

        let mut changed = values(1000, 2000);
        changed.project_id = Some(1);
        assert_eq!(
            save_entry(&path, edit(1, changed, RecordingTargetEdit::Keep), 11_000),
            Err(RecordingEditError::MissingProject)
        );
        let project = ProjectCatalog::open(&path)?.save_project(ProjectInput {
            id: None,
            name: "架空の案件".to_owned(),
            status: ProjectStatus::Finished,
            tracking_enabled: false,
        })?;
        changed.project_id = Some(project.id);
        let assigned = save_entry(&path, edit(1, changed, RecordingTargetEdit::Keep), 11_000)?;
        assert_eq!(assigned.target.project_id, Some(project.id));
        assert_eq!(assigned.target.unassigned_reason, None);
        let unassigned = save_entry(
            &path,
            edit(2, values(1000, 2000), RecordingTargetEdit::Keep),
            12_000,
        )?;
        assert_eq!(unassigned.target.source, target.source);
        assert_eq!(unassigned.target.key, target.key);
        assert_eq!(
            unassigned.target.unassigned_reason,
            Some(UnassignedReason::ManuallyUnassigned)
        );
        assert_eq!(revisions(&path, 1)?.len(), 3);
        Ok(())
    }

    /// 終了済みで計測オフの案件にも振り分け、元の時刻・対象・由来を個別に保持する。
    #[test]
    fn assigns_unclassified_rows_individually_and_audits_each_change()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let project = ProjectCatalog::open(&path)?.save_project(ProjectInput {
            id: None,
            name: "架空の終了案件".to_owned(),
            status: ProjectStatus::Finished,
            tracking_enabled: false,
        })?;
        let mut recording = CatalogRecording::open(&path)?;
        let target = RecordingTarget {
            source: RecordingSource::Chrome,
            key: Some("sheets:Example_A".to_owned()),
            project_id: None,
            unassigned_reason: Some(UnassignedReason::ConflictingRules),
        };
        recording.begin(&target, 1000)?;
        recording.finish(2200)?;
        create_without_target(&path)?;
        recording.begin(&target, 3000)?;
        recording.checkpoint(4200)?;
        let records = CatalogRecording::list(&path)?;
        let assignments: Vec<_> = records
            .iter()
            .map(|record| RecordingAssignment {
                id: record.id,
                expected_revision: record.revision,
            })
            .collect();

        assign_unassigned(&path, &assignments, project.id, 11_000)?;
        assert!(
            CatalogRecording::unassigned_history(&path, None)?
                .records
                .is_empty()
        );
        let assigned = CatalogRecording::list(&path)?;
        assert_eq!(assigned.len(), records.len());
        for (before, after) in records.iter().zip(assigned.iter()) {
            let mut expected = before.clone();
            expected.target.project_id = Some(project.id);
            expected.target.unassigned_reason = None;
            expected.revision += 1;
            expected.is_edited = true;
            assert_eq!(*after, expected);
            let audit = revisions(&path, before.id)?;
            assert_eq!(
                audit.last(),
                Some(&RecordingRevision {
                    kind: RecordingRevisionKind::Edit,
                    changed_at_utc_ms: 11_000,
                    before: Some(before.clone()),
                    after: expected,
                })
            );
        }
        recording.finish_at_checkpoint()?;
        assert_eq!(
            CatalogRecording::unassigned_history(&path, None)?
                .records
                .len(),
            1
        );
        Ok(())
    }

    /// 後の記録の版が変わっていた場合や監査保存が失敗した場合は、先に書いた記録も元に戻す。
    #[test]
    fn rolls_back_earlier_assignments_when_a_later_record_fails()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let project = ProjectCatalog::open(&path)?.save_project(ProjectInput {
            id: None,
            name: "架空の案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        let a = create_without_target(&path)?;
        let b = create_without_target(&path)?;
        let first = RecordingAssignment {
            id: a.id,
            expected_revision: 0,
        };
        let second = RecordingAssignment {
            id: b.id,
            expected_revision: 0,
        };
        let before = CatalogRecording::unassigned_history(&path, None)?;
        assert_eq!(
            assign_unassigned(
                &path,
                &[
                    first,
                    RecordingAssignment {
                        expected_revision: 1,
                        ..second
                    }
                ],
                project.id,
                12000
            ),
            Err(RecordingEditError::RevisionConflict)
        );
        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER reject_later_audit AFTER INSERT ON recording_revision
             WHEN NEW.entry_id = 2 AND NEW.kind = 'edit'
             BEGIN SELECT RAISE(FAIL, '試験中の監査保存エラー'); END;",
        )?;
        assert_eq!(b.id, 2);
        assert_eq!(
            assign_unassigned(&path, &[first, second], project.id, 12000),
            Err(RecordingEditError::Database)
        );
        assert_eq!(CatalogRecording::unassigned_history(&path, None)?, before);
        for record in [&a, &b] {
            assert_eq!(
                revisions(&path, record.id)?,
                [RecordingRevision {
                    kind: RecordingRevisionKind::Create,
                    changed_at_utc_ms: 10_000,
                    before: None,
                    after: record.clone(),
                }]
            );
        }
        Ok(())
    }

    /// 状態と選択の境界を検証し、ページサイズを計算する前に割り当て済み・削除済みを除く。
    #[test]
    fn assignment_validates_selection_and_history_applies_filter_before_pagination()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::super::{HISTORY_PAGE_SIZE, RecordingLifecycleAction, change_entry_status};

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let project = ProjectCatalog::open(&path)?.save_project(ProjectInput {
            id: None,
            name: "架空の案件".to_owned(),
            status: ProjectStatus::Ongoing,
            tracking_enabled: true,
        })?;
        let visible = create_without_target(&path)?;
        let deleted = create_without_target(&path)?;
        change_entry_status(
            &path,
            deleted.id,
            0,
            RecordingLifecycleAction::Delete,
            11_000,
        )?;
        let connection = Connection::open(&path)?;
        for id in 100..(100 + HISTORY_PAGE_SIZE as i64) {
            connection.execute(
                "INSERT INTO recording_entry (id, source, project_id, started_at_utc_ms, ended_at_utc_ms, origin)
                 VALUES (?1, 'manual', ?2, 3000, 3500, 'manual')",
                params![id, project.id],
            )?;
        }
        let page = CatalogRecording::unassigned_history(&path, None)?;
        assert_eq!(page.records.len(), 1);
        assert_eq!(page.records[0].entry, visible);
        assert_eq!(page.next, None);

        let visible = RecordingAssignment {
            id: visible.id,
            expected_revision: 0,
        };
        let test_assign = |assignments: &[RecordingAssignment], project_id| {
            assign_unassigned(&path, assignments, project_id, 12_000)
        };
        assert_eq!(
            test_assign(&[], project.id),
            Err(RecordingEditError::EmptyAssignments)
        );
        assert_eq!(
            test_assign(&[visible, visible], project.id),
            Err(RecordingEditError::DuplicateAssignment)
        );
        assert_eq!(
            test_assign(
                &[RecordingAssignment {
                    expected_revision: -1,
                    ..visible
                }],
                project.id
            ),
            Err(RecordingEditError::InvalidRecord)
        );
        assert_eq!(
            test_assign(&[visible], project.id + 1),
            Err(RecordingEditError::MissingProject)
        );
        assert_eq!(
            test_assign(
                &[
                    visible,
                    RecordingAssignment {
                        id: deleted.id,
                        expected_revision: 1
                    }
                ],
                project.id
            ),
            Err(RecordingEditError::DeletedRecord)
        );
        assert_eq!(
            test_assign(
                &[
                    visible,
                    RecordingAssignment {
                        id: 100,
                        expected_revision: 0
                    }
                ],
                project.id
            ),
            Err(RecordingEditError::AlreadyAssigned)
        );
        assert_eq!(CatalogRecording::unassigned_history(&path, None)?, page);
        assert_eq!(revisions(&path, visible.id)?.len(), 1);
        Ok(())
    }
}
