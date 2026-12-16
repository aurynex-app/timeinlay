CREATE TABLE tracking_preference (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    idle_threshold_seconds INTEGER NOT NULL DEFAULT 5
        CHECK (typeof(idle_threshold_seconds) = 'integer' AND idle_threshold_seconds BETWEEN 1 AND 2147483)
);

INSERT INTO tracking_preference (slot) VALUES (1);
