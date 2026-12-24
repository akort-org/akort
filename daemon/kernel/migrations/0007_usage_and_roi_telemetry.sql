CREATE TABLE usage_calls (
  event_id              TEXT PRIMARY KEY,
  mission_id            TEXT NOT NULL,
  agent_id              TEXT NOT NULL,
  parent_agent_id       TEXT,
  plan_node_id          TEXT,
  role_key              TEXT NOT NULL,
  is_coordinator        INTEGER NOT NULL CHECK (is_coordinator IN (0, 1)),
  account_key           TEXT NOT NULL,
  harness_key           TEXT NOT NULL,
  model_key             TEXT NOT NULL,
  call_ordinal          INTEGER NOT NULL,
  uncached_in_tokens    INTEGER NOT NULL,
  cached_read_tokens    INTEGER NOT NULL,
  cache_write_5m_tokens INTEGER NOT NULL DEFAULT 0,
  cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens         INTEGER NOT NULL,
  reasoning_tokens      INTEGER NOT NULL DEFAULT 0,
  context_window_tokens INTEGER NOT NULL,
  long_ctx_tier_hit     INTEGER NOT NULL DEFAULT 0 CHECK (long_ctx_tier_hit IN (0, 1)),
  compaction_occurred   INTEGER NOT NULL DEFAULT 0 CHECK (compaction_occurred IN (0, 1)),
  pre_compact_tokens    INTEGER,
  cost_micros           INTEGER,
  root_model_cost_micros INTEGER,
  occurred_at           TEXT NOT NULL
);
CREATE INDEX usage_calls_mission_idx ON usage_calls (mission_id, occurred_at);
CREATE INDEX usage_calls_agent_idx   ON usage_calls (agent_id, call_ordinal);
CREATE INDEX usage_calls_node_idx    ON usage_calls (plan_node_id) WHERE plan_node_id IS NOT NULL;

CREATE TABLE review_telemetry (
  review_id             TEXT PRIMARY KEY,
  mission_id            TEXT NOT NULL,
  plan_id               TEXT,
  plan_node_id          TEXT,
  review_kind           TEXT NOT NULL CHECK (review_kind IN ('spec_initial','spec_delta','code_initial','code_rereview')),
  review_slot_id        TEXT,
  slot_use_ordinal      INTEGER NOT NULL DEFAULT 1,
  reviewer_agent_id     TEXT NOT NULL,
  verdict               TEXT NOT NULL CHECK (verdict IN ('approve','request_changes','reject')),
  blocking_count        INTEGER NOT NULL DEFAULT 0,
  followup_count        INTEGER NOT NULL DEFAULT 0,
  changed_files_count   INTEGER,
  review_input_tokens   INTEGER NOT NULL,
  review_cost_micros    INTEGER,
  baseline_review_id    TEXT,
  fix_round_cost_micros INTEGER,
  occurred_at           TEXT NOT NULL
);
CREATE INDEX review_telemetry_mission_idx ON review_telemetry (mission_id, review_kind, occurred_at);

CREATE TABLE guardrail_events (
  event_id              TEXT PRIMARY KEY,
  mission_id            TEXT NOT NULL,
  kind                  TEXT NOT NULL CHECK (kind IN ('file_lock_conflict_prevented','exclusive_resource_queued','stale_sha_blocked','untriaged_finding_blocked')),
  plan_node_id          TEXT,
  detail                TEXT,
  occurred_at           TEXT NOT NULL
);
CREATE INDEX guardrail_events_mission_idx ON guardrail_events (mission_id, kind);
