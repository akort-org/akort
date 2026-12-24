CREATE TABLE session_handles (
  agent_id TEXT NOT NULL,
  harness_key TEXT NOT NULL,
  provider_key TEXT NOT NULL,
  account_key TEXT NOT NULL,
  external_session_id TEXT,
  state TEXT NOT NULL CHECK (state IN ('warm', 'hibernating', 'hibernated', 'resuming', 'recovery_hold', 'closed')),
  process_gen INTEGER NOT NULL DEFAULT 0,
  session_gen INTEGER NOT NULL DEFAULT 0,
  resume_attempt_id TEXT,
  launch_marker_state TEXT NOT NULL DEFAULT 'idle' CHECK (launch_marker_state IN ('idle', 'pre_spawn', 'spawning', 'running')),
  control_channel_uri TEXT,
  process_group_token TEXT,
  session_bind_token TEXT,
  last_delivered_ordinal INTEGER NOT NULL DEFAULT 0,
  last_activity_ms INTEGER NOT NULL DEFAULT 0,
  checkpoint_ref TEXT,
  PRIMARY KEY (agent_id, harness_key, provider_key, account_key)
);

CREATE TABLE agent_tokens (
  token_id TEXT PRIMARY KEY,
  agent_id TEXT NOT NULL,
  role_key TEXT NOT NULL,
  mission_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL DEFAULT 1 CHECK (owner_epoch >= 1),
  pin_generation INTEGER NOT NULL DEFAULT 0,
  secret_digest TEXT NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1))
);
CREATE INDEX agent_tokens_agent_revoked ON agent_tokens (agent_id, revoked);

CREATE TABLE delta_delivery_cursors (
  agent_id TEXT PRIMARY KEY,
  critical_cursor_seq INTEGER NOT NULL DEFAULT 0,
  normal_cursor_seq INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE stage_nudges (
  agent_id TEXT NOT NULL,
  stage_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  nudge_count INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (agent_id, stage_id, turn_id)
);

CREATE TABLE watcher_cursors (
  watcher_id TEXT PRIMARY KEY,
  trigger_spec_json TEXT NOT NULL,
  catchup_policy TEXT NOT NULL DEFAULT 'coalesce_one' CHECK (catchup_policy IN ('skip', 'coalesce_one', 'run_once')),
  generation INTEGER NOT NULL DEFAULT 1,
  last_fingerprint TEXT,
  next_run_ms INTEGER,
  consecutive_quiet INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE watcher_runs (
  run_id TEXT PRIMARY KEY,
  watcher_id TEXT NOT NULL,
  watcher_generation INTEGER NOT NULL,
  trigger_key TEXT NOT NULL,
  state TEXT NOT NULL,
  outcome TEXT,
  notification_idempotency_key TEXT,
  started_at TEXT NOT NULL,
  finished_at TEXT,
  UNIQUE (watcher_id, watcher_generation, trigger_key)
);

CREATE TABLE handoff_packets (
  packet_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  from_generation INTEGER NOT NULL,
  to_generation INTEGER NOT NULL,
  covered_from INTEGER NOT NULL,
  covered_to INTEGER NOT NULL,
  artifact_ref TEXT NOT NULL
);
