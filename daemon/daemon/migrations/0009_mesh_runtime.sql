CREATE TABLE mesh_peer_pins (
  env_id TEXT PRIMARY KEY,
  ed25519_pub BLOB NOT NULL CHECK (length(ed25519_pub) = 32),
  noise_x25519_pub BLOB NOT NULL CHECK (length(noise_x25519_pub) = 32),
  sealing_x25519_pub BLOB NOT NULL CHECK (length(sealing_x25519_pub) = 32),
  rotation_record BLOB,
  rotation_seq INTEGER NOT NULL DEFAULT 0 CHECK (rotation_seq >= 0),
  linked_at INTEGER NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1))
);

CREATE UNIQUE INDEX mesh_peer_pins_noise_idx ON mesh_peer_pins (noise_x25519_pub);

CREATE TABLE device_keys (
  device_id TEXT PRIMARY KEY CHECK (device_id NOT LIKE 'peer:%'),
  principal_id TEXT NOT NULL,
  ed25519_pub BLOB NOT NULL CHECK (length(ed25519_pub) = 32),
  x25519_pub BLOB NOT NULL CHECK (length(x25519_pub) = 32),
  cert BLOB NOT NULL,
  scopes_json TEXT NOT NULL,
  issued_at INTEGER NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1))
);

CREATE UNIQUE INDEX device_keys_x25519_idx ON device_keys (x25519_pub);

CREATE TABLE read_challenges (
  nonce BLOB PRIMARY KEY,
  device_id TEXT NOT NULL,
  destination_env_id TEXT NOT NULL,
  expires_at INTEGER NOT NULL
);

CREATE INDEX read_challenges_expires_idx ON read_challenges (expires_at);
CREATE INDEX read_nonce_seen_expires_idx ON read_nonce_seen (expires_at);
CREATE INDEX peer_snapshot_cache_device_idx ON peer_snapshot_cache (device_id);

CREATE TABLE coord_revocations_seen (
  nonce TEXT PRIMARY KEY,
  operator_pub TEXT NOT NULL,
  issued_at_ms INTEGER NOT NULL
);

CREATE TABLE quarantine_attempts (
  dispatch_id TEXT NOT NULL,
  attempt_id TEXT NOT NULL,
  direction TEXT NOT NULL CHECK (direction IN ('peer_receive', 'origin_return')),
  state TEXT NOT NULL CHECK (state IN ('receiving', 'verified', 'imported_unreferenced', 'staged', 'failed')),
  tip_sha TEXT,
  published_at INTEGER,
  PRIMARY KEY (dispatch_id, attempt_id)
);

CREATE INDEX quarantine_attempts_state_idx ON quarantine_attempts (state);

CREATE TABLE dispatch_credentials (
  dispatch_id TEXT NOT NULL,
  credential_id TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('proxy', 'lease', 'provider')),
  expires_at_ms INTEGER NOT NULL,
  proxy_revoked_at_ms INTEGER,
  upstream_revoked_at_ms INTEGER,
  PRIMARY KEY (dispatch_id, credential_id)
);

CREATE TABLE remote_command_logs (
  command_id TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  stream TEXT NOT NULL CHECK (stream IN ('stdout', 'stderr')),
  body BLOB NOT NULL,
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY (command_id, ordinal)
);

CREATE TABLE dispatch_tombstones (
  dispatch_id TEXT PRIMARY KEY,
  origin_env_id TEXT NOT NULL,
  dispatch_fence INTEGER NOT NULL,
  reason TEXT NOT NULL,
  tombstoned_at_ms INTEGER NOT NULL
);

CREATE TABLE credential_accounts (
  account_key TEXT PRIMARY KEY,
  owner_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'draining', 'purged', 'awaiting_reauth', 'disconnected')),
  transfer_id TEXT,
  successor_env_id TEXT,
  refresh_in_progress INTEGER NOT NULL DEFAULT 0 CHECK (refresh_in_progress IN (0, 1)),
  old_token_digest BLOB,
  purge_proof BLOB,
  updated_at_ms INTEGER NOT NULL,
  CHECK (successor_env_id IS NULL OR transfer_id IS NOT NULL),
  CHECK ((state IN ('draining', 'purged')) = (successor_env_id IS NOT NULL))
);

ALTER TABLE remote_dispatches ADD COLUMN repo_id TEXT;
ALTER TABLE remote_dispatches ADD COLUMN trust_profile TEXT;
ALTER TABLE remote_dispatches ADD COLUMN attempt_id TEXT;
ALTER TABLE remote_dispatches ADD COLUMN stale_since_ms INTEGER;
ALTER TABLE remote_dispatches ADD COLUMN promotion_cgroup_path TEXT;
ALTER TABLE remote_dispatches ADD COLUMN promotion_shim_pid INTEGER;
ALTER TABLE remote_dispatches ADD COLUMN promotion_start_identity TEXT;
ALTER TABLE remote_dispatches ADD COLUMN promotion_boot_id TEXT;
ALTER TABLE remote_dispatches ADD COLUMN promotion_proc_state TEXT CHECK (promotion_proc_state IS NULL OR promotion_proc_state IN ('spawning', 'gated', 'running', 'exited'));
ALTER TABLE remote_dispatches ADD COLUMN promotion_exited_at_ms INTEGER;

CREATE INDEX remote_dispatches_reserved_idx ON remote_dispatches (mission_id, lane_id) WHERE promotion_state = 'reserved';
CREATE INDEX remote_dispatches_lane_state_idx ON remote_dispatches (mission_id, lane_id, state);
CREATE INDEX remote_dispatches_lane_idx ON remote_dispatches (lane_id, state);

ALTER TABLE dispatch_worktrees ADD COLUMN sandbox_cgroup_path TEXT;
ALTER TABLE dispatch_worktrees ADD COLUMN sandbox_shim_pid INTEGER;
ALTER TABLE dispatch_worktrees ADD COLUMN sandbox_start_identity TEXT;
ALTER TABLE dispatch_worktrees ADD COLUMN sandbox_boot_id TEXT;
ALTER TABLE dispatch_worktrees ADD COLUMN sandbox_proc_state TEXT CHECK (sandbox_proc_state IS NULL OR sandbox_proc_state IN ('spawning', 'gated', 'running', 'exited'));
ALTER TABLE dispatch_worktrees ADD COLUMN sandbox_exited_at_ms INTEGER;

CREATE INDEX dispatch_worktrees_state_idx ON dispatch_worktrees (state);

ALTER TABLE remote_commands ADD COLUMN sandbox_cgroup_path TEXT;
ALTER TABLE remote_commands ADD COLUMN sandbox_shim_pid INTEGER;
ALTER TABLE remote_commands ADD COLUMN sandbox_start_identity TEXT;
ALTER TABLE remote_commands ADD COLUMN sandbox_boot_id TEXT;
ALTER TABLE remote_commands ADD COLUMN sandbox_proc_state TEXT CHECK (sandbox_proc_state IS NULL OR sandbox_proc_state IN ('spawning', 'gated', 'running', 'exited'));
ALTER TABLE remote_commands ADD COLUMN sandbox_exited_at_ms INTEGER;
ALTER TABLE remote_commands ADD COLUMN exec_reserved_at_ms INTEGER;
ALTER TABLE remote_commands ADD COLUMN exit_code INTEGER;

ALTER TABLE credential_grants ADD COLUMN lease_expires_at_ms INTEGER;
