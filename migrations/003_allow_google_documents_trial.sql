CREATE TABLE active_checkpoint_v3 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slot INTEGER NOT NULL DEFAULT 1 UNIQUE CHECK (slot = 1),
    target INTEGER NOT NULL CHECK (target IN (1, 2, 3, 4)),
    started_at_utc_ms INTEGER NOT NULL,
    last_saved_at_utc_ms INTEGER NOT NULL CHECK (last_saved_at_utc_ms >= started_at_utc_ms),
    google_service TEXT,
    google_document_id TEXT,
    CHECK (
        (target = 4 AND google_service IS NOT NULL AND google_service IN ('docs', 'sheets', 'slides')
            AND google_document_id IS NOT NULL AND length(google_document_id) > 0)
        OR (target IN (1, 2, 3) AND google_service IS NULL AND google_document_id IS NULL)
    )
);

INSERT INTO active_checkpoint_v3 (id, slot, target, started_at_utc_ms, last_saved_at_utc_ms)
SELECT id, slot, target, started_at_utc_ms, last_saved_at_utc_ms FROM active_checkpoint;

-- 途中保存や確定行が空でも、発行済みの区間IDを再利用しない。
INSERT INTO sqlite_sequence (name, seq)
SELECT 'active_checkpoint_v3', 0
WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'active_checkpoint_v3');

UPDATE sqlite_sequence
SET seq = MAX(
    seq,
    COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'active_checkpoint'), 0),
    COALESCE((SELECT MAX(id) FROM work_entry), 0)
)
WHERE name = 'active_checkpoint_v3';

DROP TABLE active_checkpoint;
ALTER TABLE active_checkpoint_v3 RENAME TO active_checkpoint;

CREATE TABLE work_entry_v3 (
    id INTEGER PRIMARY KEY,
    target INTEGER NOT NULL CHECK (target IN (1, 2, 3, 4)),
    started_at_utc_ms INTEGER NOT NULL,
    ended_at_utc_ms INTEGER NOT NULL CHECK (ended_at_utc_ms - started_at_utc_ms >= 1000),
    google_service TEXT,
    google_document_id TEXT,
    CHECK (
        (target = 4 AND google_service IS NOT NULL AND google_service IN ('docs', 'sheets', 'slides')
            AND google_document_id IS NOT NULL AND length(google_document_id) > 0)
        OR (target IN (1, 2, 3) AND google_service IS NULL AND google_document_id IS NULL)
    )
);

INSERT INTO work_entry_v3 (id, target, started_at_utc_ms, ended_at_utc_ms)
SELECT id, target, started_at_utc_ms, ended_at_utc_ms FROM work_entry;

DROP TABLE work_entry;
ALTER TABLE work_entry_v3 RENAME TO work_entry;

PRAGMA user_version = 3;
