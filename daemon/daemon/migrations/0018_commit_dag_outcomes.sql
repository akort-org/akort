CREATE TABLE IF NOT EXISTS commit_dag_outcomes (
    actor TEXT NOT NULL,
    environment_id TEXT NOT NULL,
    client_request_id TEXT NOT NULL,
    device_id TEXT NOT NULL,
    outcome_json TEXT NOT NULL,
    PRIMARY KEY (actor, environment_id, client_request_id, device_id)
);
