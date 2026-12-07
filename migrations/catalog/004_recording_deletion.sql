ALTER TABLE recording_entry ADD COLUMN deleted_at_utc_ms INTEGER;
ALTER TABLE recording_entry ADD COLUMN is_edited INTEGER NOT NULL DEFAULT 0 CHECK (is_edited IN (0, 1));

-- 旧版の編集版は実際の編集でだけ増えていたため、その状態を引き継ぐ。
UPDATE recording_entry SET is_edited = 1 WHERE revision > 0;

ALTER TABLE recording_revision ADD COLUMN kind TEXT NOT NULL DEFAULT 'edit'
    CHECK (kind IN ('create', 'edit', 'delete', 'restore'));

UPDATE recording_revision SET kind = 'create' WHERE revision = 0;
