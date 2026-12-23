CREATE TABLE environment (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
  environment_id TEXT NOT NULL,
  stream_epoch TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE event_log (
  environment_id TEXT NOT NULL,
  stream_epoch TEXT NOT NULL,
  cursor INTEGER NOT NULL,
  event_id TEXT NOT NULL UNIQUE,
  aggregate_kind TEXT NOT NULL,
  aggregate_id TEXT NOT NULL,
  client_request_id TEXT,
  body BLOB NOT NULL,
  PRIMARY KEY (environment_id, stream_epoch, cursor)
);
CREATE INDEX event_log_aggregate ON event_log (aggregate_kind, aggregate_id, cursor);

CREATE TABLE receipts (
  actor TEXT NOT NULL,
  environment_id TEXT NOT NULL,
  client_request_id TEXT NOT NULL,
  device_id TEXT NOT NULL,
  method TEXT NOT NULL,
  digest TEXT NOT NULL,
  request BLOB NOT NULL,
  receipt BLOB NOT NULL,
  committed_cursor INTEGER NOT NULL,
  PRIMARY KEY (actor, environment_id, client_request_id)
);

CREATE TABLE outbox (
  intent_key TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  payload BLOB NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('pending', 'claimed', 'done')),
  claim_generation INTEGER NOT NULL DEFAULT 0,
  created_cursor INTEGER NOT NULL
);
CREATE INDEX outbox_pending ON outbox (state, created_cursor);

CREATE TABLE effect_ledger (
  effect_key TEXT PRIMARY KEY,
  mission_id TEXT NOT NULL,
  target_kind TEXT NOT NULL,
  target_id TEXT NOT NULL,
  claim_generation INTEGER NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('claimed', 'settled')),
  outcome TEXT,
  settled_observation_id TEXT,
  claimed_cursor INTEGER NOT NULL,
  settled_cursor INTEGER
);
CREATE INDEX effect_ledger_unsettled ON effect_ledger (target_kind, target_id, state);

CREATE TABLE effect_observations (
  effect_key TEXT NOT NULL REFERENCES effect_ledger (effect_key) DEFERRABLE INITIALLY DEFERRED,
  observation_id TEXT NOT NULL,
  outcome TEXT NOT NULL,
  archived INTEGER NOT NULL,
  conflicting INTEGER NOT NULL,
  observed_cursor INTEGER NOT NULL,
  PRIMARY KEY (effect_key, observation_id)
);

CREATE TABLE tool_results (
  turn_id TEXT NOT NULL,
  call_id TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  tool_key TEXT NOT NULL,
  executed_on TEXT NOT NULL,
  outcome TEXT NOT NULL,
  pin_generation INTEGER NOT NULL,
  committed_cursor INTEGER NOT NULL,
  PRIMARY KEY (turn_id, call_id)
);

CREATE TABLE inference_slot_leases (
  origin_environment_id TEXT NOT NULL,
  turn_id TEXT NOT NULL,
  pin_generation INTEGER NOT NULL,
  lease_id TEXT NOT NULL UNIQUE,
  state TEXT NOT NULL CHECK (state IN ('reserved', 'released')),
  reserved_cursor INTEGER NOT NULL,
  PRIMARY KEY (origin_environment_id, turn_id, pin_generation)
);

CREATE TABLE archived_plan_nodes (
  mission_id TEXT NOT NULL,
  node_id TEXT NOT NULL,
  milestone_id TEXT NOT NULL,
  range_ordinal INTEGER NOT NULL,
  final_revision INTEGER NOT NULL,
  body BLOB NOT NULL,
  archived_cursor INTEGER NOT NULL,
  PRIMARY KEY (mission_id, node_id)
);
CREATE UNIQUE INDEX archived_plan_nodes_range ON archived_plan_nodes (milestone_id, range_ordinal);

CREATE TABLE recovery_batches (
  recovery_id TEXT PRIMARY KEY,
  revision INTEGER NOT NULL,
  body BLOB NOT NULL
);

CREATE TABLE recovery_leads (
  recovery_id TEXT NOT NULL REFERENCES recovery_batches (recovery_id) DEFERRABLE INITIALLY DEFERRED,
  lead_id TEXT NOT NULL,
  unresolved INTEGER NOT NULL,
  body BLOB NOT NULL,
  PRIMARY KEY (recovery_id, lead_id)
);

CREATE TABLE recovery_attempts (
  recovery_id TEXT NOT NULL REFERENCES recovery_batches (recovery_id) DEFERRABLE INITIALLY DEFERRED,
  idempotency_key TEXT NOT NULL,
  actor TEXT NOT NULL,
  selection_digest TEXT NOT NULL,
  selection TEXT NOT NULL,
  remaining_unresolved INTEGER NOT NULL,
  outcome_count INTEGER NOT NULL,
  committed_cursor INTEGER NOT NULL,
  PRIMARY KEY (recovery_id, idempotency_key)
);

CREATE TABLE recovery_outcomes (
  recovery_id TEXT NOT NULL,
  idempotency_key TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  lead_id TEXT NOT NULL,
  body BLOB NOT NULL,
  PRIMARY KEY (recovery_id, idempotency_key, ordinal),
  FOREIGN KEY (recovery_id, idempotency_key) REFERENCES recovery_attempts (recovery_id, idempotency_key) DEFERRABLE INITIALLY DEFERRED
);

CREATE TABLE entities (
  kind TEXT NOT NULL,
  id TEXT NOT NULL,
  body BLOB NOT NULL,
  updated_cursor INTEGER NOT NULL,
  PRIMARY KEY (kind, id)
);

CREATE TABLE state_snapshots (
  key TEXT PRIMARY KEY,
  cursor INTEGER NOT NULL,
  body TEXT NOT NULL
);
