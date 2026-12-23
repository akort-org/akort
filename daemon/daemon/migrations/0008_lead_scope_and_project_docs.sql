CREATE TABLE scope_ledgers (mission_id TEXT NOT NULL, agent_id TEXT NOT NULL, plan_node_id TEXT,
  revision INTEGER NOT NULL, body BLOB NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY (mission_id, agent_id));
CREATE INDEX scope_ledgers_node_idx ON scope_ledgers (plan_node_id) WHERE plan_node_id IS NOT NULL;
CREATE TABLE lead_direct_work_counters (agent_id TEXT NOT NULL, mission_id TEXT NOT NULL,
  threshold TEXT NOT NULL CHECK (threshold IN ('file_edits','changed_loc','command_output','command_duration')),
  crossings INTEGER NOT NULL DEFAULT 0, edited_files INTEGER NOT NULL DEFAULT 0, changed_loc INTEGER NOT NULL DEFAULT 0,
  last_crossed_at TEXT NOT NULL, PRIMARY KEY (agent_id, threshold));
CREATE TABLE project_docs (doc_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, rel_path TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('overview','domain','invariant','decision','runbook','external')),
  title TEXT NOT NULL, summary TEXT NOT NULL, tags_json TEXT NOT NULL DEFAULT '[]', content_sha256 TEXT NOT NULL,
  token_estimate INTEGER NOT NULL, last_verified_commit TEXT, stale INTEGER NOT NULL DEFAULT 0 CHECK (stale IN (0,1)),
  stale_files_json TEXT NOT NULL DEFAULT '[]', revision INTEGER NOT NULL, UNIQUE (project_id, rel_path));
CREATE TABLE project_doc_sections (doc_id TEXT NOT NULL, section_slug TEXT NOT NULL, ordinal INTEGER NOT NULL,
  heading TEXT NOT NULL, level INTEGER NOT NULL CHECK (level IN (1,2,3)), byte_start INTEGER NOT NULL,
  byte_len INTEGER NOT NULL, token_estimate INTEGER NOT NULL, PRIMARY KEY (doc_id, section_slug));
CREATE TABLE project_doc_paths (doc_id TEXT NOT NULL, path_prefix TEXT NOT NULL, PRIMARY KEY (doc_id, path_prefix));
CREATE INDEX project_doc_paths_prefix_idx ON project_doc_paths (path_prefix);
CREATE TABLE project_doc_bodies (doc_id TEXT PRIMARY KEY, body BLOB NOT NULL);
CREATE VIRTUAL TABLE project_docs_fts USING fts5(doc_id UNINDEXED, section_slug UNINDEXED, heading, body,
  tokenize = 'unicode61 remove_diacritics 2');
CREATE TABLE custom_role_bases (role_key TEXT PRIMARY KEY, base_role TEXT NOT NULL, updated_at TEXT NOT NULL);
CREATE TABLE project_repo_bindings (project_id TEXT PRIMARY KEY, repo_root TEXT NOT NULL CHECK (substr(repo_root,1,1) = '/'),
  updated_at TEXT NOT NULL);
ALTER TABLE tool_results ADD COLUMN session_gen INTEGER;
ALTER TABLE tool_results ADD COLUMN mcp_session_id TEXT;
ALTER TABLE staged_chunks ADD COLUMN staged_at_ms INTEGER;
ALTER TABLE staged_batches ADD COLUMN sealed_at_ms INTEGER;
ALTER TABLE staged_batches ADD COLUMN consumed_at_ms INTEGER;
CREATE INDEX staged_chunks_age_idx ON staged_chunks (staged_at_ms);
