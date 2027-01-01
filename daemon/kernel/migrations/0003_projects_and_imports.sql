-- Project folder bindings, and where each copied thread came from.

-- The CHECK mirrors `akort_proto::is_repo_root_path`.
CREATE TABLE project_repo_bindings (
  project_id TEXT PRIMARY KEY,
  repo_root TEXT NOT NULL CHECK (length(CAST(repo_root AS BLOB)) BETWEEN 1 AND 4096 AND instr(CAST(repo_root AS BLOB), x'00') = 0
    AND ((substr(repo_root, 1, 1) = '/' AND substr(repo_root, 1, 4) NOT IN ('//?/', '//./')) OR (length(repo_root) >= 3
    AND substr(repo_root, 1, 1) GLOB '[A-Za-z]' AND substr(repo_root, 2, 1) = ':' AND substr(repo_root, 3, 1) IN ('/', '\')))),
  updated_at TEXT NOT NULL,
  -- `akort_host_fs::folder_key`; NULL if the folder is known by its path only.
  folder_key TEXT CHECK (length(folder_key) > 0));

CREATE TABLE imported_threads (
  agent_id TEXT NOT NULL PRIMARY KEY CHECK (length(CAST(agent_id AS BLOB)) > 0),
  source TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  provider TEXT,
  model TEXT,
  imported_through INTEGER NOT NULL CHECK (imported_through >= 0)
) STRICT;
CREATE INDEX imported_threads_source_idx ON imported_threads (source, thread_id);

-- Ordinal 0 is the session in use, which the replay header names.
CREATE TABLE imported_sessions (
  agent_id TEXT NOT NULL CHECK (length(CAST(agent_id AS BLOB)) > 0),
  ordinal INTEGER NOT NULL CHECK (ordinal >= 0),
  provider TEXT,
  session_id TEXT NOT NULL,
  PRIMARY KEY (agent_id, ordinal)
) STRICT;
CREATE INDEX imported_sessions_session_idx ON imported_sessions (provider, session_id);
