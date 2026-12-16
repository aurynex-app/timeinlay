CREATE TABLE project (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    name TEXT NOT NULL CHECK (name <> ''),
    status TEXT NOT NULL CHECK (status IN ('ongoing', 'finished')),
    tracking_enabled INTEGER NOT NULL CHECK (tracking_enabled IN (0, 1))
);

CREATE TABLE target_rule (
    id INTEGER PRIMARY KEY AUTOINCREMENT CHECK (id > 0),
    project_id INTEGER NOT NULL REFERENCES project (id),
    kind TEXT NOT NULL CHECK (kind IN ('vscode_file', 'vscode_folder', 'terminal_folder', 'google_document')),
    local_path TEXT,
    google_service TEXT,
    google_document_id TEXT,
    CHECK (
        (kind IN ('vscode_file', 'vscode_folder', 'terminal_folder')
            AND local_path IS NOT NULL AND local_path <> ''
            AND google_service IS NULL AND google_document_id IS NULL)
        OR (kind = 'google_document' AND local_path IS NULL
            AND google_service IS NOT NULL AND google_service IN ('docs', 'sheets', 'slides')
            AND google_document_id IS NOT NULL AND google_document_id <> '')
    )
);
