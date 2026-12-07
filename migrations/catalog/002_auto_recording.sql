CREATE TABLE recording_checkpoint (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    slot INTEGER NOT NULL DEFAULT 1 UNIQUE CHECK (slot = 1),
    source TEXT NOT NULL CHECK (source IN ('vscode', 'terminal', 'chrome')),
    target_key TEXT CHECK (target_key IS NULL OR target_key <> ''),
    project_id INTEGER REFERENCES project (id),
    unassigned_reason TEXT,
    started_at_utc_ms INTEGER NOT NULL,
    last_saved_at_utc_ms INTEGER NOT NULL CHECK (last_saved_at_utc_ms >= started_at_utc_ms),
    CHECK (
        (project_id IS NOT NULL AND unassigned_reason IS NULL AND target_key IS NOT NULL)
        OR (project_id IS NULL AND unassigned_reason IS NOT NULL AND (
            (unassigned_reason = 'conflicting_rules' AND target_key IS NOT NULL)
            OR (unassigned_reason = 'unconfirmed_directory' AND source = 'terminal' AND target_key IS NULL)
        ))
    )
);

CREATE TABLE recording_entry (
    id INTEGER PRIMARY KEY CHECK (id > 0),
    source TEXT NOT NULL CHECK (source IN ('vscode', 'terminal', 'chrome')),
    target_key TEXT CHECK (target_key IS NULL OR target_key <> ''),
    project_id INTEGER REFERENCES project (id),
    unassigned_reason TEXT,
    started_at_utc_ms INTEGER NOT NULL,
    ended_at_utc_ms INTEGER NOT NULL CHECK (ended_at_utc_ms - started_at_utc_ms >= 1000),
    CHECK (
        (project_id IS NOT NULL AND unassigned_reason IS NULL AND target_key IS NOT NULL)
        OR (project_id IS NULL AND unassigned_reason IS NOT NULL AND (
            (unassigned_reason = 'conflicting_rules' AND target_key IS NOT NULL)
            OR (unassigned_reason = 'unconfirmed_directory' AND source = 'terminal' AND target_key IS NULL)
        ))
    )
);
