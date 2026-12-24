CREATE TABLE receipts_v6 (
  actor TEXT NOT NULL,
  environment_id TEXT NOT NULL,
  client_request_id TEXT NOT NULL,
  device_id TEXT NOT NULL,
  method TEXT NOT NULL,
  digest TEXT NOT NULL,
  request BLOB NOT NULL,
  receipt BLOB NOT NULL,
  committed_cursor INTEGER NOT NULL,
  format_version INTEGER NOT NULL DEFAULT 0,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  owner_epoch_raw TEXT NULL CHECK (owner_epoch_raw IS NULL OR (length(owner_epoch_raw) > 0 AND owner_epoch_raw NOT GLOB '*[^0-9]*')),
  command_digest BLOB NULL CHECK (is_legacy_pre_0006 = 1 OR command_digest IS NOT NULL),
  legacy_target_id TEXT,
  is_legacy_pre_0006 INTEGER NOT NULL DEFAULT 0 CHECK (is_legacy_pre_0006 IN (0, 1)),
  legacy_epoch_unset INTEGER NOT NULL DEFAULT 0 CHECK (legacy_epoch_unset IN (0, 1)),
  provenance_unknown INTEGER NOT NULL DEFAULT 0 CHECK (provenance_unknown IN (0, 1)),
  PRIMARY KEY (actor, device_id, environment_id, client_request_id)
);

CREATE TABLE peer_snapshot_cache (
  peer_env_id TEXT NOT NULL,
  device_id TEXT NOT NULL,
  principal_id TEXT NOT NULL,
  interest_scope TEXT NOT NULL,
  kind TEXT NOT NULL,
  entity_id TEXT NOT NULL,
  stream_epoch TEXT NOT NULL,
  cursor INTEGER NOT NULL,
  cache_grant_expires_at INTEGER NOT NULL,
  grant_envelope_blob BLOB NOT NULL,
  grant_signature BLOB NOT NULL,
  body BLOB NOT NULL,
  PRIMARY KEY (peer_env_id, device_id, principal_id, interest_scope, kind, entity_id)
);

CREATE TABLE read_nonce_seen (
  device_id TEXT NOT NULL,
  read_nonce BLOB NOT NULL,
  channel_binding_hash BLOB NOT NULL,
  interest_scope_digest BLOB NOT NULL,
  expires_at INTEGER NOT NULL,
  PRIMARY KEY (device_id, read_nonce)
);

CREATE TABLE remote_dispatches (
  dispatch_id TEXT PRIMARY KEY,
  mission_id TEXT NOT NULL,
  lane_id TEXT NOT NULL,
  agent_id TEXT NOT NULL,
  peer_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  dispatch_fence INTEGER NOT NULL,
  base_sha TEXT NOT NULL,
  dispatched_sha TEXT NOT NULL,
  result_head_sha TEXT,
  lease_expires_at INTEGER NOT NULL,
  state TEXT NOT NULL,
  promotion_state TEXT NOT NULL DEFAULT 'none' CHECK (promotion_state IN ('none', 'reserved', 'committed', 'rolled_back')),
  promotion_worker_id TEXT,
  cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)),
  staging_ref TEXT,
  target_ref TEXT,
  expected_old_sha TEXT,
  candidate_sha TEXT,
  updated_cursor INTEGER NOT NULL
);

CREATE TABLE remote_commands (
  command_id TEXT PRIMARY KEY,
  mission_id TEXT NOT NULL,
  lane_id TEXT NOT NULL,
  peer_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  dispatch_fence INTEGER NOT NULL,
  lease_id TEXT NOT NULL,
  lease_fence INTEGER NOT NULL,
  state TEXT NOT NULL,
  result_artifact_ref TEXT,
  updated_cursor INTEGER NOT NULL
);

CREATE TABLE dispatch_worktrees (
  dispatch_id TEXT PRIMARY KEY,
  repo_id TEXT NOT NULL,
  trust_profile TEXT NOT NULL,
  slot_id TEXT NOT NULL,
  origin_env_id TEXT NOT NULL,
  pgid INTEGER,
  lease_expires_at INTEGER NOT NULL,
  peer_quiesced_at INTEGER,
  state TEXT NOT NULL,
  last_contact_ms INTEGER NOT NULL
);

CREATE TABLE peer_inbox (
  origin_env_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  sender_sig BLOB NOT NULL,
  payload_digest BLOB NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  dispatch_fence INTEGER NOT NULL DEFAULT 0,
  received_cursor INTEGER NOT NULL,
  PRIMARY KEY (origin_env_id, message_id)
);

CREATE TABLE peer_outbox (
  dest_env_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  payload BLOB NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  dispatch_fence INTEGER NOT NULL DEFAULT 0,
  state TEXT NOT NULL,
  created_cursor INTEGER NOT NULL,
  PRIMARY KEY (dest_env_id, message_id)
);

CREATE TABLE peer_acks (
  peer_env_id TEXT NOT NULL,
  message_id TEXT NOT NULL,
  ack_digest BLOB NOT NULL,
  acked_cursor INTEGER NOT NULL,
  PRIMARY KEY (peer_env_id, message_id)
);

CREATE TABLE credential_grants (
  account_key TEXT NOT NULL,
  peer_env_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('static', 'oauth_lease')),
  sharing_state TEXT NOT NULL DEFAULT 'active' CHECK (sharing_state IN ('active', 'draining', 'purged')),
  owner_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  grant_generation INTEGER NOT NULL,
  token_generation INTEGER NOT NULL DEFAULT 0,
  revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1)),
  PRIMARY KEY (account_key, peer_env_id)
);

CREATE TABLE credential_revocations (
  account_key TEXT NOT NULL,
  peer_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  grant_generation INTEGER NOT NULL,
  revoked_at_ms INTEGER NOT NULL,
  PRIMARY KEY (account_key, peer_env_id, owner_epoch, grant_generation)
);
