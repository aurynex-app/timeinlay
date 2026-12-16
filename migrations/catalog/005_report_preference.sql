CREATE TABLE report_preference (
    slot INTEGER PRIMARY KEY CHECK (slot = 1),
    time_zone TEXT NOT NULL CHECK (time_zone <> '')
);
