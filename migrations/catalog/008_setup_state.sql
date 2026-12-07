CREATE TABLE setup_state (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    completed INTEGER NOT NULL DEFAULT 0
        CHECK (typeof(completed) = 'integer' AND completed IN (0, 1))
);
