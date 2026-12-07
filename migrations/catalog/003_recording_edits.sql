CREATE TABLE recording_entry_v3 (
    id INTEGER PRIMARY KEY CHECK (id > 0),
    source TEXT NOT NULL CHECK (source IN ('vscode', 'terminal', 'chrome', 'manual')),
    target_key TEXT CHECK (target_key IS NULL OR target_key <> ''),
    project_id INTEGER REFERENCES project (id),
    unassigned_reason TEXT,
    started_at_utc_ms INTEGER NOT NULL,
    ended_at_utc_ms INTEGER NOT NULL CHECK (ended_at_utc_ms > started_at_utc_ms),
    origin TEXT NOT NULL DEFAULT 'auto' CHECK (origin IN ('auto', 'manual')),
    revision INTEGER NOT NULL DEFAULT 0 CHECK (revision >= 0),
    CHECK (origin = 'manual' OR ended_at_utc_ms - started_at_utc_ms >= 1000),
    CHECK (
        (source = 'manual' AND origin = 'manual' AND target_key IS NULL)
        OR (source <> 'manual' AND target_key IS NOT NULL)
        OR (source = 'terminal' AND origin = 'auto' AND target_key IS NULL)
    ),
    CHECK (
        (project_id IS NOT NULL AND unassigned_reason IS NULL)
        OR (project_id IS NULL AND unassigned_reason IS NOT NULL AND (
            unassigned_reason = 'manually_unassigned'
            OR (origin = 'auto' AND unassigned_reason = 'conflicting_rules' AND target_key IS NOT NULL)
            OR (origin = 'auto' AND unassigned_reason = 'unconfirmed_directory'
                AND source = 'terminal' AND target_key IS NULL)
        ))
    )
);

INSERT INTO recording_entry_v3 (id, source, target_key, project_id, unassigned_reason, started_at_utc_ms, ended_at_utc_ms)
SELECT id, source, target_key, project_id, unassigned_reason, started_at_utc_ms, ended_at_utc_ms FROM recording_entry;

DROP TABLE recording_entry;
ALTER TABLE recording_entry_v3 RENAME TO recording_entry;

-- チェックポイントの AUTOINCREMENT の上限を、手動登録と旧版の計測プロセスでも共有する。
INSERT INTO sqlite_sequence (name, seq)
SELECT 'recording_checkpoint', 0
WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'recording_checkpoint');

UPDATE sqlite_sequence
SET seq = MAX(
    seq,
    COALESCE((SELECT MAX(id) FROM recording_checkpoint), 0),
    COALESCE((SELECT MAX(id) FROM recording_entry), 0)
)
WHERE name = 'recording_checkpoint';

CREATE TABLE recording_revision (
    entry_id INTEGER NOT NULL REFERENCES recording_entry (id) ON DELETE CASCADE,
    revision INTEGER NOT NULL CHECK (revision >= 0),
    changed_at_utc_ms INTEGER NOT NULL,
    before_values TEXT,
    after_values TEXT NOT NULL,
    PRIMARY KEY (entry_id, revision),
    CHECK ((revision = 0 AND before_values IS NULL) OR (revision > 0 AND before_values IS NOT NULL))
);
