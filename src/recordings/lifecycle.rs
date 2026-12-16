//! 確定記録の削除状態を変更し、通常削除と復元の前後を監査に残す。

use std::path::Path;

use rusqlite::{TransactionBehavior, params};

use super::edits::{find_entry, open_write_connection, write_revision};
use super::{RecordingEditError, RecordingRevisionKind};

/// 削除済みへの移動、復元、または確認を経た完全削除を指定する。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingLifecycleAction {
    Delete,
    Restore,
    Purge { confirmed: bool },
}

/// 現在の編集版と削除状態を確認し、対象の一件だけを更新または完全削除する。
pub fn change_entry_status(
    path: &Path,
    id: i64,
    expected_revision: i64,
    action: RecordingLifecycleAction,
    changed_at_utc_ms: i64,
) -> Result<(), RecordingEditError> {
    if id <= 0 || expected_revision < 0 {
        return Err(RecordingEditError::InvalidRecord);
    }
    if matches!(action, RecordingLifecycleAction::Purge { confirmed: false }) {
        return Err(RecordingEditError::PurgeConfirmationRequired);
    }
    let mut connection = open_write_connection(path)?;
    let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let before = find_entry(&transaction, id)?;
    if before.revision != expected_revision {
        return Err(RecordingEditError::RevisionConflict);
    }

    let (deleted_at_utc_ms, kind) = match (action, before.deleted_at_utc_ms.is_some()) {
        (RecordingLifecycleAction::Delete, false) => {
            (Some(changed_at_utc_ms), RecordingRevisionKind::Delete)
        }
        (RecordingLifecycleAction::Restore, true) => (None, RecordingRevisionKind::Restore),
        (RecordingLifecycleAction::Delete, true) => return Err(RecordingEditError::DeletedRecord),
        (RecordingLifecycleAction::Restore | RecordingLifecycleAction::Purge { .. }, false) => {
            return Err(RecordingEditError::RecordNotDeleted);
        }
        (RecordingLifecycleAction::Purge { .. }, true) => {
            let removed = transaction.execute(
                "DELETE FROM recording_entry WHERE id = ?1 AND revision = ?2 AND deleted_at_utc_ms IS NOT NULL",
                params![id, expected_revision],
            )?;
            if removed != 1 {
                return Err(RecordingEditError::RevisionConflict);
            }
            transaction.commit()?;
            return Ok(());
        }
    };

    let mut after = before.clone();
    after.deleted_at_utc_ms = deleted_at_utc_ms;
    after.revision = before
        .revision
        .checked_add(1)
        .ok_or(RecordingEditError::Database)?;
    let changed = transaction.execute(
        "UPDATE recording_entry SET deleted_at_utc_ms = ?1, revision = ?2
         WHERE id = ?3 AND revision = ?4",
        params![
            after.deleted_at_utc_ms,
            after.revision,
            id,
            expected_revision
        ],
    )?;
    if changed != 1 {
        return Err(RecordingEditError::RevisionConflict);
    }
    write_revision(&transaction, kind, changed_at_utc_ms, Some(&before), &after)?;
    transaction.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! 削除・復元・完全削除の境界と、SQLiteに保存された監査の互換性を確認する。

    use rusqlite::Connection;

    use crate::projects::{APPLICATION_ID, ProjectCatalog, SCHEMA_VERSION, schema_identity};
    use crate::recordings::{
        CatalogRecording, RecordingEntry, RecordingRequest, RecordingTargetEdit, RecordingValues,
        revisions, save_entry,
    };

    use super::*;

    /// 重複しても保存できる架空の手動記録を作る。
    fn create_record(path: &Path) -> Result<RecordingEntry, RecordingEditError> {
        save_entry(
            path,
            RecordingRequest::CreateManual {
                values: RecordingValues {
                    started_at_utc_ms: 1000,
                    ended_at_utc_ms: 2200,
                    project_id: None,
                },
                target: None,
            },
            3000,
        )
    }

    /// 表示した版の記録内容を変更する。
    fn edit_record(
        path: &Path,
        id: i64,
        expected_revision: i64,
    ) -> Result<RecordingEntry, RecordingEditError> {
        save_entry(
            path,
            RecordingRequest::Edit {
                id,
                expected_revision,
                values: RecordingValues {
                    started_at_utc_ms: 1500,
                    ended_at_utc_ms: 2800,
                    project_id: None,
                },
                target: RecordingTargetEdit::Keep,
            },
            4000,
        )
    }

    /// 編集してから削除した区間を、削除の直前に保存された状態へ戻す。
    #[test]
    fn restore_keeps_the_edited_range_and_audits_both_lifecycle_changes()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let initial = create_record(&path)?;
        let edited = edit_record(&path, initial.id, initial.revision)?;
        assert!(edited.is_edited);

        change_entry_status(
            &path,
            edited.id,
            edited.revision,
            RecordingLifecycleAction::Delete,
            5000,
        )?;
        assert!(CatalogRecording::list(&path)?.is_empty());
        assert!(CatalogRecording::history(&path, None)?.records.is_empty());
        let deleted = CatalogRecording::deleted_history(&path, None)?
            .records
            .remove(0)
            .entry;
        assert_eq!(
            deleted,
            RecordingEntry {
                revision: 2,
                deleted_at_utc_ms: Some(5000),
                ..edited.clone()
            }
        );
        assert_eq!(
            edit_record(&path, edited.id, deleted.revision),
            Err(RecordingEditError::DeletedRecord)
        );
        assert_eq!(
            change_entry_status(
                &path,
                edited.id,
                edited.revision,
                RecordingLifecycleAction::Restore,
                5900
            ),
            Err(RecordingEditError::RevisionConflict)
        );
        change_entry_status(
            &path,
            edited.id,
            deleted.revision,
            RecordingLifecycleAction::Restore,
            6000,
        )?;
        assert!(
            CatalogRecording::deleted_history(&path, None)?
                .records
                .is_empty()
        );
        let restored = CatalogRecording::list(&path)?.remove(0);
        assert_eq!(
            restored,
            RecordingEntry {
                revision: 3,
                ..edited.clone()
            }
        );

        let audit = revisions(&path, edited.id)?;
        assert_eq!(
            audit.iter().map(|entry| entry.kind).collect::<Vec<_>>(),
            [
                RecordingRevisionKind::Create,
                RecordingRevisionKind::Edit,
                RecordingRevisionKind::Delete,
                RecordingRevisionKind::Restore
            ]
        );
        assert_eq!(
            (
                audit[2].changed_at_utc_ms,
                audit[2].before.as_ref(),
                &audit[2].after
            ),
            (5000, Some(&edited), &deleted)
        );
        assert_eq!(
            (
                audit[3].changed_at_utc_ms,
                audit[3].before.as_ref(),
                &audit[3].after
            ),
            (6000, Some(&deleted), &restored)
        );
        Ok(())
    }

    /// 確認した削除済みの区間だけを完全削除し、他の記録と発行済みIDを維持する。
    #[test]
    fn purge_requires_confirmation_and_removes_only_the_record_and_its_audit()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let kept = create_record(&path)?;
        let to_purge = create_record(&path)?;
        let confirmed = RecordingLifecycleAction::Purge { confirmed: true };
        assert_eq!(
            change_entry_status(&path, to_purge.id, 0, confirmed, 5000),
            Err(RecordingEditError::RecordNotDeleted)
        );
        change_entry_status(
            &path,
            to_purge.id,
            0,
            RecordingLifecycleAction::Delete,
            5500,
        )?;
        let audit = revisions(&path, to_purge.id)?;
        assert!(!audit[1].after.is_edited);
        assert_eq!(
            change_entry_status(
                &path,
                to_purge.id,
                1,
                RecordingLifecycleAction::Purge { confirmed: false },
                6000
            ),
            Err(RecordingEditError::PurgeConfirmationRequired)
        );
        assert_eq!(revisions(&path, to_purge.id)?, audit);
        assert_eq!(
            change_entry_status(&path, to_purge.id, 0, confirmed, 6000),
            Err(RecordingEditError::RevisionConflict)
        );
        change_entry_status(&path, to_purge.id, 1, confirmed, 6500)?;
        assert!(
            CatalogRecording::deleted_history(&path, None)?
                .records
                .is_empty()
        );
        assert_eq!(
            CatalogRecording::list(&path)?.as_slice(),
            std::slice::from_ref(&kept)
        );
        assert_eq!(
            revisions(&path, to_purge.id),
            Err(RecordingEditError::MissingRecord)
        );
        let connection = Connection::open(&path)?;
        let remaining: i64 =
            connection.query_row("SELECT COUNT(*) FROM recording_revision", [], |row| {
                row.get(0)
            })?;
        assert_eq!(remaining, 1);
        assert_eq!(create_record(&path)?.id, to_purge.id + 1);
        Ok(())
    }

    /// 監査または記録削除が途中で失敗した場合は、状態と履歴を一緒に元へ戻す。
    #[test]
    fn rolls_back_state_and_related_rows_when_lifecycle_writes_fail()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let record = create_record(&path)?;
        let connection = Connection::open(&path)?;
        connection.execute_batch(
            "CREATE TRIGGER reject_audit AFTER INSERT ON recording_revision
             BEGIN SELECT RAISE(FAIL, '試験用の監査保存エラー'); END;",
        )?;
        assert_eq!(
            change_entry_status(&path, record.id, 0, RecordingLifecycleAction::Delete, 5000),
            Err(RecordingEditError::Database)
        );
        assert_eq!(
            CatalogRecording::list(&path)?.as_slice(),
            std::slice::from_ref(&record)
        );
        assert_eq!(revisions(&path, record.id)?.len(), 1);
        connection.execute_batch("DROP TRIGGER reject_audit;")?;
        change_entry_status(&path, record.id, 0, RecordingLifecycleAction::Delete, 5000)?;
        let previous = CatalogRecording::deleted_history(&path, None)?;
        let audit = revisions(&path, record.id)?;
        connection.execute_batch(
            "CREATE TRIGGER reject_purge AFTER DELETE ON recording_entry
             BEGIN SELECT RAISE(FAIL, '試験用の完全削除エラー'); END;",
        )?;
        assert_eq!(
            change_entry_status(
                &path,
                record.id,
                1,
                RecordingLifecycleAction::Purge { confirmed: true },
                6000
            ),
            Err(RecordingEditError::Database)
        );
        assert_eq!(CatalogRecording::deleted_history(&path, None)?, previous);
        assert_eq!(revisions(&path, record.id)?, audit);
        Ok(())
    }

    /// v3の履歴を移行前後で復元し、以前の監査JSONのバイト列と修正済み状態を保持する。
    #[test]
    fn keeps_legacy_audit_json_and_edit_flags_across_v3_migration()
    -> Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("timeinlay.sqlite3");
        let connection = Connection::open(&path)?;
        connection.execute_batch(include_str!("../../migrations/catalog/001_initial.sql"))?;
        connection.execute_batch(include_str!(
            "../../migrations/catalog/002_auto_recording.sql"
        ))?;
        connection.execute_batch(include_str!(
            "../../migrations/catalog/003_recording_edits.sql"
        ))?;
        connection.pragma_update(None, "application_id", APPLICATION_ID)?;
        connection.pragma_update(None, "user_version", 3_i64)?;
        connection.execute_batch(
            "INSERT INTO recording_entry (id, origin, revision, source, unassigned_reason, started_at_utc_ms, ended_at_utc_ms)
             VALUES (7, 'manual', 1, 'manual', 'manually_unassigned', 2000, 2300);",
        )?;
        let legacy_snapshot = |revision, started_at_utc_ms| {
            serde_json::json!({
            "id": 7,
            "origin": "manual",
            "revision": revision,
            "target": {"source": "manual", "key": null, "project_id": null, "unassigned_reason": "manually_unassigned"},
            "started_at_utc_ms": started_at_utc_ms,
            "ended_at_utc_ms": 2300,
        }).to_string()
        };
        let created = legacy_snapshot(0, 1900);
        let edited = legacy_snapshot(1, 2000);
        connection.execute(
            "INSERT INTO recording_revision (entry_id, revision, changed_at_utc_ms, before_values, after_values)
             VALUES (7, 0, 5000, NULL, ?1), (7, 1, 6000, ?1, ?2)",
            params![created, edited],
        )?;
        let initial = CatalogRecording::list(&path)?;
        assert!(initial[0].is_edited);
        assert!(initial[0].deleted_at_utc_ms.is_none());
        assert!(
            CatalogRecording::deleted_history(&path, None)?
                .records
                .is_empty()
        );
        let audit = revisions(&path, 7)?;
        assert_eq!(audit[0].kind, RecordingRevisionKind::Create);
        assert_eq!(audit[1].kind, RecordingRevisionKind::Edit);
        assert!(!audit[0].after.is_edited);
        assert!(audit[1].after.is_edited);
        assert_eq!(schema_identity(&connection)?, (APPLICATION_ID, 3));

        drop(ProjectCatalog::open(&path)?);
        assert_eq!(
            schema_identity(&connection)?,
            (APPLICATION_ID, SCHEMA_VERSION)
        );
        assert_eq!(CatalogRecording::list(&path)?, initial);
        assert_eq!(revisions(&path, 7)?, audit);
        let serialized: String = connection.query_row(
            "SELECT after_values FROM recording_revision WHERE entry_id = 7 AND revision = 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(serialized, edited);
        Ok(())
    }
}
