-- Project settings (icon, favicon, archive state) and ordered multi-repo tracked folders.
CREATE TABLE project_settings (
    project_id TEXT PRIMARY KEY
        CHECK (typeof(project_id) = 'text' AND length(CAST(project_id AS BLOB)) > 0),
    icon_kind TEXT
        CHECK (icon_kind IS NULL OR icon_kind IN ('lucide', 'emoji', 'monogram')),
    icon_value TEXT
        CHECK (icon_value IS NULL OR (typeof(icon_value) = 'text' AND length(CAST(icon_value AS BLOB)) BETWEEN 1 AND 64)),
    icon_color TEXT
        CHECK (icon_color IS NULL OR icon_color IN (
            'gray', 'red', 'orange', 'amber', 'yellow', 'lime', 'green', 'emerald', 'teal',
            'cyan', 'sky', 'blue', 'indigo', 'violet', 'purple', 'fuchsia', 'pink', 'rose'
        )),
    favicon_path TEXT NOT NULL DEFAULT ''
        CHECK (typeof(favicon_path) = 'text' AND length(CAST(favicon_path AS BLOB)) <= 256 AND instr(favicon_path, char(0)) = 0),
    archived INTEGER NOT NULL DEFAULT 0
        CHECK (typeof(archived) = 'integer' AND archived IN (0, 1)),
    updated_at TEXT NOT NULL
        CHECK (typeof(updated_at) = 'text' AND length(CAST(updated_at AS BLOB)) > 0),
    CHECK (
        (icon_kind IS NULL AND icon_value IS NULL AND icon_color IS NULL)
        OR (icon_kind IS NOT NULL AND icon_value IS NOT NULL AND icon_color IS NOT NULL)
    )
);

CREATE TABLE project_tracked_folders (
    project_id TEXT NOT NULL
        CHECK (typeof(project_id) = 'text' AND length(CAST(project_id AS BLOB)) > 0),
    ordinal INTEGER NOT NULL
        CHECK (typeof(ordinal) = 'integer' AND ordinal >= 0 AND ordinal < 128),
    folder_path TEXT NOT NULL
        CHECK (typeof(folder_path) = 'text' AND length(CAST(folder_path AS BLOB)) BETWEEN 1 AND 1024 AND instr(folder_path, char(0)) = 0),
    folder_name TEXT NOT NULL
        CHECK (typeof(folder_name) = 'text' AND length(CAST(folder_name AS BLOB)) BETWEEN 1 AND 128),
    PRIMARY KEY (project_id, ordinal),
    UNIQUE (project_id, folder_path)
);

CREATE INDEX project_tracked_folders_project_ordinal_idx
    ON project_tracked_folders (project_id, ordinal);
