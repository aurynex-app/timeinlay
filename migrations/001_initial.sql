CREATE TABLE active_checkpoint (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    slot INTEGER NOT NULL DEFAULT 1 UNIQUE CHECK (slot = 1),
    target INTEGER NOT NULL CHECK (target IN (1, 2)),
    started_at_utc_ms INTEGER NOT NULL,
    last_saved_at_utc_ms INTEGER NOT NULL CHECK (last_saved_at_utc_ms >= started_at_utc_ms)
);

CREATE TABLE work_entry (
    id INTEGER PRIMARY KEY,
    target INTEGER NOT NULL CHECK (target IN (1, 2)),
    started_at_utc_ms INTEGER NOT NULL,
    ended_at_utc_ms INTEGER NOT NULL CHECK (ended_at_utc_ms - started_at_utc_ms >= 1000)
);

PRAGMA user_version = 1;
