CREATE TABLE active_checkpoint_v2 (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slot INTEGER NOT NULL DEFAULT 1 UNIQUE CHECK (slot = 1),
    target INTEGER NOT NULL CHECK (target IN (1, 2, 3)),
    started_at_utc_ms INTEGER NOT NULL,
    last_saved_at_utc_ms INTEGER NOT NULL CHECK (last_saved_at_utc_ms >= started_at_utc_ms)
);

INSERT INTO active_checkpoint_v2 (id, slot, target, started_at_utc_ms, last_saved_at_utc_ms)
SELECT id, slot, target, started_at_utc_ms, last_saved_at_utc_ms FROM active_checkpoint;

-- 短い区間を破棄して途中保存が空の場合も、発行済みの ID を再利用しない。
INSERT INTO sqlite_sequence (name, seq)
SELECT 'active_checkpoint_v2', 0
WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'active_checkpoint_v2');

UPDATE sqlite_sequence
SET seq = MAX(
    seq,
    COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'active_checkpoint'), 0),
    COALESCE((SELECT MAX(id) FROM work_entry), 0)
)
WHERE name = 'active_checkpoint_v2';

DROP TABLE active_checkpoint;
ALTER TABLE active_checkpoint_v2 RENAME TO active_checkpoint;

CREATE TABLE work_entry_v2 (
    id INTEGER PRIMARY KEY,
    target INTEGER NOT NULL CHECK (target IN (1, 2, 3)),
    started_at_utc_ms INTEGER NOT NULL,
    ended_at_utc_ms INTEGER NOT NULL CHECK (ended_at_utc_ms - started_at_utc_ms >= 1000)
);

INSERT INTO work_entry_v2 (id, target, started_at_utc_ms, ended_at_utc_ms)
SELECT id, target, started_at_utc_ms, ended_at_utc_ms FROM work_entry;

DROP TABLE work_entry;
ALTER TABLE work_entry_v2 RENAME TO work_entry;

PRAGMA user_version = 2;
