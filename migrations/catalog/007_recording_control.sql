CREATE TABLE recording_control (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    stop_generation INTEGER NOT NULL CHECK (typeof(stop_generation) = 'integer' AND stop_generation >= 0)
);

INSERT INTO recording_control (slot, stop_generation) VALUES (1, 0);
