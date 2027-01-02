-- Project memory limits and the durable ledger of launched resource scopes.

ALTER TABLE project_settings ADD COLUMN memory_max_mib INTEGER NOT NULL DEFAULT 0
  CHECK (typeof(memory_max_mib) = 'integer' AND memory_max_mib BETWEEN 0 AND 4294967295);
ALTER TABLE project_settings ADD COLUMN memory_high_mib INTEGER NOT NULL DEFAULT 0
  CHECK (typeof(memory_high_mib) = 'integer' AND memory_high_mib BETWEEN 0 AND 4294967295);

CREATE TABLE resource_scopes (
  launch_id TEXT NOT NULL PRIMARY KEY
    CHECK (typeof(launch_id) = 'text' AND length(CAST(launch_id AS BLOB)) > 0),
  kind TEXT NOT NULL CHECK (kind IN ('session', 'verify', 'in_process', 'unplaced')),
  project_id TEXT NOT NULL
    CHECK (typeof(project_id) = 'text' AND instr(project_id, char(0)) = 0),
  agent_id TEXT
    CHECK (agent_id IS NULL OR (typeof(agent_id) = 'text' AND length(CAST(agent_id AS BLOB)) > 0)),
  attempt_id TEXT
    CHECK (attempt_id IS NULL OR (typeof(attempt_id) = 'text' AND length(CAST(attempt_id AS BLOB)) > 0)),
  generation INTEGER
    CHECK (generation IS NULL OR (typeof(generation) = 'integer' AND generation >= 0)),
  command_index INTEGER
    CHECK (command_index IS NULL OR (typeof(command_index) = 'integer' AND command_index BETWEEN 0 AND 4294967295)),
  unit TEXT
    CHECK (unit IS NULL OR (typeof(unit) = 'text' AND length(CAST(unit AS BLOB)) > 0)),
  boot_id TEXT
    CHECK (boot_id IS NULL OR (typeof(boot_id) = 'text' AND length(CAST(boot_id AS BLOB)) > 0)),
  started_at TEXT NOT NULL
    CHECK (typeof(started_at) = 'text' AND length(CAST(started_at AS BLOB)) > 0),
  ended_at TEXT
    CHECK (ended_at IS NULL OR (typeof(ended_at) = 'text' AND length(CAST(ended_at AS BLOB)) > 0)),
  CHECK ((kind IN ('session', 'in_process') AND agent_id IS NOT NULL AND attempt_id IS NULL AND generation IS NULL AND command_index IS NULL)
    OR (kind = 'verify' AND attempt_id IS NOT NULL AND generation IS NOT NULL AND command_index IS NOT NULL AND agent_id IS NULL)
    OR (kind = 'unplaced' AND (
      (agent_id IS NOT NULL AND attempt_id IS NULL AND generation IS NULL AND command_index IS NULL)
      OR (attempt_id IS NOT NULL AND generation IS NOT NULL AND command_index IS NOT NULL AND agent_id IS NULL)
    ))),
  CHECK ((kind IN ('session', 'verify')) = (unit IS NOT NULL)),
  CHECK (length(CAST(project_id AS BLOB)) > 0 OR kind IN ('unplaced', 'in_process'))
) STRICT;

CREATE INDEX resource_scopes_agent_idx ON resource_scopes (agent_id, ended_at) WHERE agent_id IS NOT NULL;
CREATE INDEX resource_scopes_attempt_idx ON resource_scopes (attempt_id, generation, command_index) WHERE attempt_id IS NOT NULL;

-- The owner's own words in a mission; request_id is the plan change that quoted them. Whoever adds a deletion of missions must delete these rows too.
CREATE TABLE asked_messages (
  item_id TEXT NOT NULL PRIMARY KEY CHECK (length(CAST(item_id AS BLOB)) > 0),
  mission_id TEXT NOT NULL CHECK (length(CAST(mission_id AS BLOB)) > 0),
  message_id TEXT CHECK (message_id IS NULL OR length(CAST(message_id AS BLOB)) > 0),
  is_comment INTEGER NOT NULL CHECK (is_comment IN (0, 1)),
  body TEXT NOT NULL CHECK (length(CAST(body AS BLOB)) > 0),
  request_id TEXT CHECK (request_id IS NULL OR length(CAST(request_id AS BLOB)) > 0)
) STRICT;
CREATE INDEX asked_messages_mission_idx ON asked_messages (mission_id);
