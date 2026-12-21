-- Scheduled tasks indexed metadata projection paired with entities table.
CREATE TABLE scheduled_tasks (
    id TEXT NOT NULL PRIMARY KEY
        CHECK (typeof(id) = 'text' AND length(CAST(id AS BLOB)) BETWEEN 1 AND 256),
    project_id TEXT NOT NULL
        CHECK (typeof(project_id) = 'text' AND length(CAST(project_id AS BLOB)) BETWEEN 1 AND 256),
    bound_mission_id TEXT
        CHECK (bound_mission_id IS NULL OR (typeof(bound_mission_id) = 'text' AND length(CAST(bound_mission_id AS BLOB)) BETWEEN 1 AND 256)),
    title TEXT NOT NULL
        CHECK (typeof(title) = 'text' AND length(CAST(title AS BLOB)) BETWEEN 1 AND 200),
    enabled INTEGER NOT NULL
        CHECK (typeof(enabled) = 'integer' AND enabled IN (0, 1)),
    next_run_at_ms INTEGER
        CHECK (next_run_at_ms IS NULL OR typeof(next_run_at_ms) = 'integer'),
    run_count INTEGER NOT NULL DEFAULT 0
        CHECK (typeof(run_count) = 'integer' AND run_count >= 0),
    last_run_at_ms INTEGER
        CHECK (last_run_at_ms IS NULL OR typeof(last_run_at_ms) = 'integer'),
    last_run_status INTEGER
        CHECK (last_run_status IS NULL OR (typeof(last_run_status) = 'integer' AND last_run_status IN (0, 1, 2, 3))),
    updated_at_ms INTEGER NOT NULL
        CHECK (typeof(updated_at_ms) = 'integer' AND updated_at_ms >= 0),
    created_at_ms INTEGER NOT NULL
        CHECK (typeof(created_at_ms) = 'integer' AND created_at_ms >= 0),
    client_request_id TEXT NOT NULL
        CHECK (typeof(client_request_id) = 'text' AND length(CAST(client_request_id AS BLOB)) <= 256),
    body BLOB NOT NULL
        CHECK (typeof(body) = 'blob' AND length(body) > 0)
);
CREATE INDEX idx_scheduled_tasks_due ON scheduled_tasks (enabled, next_run_at_ms);
CREATE INDEX idx_scheduled_tasks_project ON scheduled_tasks (project_id);
