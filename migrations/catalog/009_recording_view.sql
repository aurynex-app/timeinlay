ALTER TABLE recording_checkpoint ADD COLUMN terminal_session_key TEXT
    CHECK (terminal_session_key IS NULL OR (
        source = 'terminal' AND target_key IS NULL AND
        length(terminal_session_key) = 32 AND terminal_session_key NOT GLOB '*[^0-9a-f]*'
    ));

ALTER TABLE recording_entry ADD COLUMN terminal_session_key TEXT
    CHECK (terminal_session_key IS NULL OR (
        source = 'terminal' AND target_key IS NULL AND
        length(terminal_session_key) = 32 AND terminal_session_key NOT GLOB '*[^0-9a-f]*'
    ));

CREATE TABLE recording_view (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    generation INTEGER NOT NULL CHECK (generation >= 0)
);

INSERT INTO recording_view (slot, generation) VALUES (1, 0);

CREATE TRIGGER recording_view_after_insert AFTER INSERT ON recording_entry
BEGIN
    UPDATE recording_view SET generation = generation + 1 WHERE slot = 1;
END;

CREATE TRIGGER recording_view_after_update AFTER UPDATE ON recording_entry
BEGIN
    UPDATE recording_view SET generation = generation + 1 WHERE slot = 1;
END;

CREATE TRIGGER recording_view_after_delete AFTER DELETE ON recording_entry
BEGIN
    UPDATE recording_view SET generation = generation + 1 WHERE slot = 1;
END;
