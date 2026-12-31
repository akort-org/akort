-- The Akort state database. A shipped file never changes: a later schema change is a new numbered file.
-- REPLACE deletes a conflicting row without firing delete triggers (recursive_triggers is off), so `*_never_replaced` refuses the key first.
-- Triggers of one table fire newest first, so their order here decides which message a refused write reports.
-- Protected tables are WITHOUT ROWID, as REPLACE on a rowid deletes its holder unseen; update_resume_list and import_sessions guard theirs.

-- ===== Environment, events, receipts and effects =====
CREATE TABLE environment (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1), environment_id TEXT NOT NULL, stream_epoch TEXT NOT NULL, created_at TEXT NOT NULL);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE entities (
  kind TEXT NOT NULL, id TEXT NOT NULL, body BLOB NOT NULL, updated_cursor INTEGER NOT NULL, PRIMARY KEY (kind, id));
CREATE TABLE state_snapshots (
  key TEXT PRIMARY KEY, cursor INTEGER NOT NULL, body TEXT NOT NULL, codec INTEGER NOT NULL DEFAULT 0);

-- `codec` says how `body` is stored: 0 raw, 1 one zstd frame; `src/storage/codec.rs` is its only reader and writer.
CREATE TABLE event_log (
  environment_id TEXT NOT NULL, stream_epoch TEXT NOT NULL, cursor INTEGER NOT NULL, event_id TEXT NOT NULL UNIQUE,
  aggregate_kind TEXT NOT NULL, aggregate_id TEXT NOT NULL, client_request_id TEXT, body BLOB NOT NULL, scope BLOB NOT NULL,
  committed_at_ms INTEGER NOT NULL, codec INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (environment_id, stream_epoch, cursor));
CREATE INDEX event_log_aggregate ON event_log (aggregate_kind, aggregate_id, cursor);

CREATE TABLE event_log_usage (
  singleton INTEGER PRIMARY KEY CHECK (singleton = 1), logged_bytes INTEGER NOT NULL CHECK (logged_bytes >= 0));
INSERT INTO event_log_usage (singleton, logged_bytes) VALUES (1, 0);

-- The highest event cursor ever pruned; no row means nothing was pruned.
CREATE TABLE event_log_floor (
  environment_id TEXT NOT NULL, stream_epoch TEXT NOT NULL, pruned_through INTEGER NOT NULL, PRIMARY KEY (environment_id, stream_epoch));

-- `owner_epoch` is the exact u64 as canonical decimal text, which an INTEGER column cannot hold; `length` and GLOB stop at a NUL.
CREATE TABLE receipts (
  actor TEXT NOT NULL, device_id TEXT NOT NULL, environment_id TEXT NOT NULL, client_request_id TEXT NOT NULL, method TEXT NOT NULL,
  request BLOB NOT NULL, receipt BLOB NOT NULL, committed_cursor INTEGER NOT NULL,
  owner_epoch TEXT NOT NULL CHECK (typeof(owner_epoch) = 'text' AND length(owner_epoch) BETWEEN 1 AND 20
    AND length(CAST(owner_epoch AS BLOB)) = length(owner_epoch) AND owner_epoch NOT GLOB '*[^0-9]*'
    AND (owner_epoch = '0' OR owner_epoch NOT GLOB '0*') AND (length(owner_epoch) < 20 OR owner_epoch <= '18446744073709551615')),
  command_digest BLOB NOT NULL, PRIMARY KEY (actor, device_id, environment_id, client_request_id));

CREATE TABLE outbox (
  intent_key TEXT PRIMARY KEY, kind TEXT NOT NULL, payload BLOB NOT NULL,
  state TEXT NOT NULL CHECK (state IN ('pending', 'claimed', 'done')), claim_generation INTEGER NOT NULL DEFAULT 0,
  created_cursor INTEGER NOT NULL, target_kind TEXT NOT NULL DEFAULT '', target_id TEXT NOT NULL DEFAULT '');
CREATE INDEX outbox_pending ON outbox (state, created_cursor);
CREATE INDEX outbox_target ON outbox (target_kind, target_id, state);

CREATE TABLE effect_ledger (
  effect_key TEXT PRIMARY KEY, mission_id TEXT NOT NULL, target_kind TEXT NOT NULL, target_id TEXT NOT NULL,
  claim_generation INTEGER NOT NULL, state TEXT NOT NULL CHECK (state IN ('claimed', 'settled')), outcome TEXT, settled_observation_id TEXT,
  claimed_cursor INTEGER NOT NULL, settled_cursor INTEGER);
CREATE INDEX effect_ledger_unsettled ON effect_ledger (target_kind, target_id, state);

CREATE TABLE effect_observations (
  effect_key TEXT NOT NULL REFERENCES effect_ledger (effect_key) DEFERRABLE INITIALLY DEFERRED, observation_id TEXT NOT NULL,
  outcome TEXT NOT NULL, archived INTEGER NOT NULL, conflicting INTEGER NOT NULL, observed_cursor INTEGER NOT NULL,
  PRIMARY KEY (effect_key, observation_id));

CREATE TABLE tool_results (
  turn_id TEXT NOT NULL, call_id TEXT NOT NULL, agent_id TEXT NOT NULL, tool_key TEXT NOT NULL, executed_on TEXT NOT NULL,
  outcome TEXT NOT NULL, pin_generation INTEGER NOT NULL, committed_cursor INTEGER NOT NULL, session_gen INTEGER, mcp_session_id TEXT,
  PRIMARY KEY (turn_id, call_id));

CREATE TABLE inference_slot_leases (
  origin_environment_id TEXT NOT NULL, turn_id TEXT NOT NULL, pin_generation INTEGER NOT NULL, lease_id TEXT NOT NULL UNIQUE,
  state TEXT NOT NULL CHECK (state IN ('reserved', 'released')), reserved_cursor INTEGER NOT NULL,
  PRIMARY KEY (origin_environment_id, turn_id, pin_generation));

CREATE TABLE staged_chunks (
  batch_id TEXT NOT NULL, ordinal INTEGER NOT NULL, purpose INTEGER NOT NULL, chunk BLOB NOT NULL, staged_at_ms INTEGER NOT NULL,
  PRIMARY KEY (batch_id, ordinal));
CREATE INDEX staged_chunks_age_idx ON staged_chunks (staged_at_ms);

CREATE TABLE staged_batches (
  batch_id TEXT PRIMARY KEY, purpose INTEGER NOT NULL, digest TEXT NOT NULL, body BLOB NOT NULL, sealed_cursor INTEGER NOT NULL,
  sealed_at_ms INTEGER NOT NULL, consumed_at_ms INTEGER);

-- ===== Plans, recovery and speculative pipelining =====
CREATE TABLE archived_plan_nodes (
  mission_id TEXT NOT NULL, node_id TEXT NOT NULL, milestone_id TEXT NOT NULL, range_ordinal INTEGER NOT NULL,
  final_revision INTEGER NOT NULL, body BLOB NOT NULL, archived_cursor INTEGER NOT NULL, PRIMARY KEY (mission_id, node_id));
CREATE UNIQUE INDEX archived_plan_nodes_range ON archived_plan_nodes (milestone_id, range_ordinal);

CREATE TABLE recovery_batches (recovery_id TEXT PRIMARY KEY, revision INTEGER NOT NULL, body BLOB NOT NULL);
CREATE TABLE recovery_leads (
  recovery_id TEXT NOT NULL REFERENCES recovery_batches (recovery_id) DEFERRABLE INITIALLY DEFERRED, lead_id TEXT NOT NULL,
  unresolved INTEGER NOT NULL, body BLOB NOT NULL, PRIMARY KEY (recovery_id, lead_id));
CREATE TABLE recovery_attempts (
  recovery_id TEXT NOT NULL REFERENCES recovery_batches (recovery_id) DEFERRABLE INITIALLY DEFERRED, idempotency_key TEXT NOT NULL,
  actor TEXT NOT NULL, selection_digest TEXT NOT NULL, selection TEXT NOT NULL, remaining_unresolved INTEGER NOT NULL,
  outcome_count INTEGER NOT NULL, committed_cursor INTEGER NOT NULL, PRIMARY KEY (recovery_id, idempotency_key));
CREATE TABLE recovery_outcomes (
  recovery_id TEXT NOT NULL, idempotency_key TEXT NOT NULL, ordinal INTEGER NOT NULL, lead_id TEXT NOT NULL, body BLOB NOT NULL,
  PRIMARY KEY (recovery_id, idempotency_key, ordinal),
  FOREIGN KEY (recovery_id, idempotency_key) REFERENCES recovery_attempts (recovery_id, idempotency_key) DEFERRABLE INITIALLY DEFERRED);
CREATE TABLE commit_dag_outcomes (
  actor TEXT NOT NULL, environment_id TEXT NOT NULL, client_request_id TEXT NOT NULL, device_id TEXT NOT NULL, outcome_json TEXT NOT NULL,
  PRIMARY KEY (actor, environment_id, client_request_id, device_id));

-- Edges absent from this table unlock on 'verified'.
CREATE TABLE plan_edge_policies (
  edge_id TEXT PRIMARY KEY NOT NULL CHECK (edge_id != ''), unlock_on TEXT NOT NULL CHECK (unlock_on IN ('verified', 'code_ready')));
CREATE TABLE node_pipelining (
  node_id TEXT PRIMARY KEY NOT NULL CHECK (node_id != ''), code_ready INTEGER NOT NULL CHECK (code_ready IN (0, 1)),
  code_ready_sha TEXT NOT NULL CHECK (length(code_ready_sha) IN (40, 64)),
  code_ready_branch TEXT CHECK (code_ready_branch IS NULL OR code_ready_branch != ''),
  final_sha TEXT CHECK (final_sha IS NULL OR length(final_sha) IN (40, 64)));

-- One row per code_ready edge whose dependent has launched: what N owes to P.
CREATE TABLE node_upstreams (
  dependent_id TEXT NOT NULL CHECK (dependent_id != ''), prerequisite_id TEXT NOT NULL CHECK (prerequisite_id != ''),
  disposition TEXT NOT NULL CHECK (disposition IN ('after_done', 'speculative')),
  base_sha TEXT CHECK (base_sha IS NULL OR length(base_sha) IN (40, 64)), consumed_contracts TEXT,
  final_sha TEXT CHECK (final_sha IS NULL OR length(final_sha) IN (40, 64)), proven_upstream_sha TEXT, proven_tip TEXT, bump_json TEXT,
  state TEXT CHECK (state IS NULL OR state IN ('none', 'clean', 'needs_reconcile', 'reconciled')), reconciled_sha TEXT, needs_json TEXT,
  PRIMARY KEY (dependent_id, prerequisite_id), CHECK ((disposition = 'speculative') = (base_sha IS NOT NULL)),
  CHECK ((disposition = 'speculative') = (consumed_contracts IS NOT NULL)), CHECK ((disposition = 'speculative') = (state IS NOT NULL)),
  CHECK (disposition = 'speculative' OR (final_sha IS NULL AND proven_tip IS NULL AND bump_json IS NULL)),
  CHECK ((proven_upstream_sha IS NULL) = (proven_tip IS NULL)), CHECK ((state IS 'reconciled') = (reconciled_sha IS NOT NULL)),
  CHECK ((state IS 'needs_reconcile') = (needs_json IS NOT NULL)), CHECK (state IS NOT 'clean' OR final_sha IS base_sha),
  CHECK (state IS NOT 'reconciled' OR final_sha IS NOT NULL));
CREATE INDEX node_upstreams_prerequisite_idx ON node_upstreams (prerequisite_id);

-- The lane's verification baseline with the settled upstream changes merged in.
CREATE TABLE node_reconcile_baselines (
  node_id TEXT PRIMARY KEY NOT NULL CHECK (node_id != ''), baseline_sha TEXT NOT NULL CHECK (length(baseline_sha) IN (40, 64)),
  conflicts_json TEXT NOT NULL);

-- A worktree move that git may or may not have performed; closed by the settle transaction.
CREATE TABLE node_reconcile_moves (
  node_id TEXT PRIMARY KEY NOT NULL CHECK (node_id != ''), repo_root TEXT NOT NULL CHECK (repo_root != ''),
  worktree_path TEXT NOT NULL CHECK (worktree_path != ''), branch TEXT NOT NULL CHECK (branch != ''),
  old_tip TEXT NOT NULL CHECK (length(old_tip) IN (40, 64)), new_tip TEXT NOT NULL CHECK (length(new_tip) IN (40, 64)),
  plan_json TEXT NOT NULL, CHECK (old_tip != new_tip));

-- ===== Transcript =====
-- `import_scope` is the raw imported author a row verifies.
CREATE TABLE transcript_items (
  id TEXT PRIMARY KEY NOT NULL, thread_id TEXT NOT NULL, ordinal INTEGER NOT NULL, turn_id TEXT NOT NULL DEFAULT '',
  marker_id TEXT NOT NULL DEFAULT '', import_scope TEXT NOT NULL DEFAULT '', body BLOB NOT NULL, updated_cursor INTEGER NOT NULL,
  codec INTEGER NOT NULL DEFAULT 0);
CREATE INDEX transcript_thread ON transcript_items (thread_id, ordinal, id);
CREATE INDEX transcript_turn ON transcript_items (thread_id, turn_id, ordinal, id);
CREATE INDEX transcript_scope ON transcript_items (thread_id, import_scope);
CREATE INDEX transcript_marker ON transcript_items (thread_id, ordinal, id) WHERE marker_id <> '';
CREATE INDEX transcript_marker_id ON transcript_items (thread_id, marker_id) WHERE marker_id <> '';

-- Every id a transcript row references, by the lookup it serves ('artifact' or 'staged').
CREATE TABLE transcript_refs (
  ref_kind TEXT NOT NULL, ref_id TEXT NOT NULL, item_id TEXT NOT NULL, PRIMARY KEY (ref_kind, ref_id, item_id)) WITHOUT ROWID;
CREATE INDEX transcript_refs_item ON transcript_refs (item_id);

CREATE TABLE transcript_attachments (
  item_id TEXT NOT NULL CHECK (typeof(item_id) = 'text' AND length(CAST(item_id AS BLOB)) BETWEEN 1 AND 256),
  ordinal INTEGER NOT NULL CHECK (typeof(ordinal) = 'integer' AND ordinal >= 0),
  artifact_id TEXT NOT NULL CHECK (typeof(artifact_id) = 'text' AND length(CAST(artifact_id AS BLOB)) BETWEEN 1 AND 256),
  media_type TEXT NOT NULL CHECK (typeof(media_type) = 'text' AND length(CAST(media_type AS BLOB)) BETWEEN 1 AND 256),
  filename TEXT NOT NULL DEFAULT '' CHECK (typeof(filename) = 'text' AND length(CAST(filename AS BLOB)) <= 512),
  size_bytes INTEGER NOT NULL CHECK (typeof(size_bytes) = 'integer' AND size_bytes >= 0),
  sha256 TEXT NOT NULL CHECK (typeof(sha256) = 'text' AND length(CAST(sha256 AS BLOB)) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'),
  created_at_ms INTEGER NOT NULL CHECK (typeof(created_at_ms) = 'integer' AND created_at_ms >= 0), PRIMARY KEY (item_id, ordinal));
CREATE INDEX transcript_attachments_artifact_idx ON transcript_attachments (artifact_id);
CREATE TABLE tool_outputs (intent_key TEXT NOT NULL, turn_generation INTEGER NOT NULL, call_id TEXT NOT NULL, item_id TEXT NOT NULL,
  thread_id TEXT NOT NULL, artifact_id TEXT NOT NULL UNIQUE, ended INTEGER NOT NULL DEFAULT 0 CHECK (ended IN (0,1)),
  state TEXT NOT NULL CHECK (state IN ('open','succeeded','failed','ambiguous')), sha256 TEXT, size_bytes INTEGER NOT NULL DEFAULT 0,
  body BLOB CHECK (body IS NULL OR length(body) <= 16384), created_at_ms INTEGER NOT NULL, PRIMARY KEY (intent_key, turn_generation, call_id));
CREATE INDEX tool_outputs_body_idx ON tool_outputs (ended DESC, created_at_ms) WHERE body IS NOT NULL;
CREATE INDEX tool_outputs_row_idx ON tool_outputs (ended DESC, created_at_ms) WHERE state <> 'open';
CREATE TABLE tool_output_totals (id INTEGER PRIMARY KEY CHECK (id = 1), body_bytes INTEGER NOT NULL CHECK (body_bytes BETWEEN 0 AND 536870912),
  row_count INTEGER NOT NULL CHECK (row_count BETWEEN 0 AND 200000)); INSERT INTO tool_output_totals VALUES (1, 0, 0);

-- ===== Sessions, MCP tokens, watchers and handoff =====
CREATE TABLE session_handles (
  agent_id TEXT NOT NULL, harness_key TEXT NOT NULL, provider_key TEXT NOT NULL, account_key TEXT NOT NULL, external_session_id TEXT,
  state TEXT NOT NULL CHECK (state IN ('warm', 'hibernating', 'hibernated', 'resuming', 'recovery_hold', 'closed')),
  process_gen INTEGER NOT NULL DEFAULT 0, session_gen INTEGER NOT NULL DEFAULT 0, resume_attempt_id TEXT,
  launch_marker_state TEXT NOT NULL DEFAULT 'idle' CHECK (launch_marker_state IN ('idle', 'pre_spawn', 'spawning', 'running')),
  control_channel_uri TEXT, process_group_token TEXT, session_bind_token TEXT, last_delivered_ordinal INTEGER NOT NULL DEFAULT 0,
  last_activity_ms INTEGER NOT NULL DEFAULT 0, checkpoint_ref TEXT, PRIMARY KEY (agent_id, harness_key, provider_key, account_key));

CREATE TABLE agent_tokens (
  token_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, role_key TEXT NOT NULL, mission_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL DEFAULT 1 CHECK (owner_epoch >= 1), pin_generation INTEGER NOT NULL DEFAULT 0, secret_digest TEXT NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1)));
CREATE INDEX agent_tokens_agent_revoked ON agent_tokens (agent_id, revoked);

CREATE TABLE delta_delivery_cursors (
  agent_id TEXT PRIMARY KEY, critical_cursor_seq INTEGER NOT NULL DEFAULT 0, normal_cursor_seq INTEGER NOT NULL DEFAULT 0);
CREATE TABLE stage_nudges (
  agent_id TEXT NOT NULL, stage_id TEXT NOT NULL, turn_id TEXT NOT NULL, nudge_count INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (agent_id, stage_id, turn_id));
CREATE TABLE watcher_cursors (
  watcher_id TEXT PRIMARY KEY, trigger_spec_json TEXT NOT NULL,
  catchup_policy TEXT NOT NULL DEFAULT 'coalesce_one' CHECK (catchup_policy IN ('skip', 'coalesce_one', 'run_once')),
  generation INTEGER NOT NULL DEFAULT 1, last_fingerprint TEXT, next_run_ms INTEGER, consecutive_quiet INTEGER NOT NULL DEFAULT 0);
CREATE TABLE watcher_runs (
  run_id TEXT PRIMARY KEY, watcher_id TEXT NOT NULL, watcher_generation INTEGER NOT NULL, trigger_key TEXT NOT NULL, state TEXT NOT NULL,
  outcome TEXT, notification_idempotency_key TEXT, started_at TEXT NOT NULL, finished_at TEXT,
  UNIQUE (watcher_id, watcher_generation, trigger_key));
CREATE TABLE handoff_packets (
  packet_id TEXT PRIMARY KEY, thread_id TEXT NOT NULL, from_generation INTEGER NOT NULL, to_generation INTEGER NOT NULL,
  covered_from INTEGER NOT NULL, covered_to INTEGER NOT NULL, artifact_ref TEXT NOT NULL);

-- ===== Mesh peers, devices and signed reads =====
CREATE TABLE mesh_peer_pins (
  env_id TEXT PRIMARY KEY, ed25519_pub BLOB NOT NULL CHECK (length(ed25519_pub) = 32),
  noise_x25519_pub BLOB NOT NULL CHECK (length(noise_x25519_pub) = 32),
  sealing_x25519_pub BLOB NOT NULL CHECK (length(sealing_x25519_pub) = 32), rotation_record BLOB,
  rotation_seq INTEGER NOT NULL DEFAULT 0 CHECK (rotation_seq >= 0), linked_at INTEGER NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1)));
CREATE UNIQUE INDEX mesh_peer_pins_noise_idx ON mesh_peer_pins (noise_x25519_pub);

CREATE TABLE device_keys (
  device_id TEXT PRIMARY KEY CHECK (device_id NOT LIKE 'peer:%'), principal_id TEXT NOT NULL,
  ed25519_pub BLOB NOT NULL CHECK (length(ed25519_pub) = 32), x25519_pub BLOB NOT NULL CHECK (length(x25519_pub) = 32), cert BLOB NOT NULL,
  scopes_json TEXT NOT NULL, issued_at INTEGER NOT NULL, revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1)));
CREATE UNIQUE INDEX device_keys_x25519_idx ON device_keys (x25519_pub);

CREATE TABLE push_tokens (
  device_id TEXT NOT NULL PRIMARY KEY CHECK (typeof(device_id) = 'text' AND length(CAST(device_id AS BLOB)) BETWEEN 1 AND 256),
  platform TEXT NOT NULL CHECK (platform IN ('ios', 'android')),
  token_ciphertext_or_opaque TEXT NOT NULL
    CHECK (typeof(token_ciphertext_or_opaque) = 'text' AND length(CAST(token_ciphertext_or_opaque AS BLOB)) BETWEEN 1 AND 4096),
  endpoint TEXT NOT NULL DEFAULT '' CHECK (typeof(endpoint) = 'text' AND length(CAST(endpoint AS BLOB)) <= 2048),
  topic TEXT NOT NULL DEFAULT '' CHECK (typeof(topic) = 'text' AND length(CAST(topic AS BLOB)) <= 512),
  updated_at INTEGER NOT NULL CHECK (typeof(updated_at) = 'integer' AND updated_at >= 0),
  owner_principal TEXT NOT NULL CHECK (typeof(owner_principal) = 'text' AND length(CAST(owner_principal AS BLOB)) BETWEEN 1 AND 256));
CREATE INDEX push_tokens_owner_idx ON push_tokens (owner_principal, updated_at);

CREATE TABLE peer_snapshot_cache (
  peer_env_id TEXT NOT NULL, device_id TEXT NOT NULL, principal_id TEXT NOT NULL, interest_scope TEXT NOT NULL, kind TEXT NOT NULL,
  entity_id TEXT NOT NULL, stream_epoch TEXT NOT NULL, cursor INTEGER NOT NULL, cache_grant_expires_at INTEGER NOT NULL,
  grant_envelope_blob BLOB NOT NULL, grant_signature BLOB NOT NULL, body BLOB NOT NULL,
  PRIMARY KEY (peer_env_id, device_id, principal_id, interest_scope, kind, entity_id));
CREATE INDEX peer_snapshot_cache_device_idx ON peer_snapshot_cache (device_id);

CREATE TABLE read_nonce_seen (
  device_id TEXT NOT NULL, read_nonce BLOB NOT NULL, channel_binding_hash BLOB NOT NULL, interest_scope_digest BLOB NOT NULL,
  expires_at INTEGER NOT NULL, PRIMARY KEY (device_id, read_nonce));
CREATE INDEX read_nonce_seen_expires_idx ON read_nonce_seen (expires_at);

CREATE TABLE read_challenges (
  nonce BLOB PRIMARY KEY, device_id TEXT NOT NULL, destination_env_id TEXT NOT NULL, expires_at INTEGER NOT NULL);
CREATE INDEX read_challenges_expires_idx ON read_challenges (expires_at);
CREATE TABLE coord_revocations_seen (nonce TEXT PRIMARY KEY, operator_pub TEXT NOT NULL, issued_at_ms INTEGER NOT NULL);
CREATE TABLE peer_outbox (
  dest_env_id TEXT NOT NULL, message_id TEXT NOT NULL, payload BLOB NOT NULL, owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  dispatch_fence INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL, created_cursor INTEGER NOT NULL, PRIMARY KEY (dest_env_id, message_id));
CREATE TRIGGER peer_outbox_payload_immutable BEFORE UPDATE OF payload, owner_epoch, dispatch_fence ON peer_outbox
BEGIN SELECT RAISE(ABORT, 'peer outbox payload is immutable'); END;

-- ===== Remote dispatch =====
CREATE TABLE remote_dispatches (
  dispatch_id TEXT PRIMARY KEY, mission_id TEXT NOT NULL, lane_id TEXT NOT NULL, agent_id TEXT NOT NULL, peer_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1), dispatch_fence INTEGER NOT NULL, base_sha TEXT NOT NULL,
  dispatched_sha TEXT NOT NULL, result_head_sha TEXT, lease_expires_at INTEGER NOT NULL, state TEXT NOT NULL,
  promotion_state TEXT NOT NULL DEFAULT 'none' CHECK (promotion_state IN ('none', 'reserved', 'committed', 'rolled_back')),
  cancel_requested INTEGER NOT NULL DEFAULT 0 CHECK (cancel_requested IN (0, 1)), staging_ref TEXT, target_ref TEXT, expected_old_sha TEXT,
  candidate_sha TEXT, updated_cursor INTEGER NOT NULL, repo_id TEXT, trust_profile TEXT, attempt_id TEXT, stale_since_ms INTEGER,
  promotion_cgroup_path TEXT, promotion_shim_pid INTEGER, promotion_start_identity TEXT, promotion_boot_id TEXT,
  promotion_proc_state TEXT CHECK (promotion_proc_state IS NULL OR promotion_proc_state IN ('spawning', 'gated', 'running', 'exited')),
  promotion_exited_at_ms INTEGER, worktree_path TEXT, include_untracked INTEGER NOT NULL DEFAULT 0 CHECK (include_untracked IN (0,1)),
  repo_common_dir TEXT, wip_removed_at_ms INTEGER, start_request BLOB, start_acked_at_ms INTEGER,
  cancel_origin TEXT CHECK (cancel_origin IS NULL OR cancel_origin IN ('user', 'start_refused', 'start_expired')), return_id TEXT,
  return_attempt_id TEXT, failure_reason TEXT, peer_exit_proven_at_ms INTEGER, operator_confirmed_at_ms INTEGER);
CREATE INDEX remote_dispatches_reserved_idx ON remote_dispatches (mission_id, lane_id) WHERE promotion_state = 'reserved';
CREATE INDEX remote_dispatches_lane_state_idx ON remote_dispatches (mission_id, lane_id, state);
CREATE INDEX remote_dispatches_lane_idx ON remote_dispatches (lane_id, state);
CREATE INDEX remote_dispatches_state_idx ON remote_dispatches (state);
CREATE INDEX remote_dispatches_wip_gc_idx ON remote_dispatches (state, dispatch_id) WHERE wip_removed_at_ms IS NULL
  AND state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer');
CREATE TRIGGER remote_dispatches_terminal_needs_evidence BEFORE UPDATE OF state ON remote_dispatches
  WHEN NEW.state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')
  AND OLD.state NOT IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer') AND NOT (NEW.start_request IS NULL
  OR NEW.return_id IS NOT NULL OR NEW.peer_exit_proven_at_ms IS NOT NULL
  OR (NEW.state = 'dispatch_orphaned_on_offline_peer' AND NEW.operator_confirmed_at_ms IS NOT NULL))
BEGIN SELECT RAISE(ABORT, 'terminal dispatch state needs durable evidence'); END;
CREATE TRIGGER remote_dispatches_return_identity_immutable BEFORE UPDATE OF return_id, return_attempt_id ON remote_dispatches
  WHEN OLD.return_id IS NOT NULL AND (NEW.return_id IS NOT OLD.return_id OR NEW.return_attempt_id IS NOT OLD.return_attempt_id)
BEGIN SELECT RAISE(ABORT, 'return identity is immutable'); END;
CREATE TRIGGER remote_dispatches_snapshot_immutable BEFORE UPDATE OF dispatched_sha, base_sha, start_request ON remote_dispatches
  WHEN (OLD.dispatched_sha <> '' AND NEW.dispatched_sha IS NOT OLD.dispatched_sha)
  OR (OLD.base_sha <> '' AND NEW.base_sha IS NOT OLD.base_sha)
  OR (OLD.start_request IS NOT NULL AND NEW.start_request IS NOT OLD.start_request)
BEGIN SELECT RAISE(ABORT, 'dispatch snapshot is immutable'); END;

CREATE TABLE remote_commands (
  command_id TEXT PRIMARY KEY, mission_id TEXT NOT NULL, lane_id TEXT NOT NULL, peer_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1), dispatch_fence INTEGER NOT NULL, lease_id TEXT NOT NULL,
  lease_fence INTEGER NOT NULL, state TEXT NOT NULL, updated_cursor INTEGER NOT NULL, sandbox_cgroup_path TEXT, sandbox_shim_pid INTEGER,
  sandbox_start_identity TEXT, sandbox_boot_id TEXT,
  sandbox_proc_state TEXT CHECK (sandbox_proc_state IS NULL OR sandbox_proc_state IN ('spawning', 'gated', 'running', 'exited')),
  sandbox_exited_at_ms INTEGER, exec_reserved_at_ms INTEGER, exit_code INTEGER, dispatch_id TEXT, slot_claim TEXT, exec_spec BLOB,
  request_sha256 BLOB);
CREATE INDEX remote_commands_dispatch_idx ON remote_commands (dispatch_id, state);
CREATE INDEX remote_commands_unproven_idx ON remote_commands (command_id) WHERE sandbox_cgroup_path IS NOT NULL
  AND sandbox_exited_at_ms IS NULL;

CREATE TABLE remote_command_logs (
  command_id TEXT NOT NULL, ordinal INTEGER NOT NULL, stream TEXT NOT NULL CHECK (stream IN ('stdout', 'stderr')), body BLOB NOT NULL,
  created_at_ms INTEGER NOT NULL, PRIMARY KEY (command_id, ordinal));

-- The peer's durable copy of each dispatch's fence tuple and outcome; `return_upload` is stored before the first send, so a restart resends it.
CREATE TABLE dispatch_worktrees (
  dispatch_id TEXT PRIMARY KEY, repo_id TEXT NOT NULL, trust_profile TEXT NOT NULL, slot_id TEXT NOT NULL, origin_env_id TEXT NOT NULL,
  lease_expires_at INTEGER NOT NULL, state TEXT NOT NULL, last_contact_ms INTEGER NOT NULL, sandbox_cgroup_path TEXT,
  sandbox_shim_pid INTEGER, sandbox_start_identity TEXT, sandbox_boot_id TEXT,
  sandbox_proc_state TEXT CHECK (sandbox_proc_state IS NULL OR sandbox_proc_state IN ('spawning', 'gated', 'running', 'exited')),
  sandbox_exited_at_ms INTEGER, owner_epoch INTEGER NOT NULL DEFAULT 1 CHECK (owner_epoch >= 1),
  dispatch_fence INTEGER NOT NULL DEFAULT 0 CHECK (dispatch_fence >= 0), lane_id TEXT, attempt_id TEXT, tip_sha TEXT, exit_code INTEGER,
  return_upload BLOB, slot_released_at_ms INTEGER, failure_detail TEXT CHECK (failure_detail IS NULL OR length(failure_detail) <= 4096));
CREATE INDEX dispatch_worktrees_state_idx ON dispatch_worktrees (state);
CREATE INDEX dispatch_worktrees_slot_held_idx ON dispatch_worktrees (dispatch_id) WHERE slot_released_at_ms IS NULL AND slot_id <> '';
-- A stale origin message must never roll the peer's fence or epoch back.
CREATE TRIGGER dispatch_worktrees_fence_monotonic BEFORE UPDATE OF owner_epoch, dispatch_fence ON dispatch_worktrees
  WHEN NEW.owner_epoch < OLD.owner_epoch OR NEW.dispatch_fence < OLD.dispatch_fence
BEGIN SELECT RAISE(ABORT, 'dispatch fence and epoch never decrease'); END;

-- `pin_ed25519` is the origin pin key a peer receive verified under, written by the `staged` transition.
CREATE TABLE quarantine_attempts (
  dispatch_id TEXT NOT NULL, attempt_id TEXT NOT NULL, direction TEXT NOT NULL CHECK (direction IN ('peer_receive', 'origin_return')),
  state TEXT NOT NULL CHECK (state IN ('receiving', 'verified', 'imported_unreferenced', 'staged', 'failed')), tip_sha TEXT,
  published_at INTEGER, origin_env_id TEXT, repo_id TEXT, owner_epoch INTEGER, dispatch_fence INTEGER, ref_name TEXT, pack_names TEXT,
  staged_at_ms INTEGER, pinned_at_ms INTEGER, gc_due_at_ms INTEGER, gc_claimed_at_ms INTEGER, gc_done_at_ms INTEGER,
  pin_ed25519 BLOB CHECK (pin_ed25519 IS NULL OR length(pin_ed25519) = 32), PRIMARY KEY (dispatch_id, attempt_id));
CREATE INDEX quarantine_attempts_state_idx ON quarantine_attempts (state);
CREATE INDEX quarantine_attempts_gc_idx ON quarantine_attempts (state, gc_due_at_ms) WHERE direction = 'peer_receive' AND state = 'staged'
  AND pinned_at_ms IS NULL AND gc_done_at_ms IS NULL;
CREATE TRIGGER quarantine_attempts_binding_immutable BEFORE UPDATE OF origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name, pack_names, pin_ed25519 ON quarantine_attempts
  WHEN OLD.origin_env_id IS NOT NULL AND (NEW.origin_env_id IS NOT OLD.origin_env_id OR NEW.repo_id IS NOT OLD.repo_id
  OR NEW.owner_epoch IS NOT OLD.owner_epoch OR NEW.dispatch_fence IS NOT OLD.dispatch_fence OR NEW.ref_name IS NOT OLD.ref_name
  OR (OLD.pack_names IS NOT NULL AND NEW.pack_names IS NOT OLD.pack_names)
  OR (OLD.pin_ed25519 IS NOT NULL AND NEW.pin_ed25519 IS NOT OLD.pin_ed25519))
BEGIN SELECT RAISE(ABORT, 'attempt binding is immutable'); END;

CREATE TABLE dispatch_credentials (
  dispatch_id TEXT NOT NULL, credential_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('proxy', 'lease', 'provider')),
  expires_at_ms INTEGER NOT NULL, proxy_revoked_at_ms INTEGER, upstream_revoked_at_ms INTEGER, PRIMARY KEY (dispatch_id, credential_id));
CREATE TABLE dispatch_tombstones (
  dispatch_id TEXT PRIMARY KEY, origin_env_id TEXT NOT NULL, dispatch_fence INTEGER NOT NULL, reason TEXT NOT NULL,
  tombstoned_at_ms INTEGER NOT NULL);

-- ===== Shared credentials =====
-- `token_revision` rises whenever the owner's upstream token changes; `activated_transfer_id` survives re-auth, so a redelivered proof is acked, not reapplied.
CREATE TABLE credential_accounts (
  account_key TEXT PRIMARY KEY, owner_env_id TEXT NOT NULL, owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  state TEXT NOT NULL DEFAULT 'active' CHECK (state IN ('active', 'draining', 'purged', 'awaiting_reauth', 'disconnected')),
  transfer_id TEXT, successor_env_id TEXT, refresh_in_progress INTEGER NOT NULL DEFAULT 0 CHECK (refresh_in_progress IN (0, 1)),
  old_token_digest BLOB, purge_proof BLOB, updated_at_ms INTEGER NOT NULL,
  kind TEXT NOT NULL DEFAULT 'oauth_lease' CHECK (kind IN ('static', 'oauth_lease')),
  token_revision INTEGER NOT NULL DEFAULT 0 CHECK (token_revision >= 0), activation_acked_at_ms INTEGER, activated_transfer_id TEXT,
  CHECK (successor_env_id IS NULL OR transfer_id IS NOT NULL), CHECK ((state IN ('draining', 'purged')) = (successor_env_id IS NOT NULL)));
CREATE TRIGGER credential_accounts_kind_immutable BEFORE UPDATE OF kind ON credential_accounts WHEN OLD.kind IS NOT NEW.kind
BEGIN SELECT RAISE(ABORT, 'credential account kind is immutable'); END;

CREATE TABLE credential_grants (
  account_key TEXT NOT NULL, peer_env_id TEXT NOT NULL, kind TEXT NOT NULL CHECK (kind IN ('static', 'oauth_lease')),
  sharing_state TEXT NOT NULL DEFAULT 'active' CHECK (sharing_state IN ('active', 'draining', 'purged')), owner_env_id TEXT NOT NULL,
  owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1), grant_generation INTEGER NOT NULL, token_generation INTEGER NOT NULL DEFAULT 0,
  revoked INTEGER NOT NULL DEFAULT 0 CHECK (revoked IN (0, 1)), lease_expires_at_ms INTEGER, PRIMARY KEY (account_key, peer_env_id));

-- Every bearer the owner issued, live until it expires upstream even when revoked or superseded.
CREATE TABLE credential_issuances (
  account_key TEXT NOT NULL, peer_env_id TEXT NOT NULL, owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  grant_generation INTEGER NOT NULL, token_generation INTEGER NOT NULL, token_revision INTEGER NOT NULL, expires_at_ms INTEGER NOT NULL,
  revoked_at_ms INTEGER, superseded_at_ms INTEGER, PRIMARY KEY (account_key, peer_env_id, owner_epoch, grant_generation, token_generation));
CREATE INDEX credential_issuances_peer_expiry_idx ON credential_issuances (peer_env_id, expires_at_ms);

CREATE TABLE credential_revocations (
  account_key TEXT NOT NULL, peer_env_id TEXT NOT NULL, owner_epoch INTEGER NOT NULL CHECK (owner_epoch >= 1),
  grant_generation INTEGER NOT NULL, revoked_at_ms INTEGER NOT NULL, PRIMARY KEY (account_key, peer_env_id, owner_epoch, grant_generation));

-- ===== Telemetry =====
CREATE TABLE usage_calls (
  event_id TEXT PRIMARY KEY, mission_id TEXT NOT NULL, agent_id TEXT NOT NULL, parent_agent_id TEXT, plan_node_id TEXT,
  role_key TEXT NOT NULL, is_coordinator INTEGER NOT NULL CHECK (is_coordinator IN (0, 1)), account_key TEXT NOT NULL,
  harness_key TEXT NOT NULL, model_key TEXT NOT NULL, call_ordinal INTEGER NOT NULL, uncached_in_tokens INTEGER NOT NULL,
  cached_read_tokens INTEGER NOT NULL, cache_write_5m_tokens INTEGER NOT NULL DEFAULT 0, cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL, reasoning_tokens INTEGER NOT NULL DEFAULT 0, context_window_tokens INTEGER NOT NULL,
  long_ctx_tier_hit INTEGER NOT NULL DEFAULT 0 CHECK (long_ctx_tier_hit IN (0, 1)),
  compaction_occurred INTEGER NOT NULL DEFAULT 0 CHECK (compaction_occurred IN (0, 1)), pre_compact_tokens INTEGER, cost_micros INTEGER,
  root_model_cost_micros INTEGER, occurred_at TEXT NOT NULL);
CREATE INDEX usage_calls_mission_idx ON usage_calls (mission_id, occurred_at);
CREATE INDEX usage_calls_agent_idx ON usage_calls (agent_id, call_ordinal);
CREATE INDEX usage_calls_node_idx ON usage_calls (plan_node_id) WHERE plan_node_id IS NOT NULL;

CREATE TABLE review_telemetry (
  review_id TEXT PRIMARY KEY, mission_id TEXT NOT NULL, plan_id TEXT, plan_node_id TEXT,
  review_kind TEXT NOT NULL CHECK (review_kind IN ('spec_initial', 'spec_delta', 'code_initial', 'code_rereview')), review_slot_id TEXT,
  slot_use_ordinal INTEGER NOT NULL DEFAULT 1, reviewer_agent_id TEXT NOT NULL,
  verdict TEXT NOT NULL CHECK (verdict IN ('approve', 'request_changes', 'reject')), blocking_count INTEGER NOT NULL DEFAULT 0,
  followup_count INTEGER NOT NULL DEFAULT 0, changed_files_count INTEGER, review_input_tokens INTEGER NOT NULL, review_cost_micros INTEGER,
  baseline_review_id TEXT, fix_round_cost_micros INTEGER, occurred_at TEXT NOT NULL);
CREATE INDEX review_telemetry_mission_idx ON review_telemetry (mission_id, review_kind, occurred_at);

CREATE TABLE guardrail_events (
  event_id TEXT NOT NULL PRIMARY KEY CONSTRAINT guardrail_events_event_id
    CHECK (typeof(event_id) = 'text' AND length(CAST(event_id AS BLOB)) >= 1),
  mission_id TEXT NOT NULL,
  kind TEXT NOT NULL CONSTRAINT guardrail_events_kind CHECK (kind IN ('file_lock_conflict_prevented', 'exclusive_resource_queued',
    'stale_sha_blocked', 'untriaged_finding_blocked', 'executed_model_mismatch')),
  plan_node_id TEXT, detail TEXT, occurred_at TEXT NOT NULL);
CREATE INDEX guardrail_events_mission_idx ON guardrail_events (mission_id, kind);

CREATE TABLE scope_ledgers (
  mission_id TEXT NOT NULL, agent_id TEXT NOT NULL, plan_node_id TEXT, revision INTEGER NOT NULL, body BLOB NOT NULL,
  updated_at TEXT NOT NULL, PRIMARY KEY (mission_id, agent_id));
CREATE INDEX scope_ledgers_node_idx ON scope_ledgers (plan_node_id) WHERE plan_node_id IS NOT NULL;

-- ===== Projects, docs and pull requests =====
CREATE TABLE project_settings (
  project_id TEXT PRIMARY KEY CHECK (typeof(project_id) = 'text' AND length(CAST(project_id AS BLOB)) > 0),
  icon_kind TEXT CHECK (icon_kind IS NULL OR icon_kind IN ('lucide', 'emoji', 'monogram')),
  icon_value TEXT CHECK (icon_value IS NULL OR (typeof(icon_value) = 'text' AND length(CAST(icon_value AS BLOB)) BETWEEN 1 AND 64)),
  icon_color TEXT CHECK (icon_color IS NULL OR icon_color IN ('gray', 'red', 'orange', 'amber', 'yellow', 'lime', 'green', 'emerald',
    'teal', 'cyan', 'sky', 'blue', 'indigo', 'violet', 'purple', 'fuchsia', 'pink', 'rose')),
  favicon_path TEXT NOT NULL DEFAULT ''
    CHECK (typeof(favicon_path) = 'text' AND length(CAST(favicon_path AS BLOB)) <= 256 AND instr(favicon_path, char(0)) = 0),
  archived INTEGER NOT NULL DEFAULT 0 CHECK (typeof(archived) = 'integer' AND archived IN (0, 1)),
  updated_at TEXT NOT NULL CHECK (typeof(updated_at) = 'text' AND length(CAST(updated_at AS BLOB)) > 0),
  CHECK ((icon_kind IS NULL AND icon_value IS NULL AND icon_color IS NULL)
    OR (icon_kind IS NOT NULL AND icon_value IS NOT NULL AND icon_color IS NOT NULL)));

CREATE TABLE project_tracked_folders (
  project_id TEXT NOT NULL CHECK (typeof(project_id) = 'text' AND length(CAST(project_id AS BLOB)) > 0),
  ordinal INTEGER NOT NULL CHECK (typeof(ordinal) = 'integer' AND ordinal >= 0 AND ordinal < 128),
  folder_path TEXT NOT NULL
    CHECK (typeof(folder_path) = 'text' AND length(CAST(folder_path AS BLOB)) BETWEEN 1 AND 1024 AND instr(folder_path, char(0)) = 0),
  folder_name TEXT NOT NULL CHECK (typeof(folder_name) = 'text' AND length(CAST(folder_name AS BLOB)) BETWEEN 1 AND 128),
  PRIMARY KEY (project_id, ordinal), UNIQUE (project_id, folder_path));
CREATE INDEX project_tracked_folders_project_ordinal_idx ON project_tracked_folders (project_id, ordinal);

-- The CHECK mirrors `akort_proto::is_repo_root_path`.
CREATE TABLE project_repo_bindings (
  project_id TEXT PRIMARY KEY,
  repo_root TEXT NOT NULL CHECK (length(CAST(repo_root AS BLOB)) BETWEEN 1 AND 4096 AND instr(CAST(repo_root AS BLOB), x'00') = 0
    AND ((substr(repo_root, 1, 1) = '/' AND substr(repo_root, 1, 4) NOT IN ('//?/', '//./')) OR (length(repo_root) >= 3
    AND substr(repo_root, 1, 1) GLOB '[A-Za-z]' AND substr(repo_root, 2, 1) = ':' AND substr(repo_root, 3, 1) IN ('/', '\')))),
  updated_at TEXT NOT NULL);

CREATE TABLE project_docs (
  doc_id TEXT PRIMARY KEY, project_id TEXT NOT NULL, rel_path TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('overview', 'domain', 'invariant', 'decision', 'runbook', 'external')), title TEXT NOT NULL,
  summary TEXT NOT NULL, tags_json TEXT NOT NULL DEFAULT '[]', content_sha256 TEXT NOT NULL, token_estimate INTEGER NOT NULL,
  last_verified_commit TEXT, stale INTEGER NOT NULL DEFAULT 0 CHECK (stale IN (0,1)), stale_files_json TEXT NOT NULL DEFAULT '[]',
  revision INTEGER NOT NULL, UNIQUE (project_id, rel_path));

CREATE TABLE project_doc_sections (
  doc_id TEXT NOT NULL, section_slug TEXT NOT NULL, ordinal INTEGER NOT NULL, heading TEXT NOT NULL,
  level INTEGER NOT NULL CHECK (level IN (1,2,3)), byte_start INTEGER NOT NULL, byte_len INTEGER NOT NULL, token_estimate INTEGER NOT NULL,
  PRIMARY KEY (doc_id, section_slug));

CREATE TABLE project_doc_paths (doc_id TEXT NOT NULL, path_prefix TEXT NOT NULL, PRIMARY KEY (doc_id, path_prefix));
CREATE INDEX project_doc_paths_prefix_idx ON project_doc_paths (path_prefix);
CREATE TABLE project_doc_bodies (doc_id TEXT PRIMARY KEY, body BLOB NOT NULL);
CREATE VIRTUAL TABLE project_docs_fts USING fts5(doc_id UNINDEXED, section_slug UNINDEXED, heading, body,
  tokenize = 'unicode61 remove_diacritics 2');
CREATE TABLE custom_role_bases (role_key TEXT PRIMARY KEY, base_role TEXT NOT NULL, updated_at TEXT NOT NULL);

-- Projection for PrService.ListChanges -> v1::ChangedFile.
CREATE TABLE pr_changes (
  file_id TEXT NOT NULL PRIMARY KEY CHECK (typeof(file_id) = 'text' AND length(CAST(file_id AS BLOB)) BETWEEN 1 AND 256),
  pr_id TEXT NOT NULL CHECK (typeof(pr_id) = 'text' AND length(CAST(pr_id AS BLOB)) BETWEEN 1 AND 256),
  path TEXT NOT NULL CHECK (typeof(path) = 'text' AND length(CAST(path AS BLOB)) BETWEEN 1 AND 4096),
  old_path TEXT CHECK (old_path IS NULL OR (typeof(old_path) = 'text' AND length(CAST(old_path AS BLOB)) BETWEEN 1 AND 4096)),
  change_kind TEXT NOT NULL CHECK (change_kind IN ('added', 'modified', 'deleted', 'renamed')),
  additions INTEGER NOT NULL DEFAULT 0 CHECK (typeof(additions) = 'integer' AND additions >= 0),
  deletions INTEGER NOT NULL DEFAULT 0 CHECK (typeof(deletions) = 'integer' AND deletions >= 0),
  hunk_count INTEGER NOT NULL DEFAULT 0 CHECK (typeof(hunk_count) = 'integer' AND hunk_count >= 0),
  revision INTEGER NOT NULL DEFAULT 1 CHECK (typeof(revision) = 'integer' AND revision >= 1),
  updated_at_ms INTEGER NOT NULL CHECK (typeof(updated_at_ms) = 'integer' AND updated_at_ms >= 0), UNIQUE (file_id, pr_id));
CREATE INDEX pr_changes_pr_path_idx ON pr_changes (pr_id, path, file_id);

-- Projection for PrService.ListHunks -> v1::Hunk.
CREATE TABLE pr_hunks (
  hunk_id TEXT NOT NULL PRIMARY KEY CHECK (typeof(hunk_id) = 'text' AND length(CAST(hunk_id AS BLOB)) BETWEEN 1 AND 256),
  file_id TEXT NOT NULL CHECK (typeof(file_id) = 'text' AND length(CAST(file_id AS BLOB)) BETWEEN 1 AND 256),
  pr_id TEXT NOT NULL CHECK (typeof(pr_id) = 'text' AND length(CAST(pr_id AS BLOB)) BETWEEN 1 AND 256),
  ordinal INTEGER NOT NULL CHECK (typeof(ordinal) = 'integer' AND ordinal >= 0),
  old_start INTEGER NOT NULL CHECK (typeof(old_start) = 'integer' AND old_start >= 0),
  old_lines INTEGER NOT NULL CHECK (typeof(old_lines) = 'integer' AND old_lines >= 0),
  new_start INTEGER NOT NULL CHECK (typeof(new_start) = 'integer' AND new_start >= 0),
  new_lines INTEGER NOT NULL CHECK (typeof(new_lines) = 'integer' AND new_lines >= 0),
  body_ref_kind TEXT NOT NULL DEFAULT '' CHECK (typeof(body_ref_kind) = 'text' AND length(CAST(body_ref_kind AS BLOB)) <= 128),
  body_ref_id TEXT NOT NULL DEFAULT '' CHECK (typeof(body_ref_id) = 'text' AND length(CAST(body_ref_id AS BLOB)) <= 256),
  revision INTEGER NOT NULL DEFAULT 1 CHECK (typeof(revision) = 'integer' AND revision >= 1),
  updated_at_ms INTEGER NOT NULL CHECK (typeof(updated_at_ms) = 'integer' AND updated_at_ms >= 0),
  FOREIGN KEY (file_id, pr_id) REFERENCES pr_changes(file_id, pr_id) ON DELETE CASCADE,
  CONSTRAINT pr_hunks_body_ref_pair CHECK ((body_ref_kind = '') = (body_ref_id = '')));
CREATE UNIQUE INDEX pr_hunks_file_ordinal_idx ON pr_hunks (file_id, ordinal);
CREATE INDEX pr_hunks_pr_idx ON pr_hunks (pr_id, file_id, ordinal);

-- ===== Read grants, accounts and model approvals =====
-- Owner-issued, read-only grants checked against the canonical target thread id.
CREATE TABLE thread_read_grants (
  grant_id TEXT NOT NULL PRIMARY KEY, grantor_principal TEXT NOT NULL,
  grantee_kind TEXT NOT NULL CONSTRAINT thread_read_grants_grantee_kind CHECK (grantee_kind IN ('principal', 'agent')),
  grantee_id TEXT NOT NULL, target_thread_id TEXT NOT NULL, target_mission_id TEXT NOT NULL, created_at_ms INTEGER NOT NULL,
  revoked_at_ms INTEGER, revoked_by TEXT, CONSTRAINT thread_read_grants_revoker CHECK ((revoked_at_ms IS NULL) = (revoked_by IS NULL))) WITHOUT ROWID;
CREATE UNIQUE INDEX thread_read_grants_active_idx ON thread_read_grants (grantee_kind, grantee_id, target_thread_id)
  WHERE revoked_at_ms IS NULL;
CREATE TRIGGER thread_read_grants_insert_active BEFORE INSERT ON thread_read_grants WHEN NEW.revoked_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a read grant starts active'); END;
CREATE TRIGGER thread_read_grants_binding_immutable BEFORE UPDATE ON thread_read_grants WHEN NEW.grant_id IS NOT OLD.grant_id
  OR NEW.grantor_principal IS NOT OLD.grantor_principal OR NEW.grantee_kind IS NOT OLD.grantee_kind OR NEW.grantee_id IS NOT OLD.grantee_id
  OR NEW.target_thread_id IS NOT OLD.target_thread_id OR NEW.target_mission_id IS NOT OLD.target_mission_id
  OR NEW.created_at_ms IS NOT OLD.created_at_ms OR OLD.revoked_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a read grant is immutable once issued and revocation is final'); END;
CREATE TRIGGER thread_read_grants_never_replaced BEFORE INSERT ON thread_read_grants WHEN EXISTS (SELECT 1 FROM thread_read_grants
  WHERE grant_id = NEW.grant_id OR (revoked_at_ms IS NULL AND grantee_kind = NEW.grantee_kind AND grantee_id = NEW.grantee_id
  AND target_thread_id = NEW.target_thread_id)) BEGIN SELECT RAISE(ABORT, 'thread_read_grants rows are never replaced'); END;
CREATE TRIGGER thread_read_grants_text_keys BEFORE INSERT ON thread_read_grants WHEN NEW.grant_id IS NOT NULL
  AND (typeof(NEW.grant_id) <> 'text' OR length(CAST(NEW.grant_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'thread_read_grants keys are non-empty text'); END;

-- One pool per provider; secrets stay in the keychain or vault, and one enabled row per provider account is its sole refresh owner.
CREATE TABLE account_sources (
  account_id TEXT NOT NULL PRIMARY KEY,
  provider TEXT NOT NULL CONSTRAINT account_sources_provider CHECK (provider IN ('claude', 'codex', 'antigravity', 'opencode', 'local_v1')),
  provider_account_id TEXT NOT NULL CONSTRAINT account_sources_provider_account_id
    CHECK (length(CAST(provider_account_id AS BLOB)) BETWEEN 1 AND 256),
  source_kind TEXT NOT NULL CONSTRAINT account_sources_source_kind CHECK (source_kind IN ('local', 'cliproxy', 'custom')),
  priority INTEGER NOT NULL CHECK (priority >= 0), enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
  refresh_owner TEXT NOT NULL CONSTRAINT account_sources_refresh_owner CHECK (refresh_owner IN ('local_harness', 'cliproxy', 'none')),
  home_path TEXT CONSTRAINT account_sources_home_path
    CHECK (home_path IS NULL OR (length(CAST(home_path AS BLOB)) BETWEEN 1 AND 4096 AND instr(CAST(home_path AS BLOB), x'00') = 0)),
  base_url TEXT CONSTRAINT account_sources_base_url CHECK (base_url IS NULL OR ((base_url GLOB 'https://?*' OR base_url GLOB 'http://?*')
    AND base_url NOT GLOB '*[@?#]*' AND length(CAST(base_url AS BLOB)) <= 2048)),
  secret_ref TEXT CONSTRAINT account_sources_secret_ref CHECK (secret_ref IS NULL
    OR (length(CAST(secret_ref AS BLOB)) <= 512 AND (secret_ref GLOB 'keychain:?*' OR secret_ref GLOB 'vault:?*'))),
  generation INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1), created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL,
  home_dev INTEGER, home_ino INTEGER,
  home_chain_pins TEXT CONSTRAINT account_sources_home_chain_pins CHECK (home_chain_pins IS NULL OR (typeof(home_chain_pins) = 'text'
    AND json_valid(home_chain_pins) AND json_type(home_chain_pins) = 'array' AND length(CAST(home_chain_pins AS BLOB)) <= 4096)),
  label TEXT NOT NULL DEFAULT '' CHECK (typeof(label) = 'text' AND length(CAST(label AS BLOB)) <= 256),
  client_secret_ref TEXT CONSTRAINT account_sources_client_secret_ref CHECK (client_secret_ref IS NULL OR
    (length(CAST(client_secret_ref AS BLOB)) <= 512 AND (client_secret_ref GLOB 'keychain:?*' OR client_secret_ref GLOB 'vault:?*'))),
  credential_epoch INTEGER NOT NULL DEFAULT 1 CHECK (typeof(credential_epoch) = 'integer' AND credential_epoch >= 1), rejected_epoch INTEGER,
  CONSTRAINT account_sources_local_owner CHECK ((source_kind = 'local') = (refresh_owner = 'local_harness')),
  CONSTRAINT account_sources_proxy_owner CHECK ((source_kind = 'cliproxy') = (refresh_owner = 'cliproxy')),
  CONSTRAINT account_sources_local_home CHECK ((source_kind = 'local') = (home_path IS NOT NULL)),
  CONSTRAINT account_sources_remote_url CHECK ((source_kind = 'local') = (base_url IS NULL)),
  CONSTRAINT account_sources_proxy_secret CHECK (source_kind <> 'cliproxy' OR secret_ref IS NOT NULL)) WITHOUT ROWID;
CREATE UNIQUE INDEX account_sources_one_refresh_owner_idx ON account_sources (provider, provider_account_id) WHERE enabled = 1;
CREATE INDEX account_sources_pool_idx ON account_sources (provider, priority) WHERE enabled = 1;
-- `plain`: a DNS/IPv4 host (one absolute root dot allowed)[:port] or RFC 4291 [ipv6][:port], port 1..=65535 without leading zeros.
CREATE VIEW account_sources_base_url_authority AS
SELECT account_id, clean AND CASE WHEN bracketed
        THEN host <> '' AND instr(host, ':') > 0 AND host NOT GLOB '*[^0-9A-Fa-f:]*' AND (after = '' OR after GLOB ':*')
             AND host <> ':' AND host NOT GLOB '*:::*' AND host NOT GLOB '*::*::*'
             AND host NOT GLOB ':[^:]*' AND host NOT GLOB '*[^:]:'
             AND host NOT GLOB '*[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]*'
             AND CASE WHEN host = '::' THEN 1
                      WHEN host GLOB '::*' OR host GLOB '*::' THEN colons - 1 <= 7
                      WHEN host GLOB '*::*' THEN colons <= 7
                      ELSE colons = 7 END
        ELSE dns <> '' AND length(dns) <= 253 AND dns NOT GLOB '*[^A-Za-z0-9.-]*'
             AND dns NOT GLOB '.*' AND dns NOT GLOB '*.' AND dns NOT GLOB '*..*'
             AND dns NOT GLOB '-*' AND dns NOT GLOB '*-' AND dns NOT GLOB '*.-*' AND dns NOT GLOB '*-.*'
             AND dns NOT GLOB ('*' || replace(hex(zeroblob(64)), '00', '[A-Za-z0-9-]') || '*') END
  AND (port IS NULL OR (length(port) BETWEEN 1 AND 5 AND port NOT GLOB '*[^0-9]*'
                        AND port NOT GLOB '0*' AND CAST(port AS INTEGER) <= 65535)) AS plain
FROM (
 SELECT *, length(host) - length(replace(host, ':', '')) AS colons,
   CASE WHEN host GLOB '*.' THEN substr(host, 1, length(host) - 1) ELSE host END AS dns
 FROM (
  SELECT account_id, clean, bracketed,
    CASE WHEN bracketed THEN substr(auth, 2, max(close - 2, 0))
         WHEN colon > 0 THEN substr(auth, 1, colon - 1) ELSE auth END AS host,
    CASE WHEN bracketed AND close > 0 THEN substr(auth, close + 1) ELSE '' END AS after,
    CASE WHEN bracketed THEN (CASE WHEN close > 0 AND substr(auth, close + 1, 1) = ':'
                                   THEN substr(auth, close + 2) END)
         WHEN colon > 0 THEN substr(auth, colon + 1) END AS port
  FROM (
    SELECT account_id, clean, auth, substr(auth, 1, 1) = '[' AS bracketed,
           instr(auth, ']') AS close, instr(auth, ':') AS colon
    FROM (
      SELECT account_id,
        instr(CAST(base_url AS BLOB), x'00') = 0
          AND base_url NOT GLOB ('*[' || char(1) || '-' || char(32) || char(127) || '-' || char(160)
                                 || char(5760) || char(8192) || '-' || char(8202) || char(8232) || char(8233)
                                 || char(8239) || char(8287) || char(12288) || ']*') AS clean,
        CASE WHEN instr(rest, '/') > 0 THEN substr(rest, 1, instr(rest, '/') - 1) ELSE rest END AS auth
      FROM (
        SELECT account_id, substr(base_url, CASE WHEN base_url GLOB 'https://*' THEN 9 ELSE 8 END) AS rest, base_url
        FROM account_sources WHERE base_url GLOB 'https://*' OR base_url GLOB 'http://*')))));
-- A recreated id would restart a generation an old approval holds.
CREATE TRIGGER account_sources_never_deleted BEFORE DELETE ON account_sources
BEGIN SELECT RAISE(ABORT, 'accounts are disabled, never deleted'); END;
CREATE TRIGGER account_sources_id_immutable BEFORE UPDATE OF account_id ON account_sources WHEN NEW.account_id IS NOT OLD.account_id
BEGIN SELECT RAISE(ABORT, 'an account id is immutable'); END;
CREATE TRIGGER account_sources_generation_monotonic BEFORE UPDATE OF generation ON account_sources WHEN NEW.generation < OLD.generation
BEGIN SELECT RAISE(ABORT, 'account generation never decreases'); END;
-- Approvals bind account_generation, so any change to what the account reaches must stale them.
CREATE TRIGGER account_sources_binding_change_bumps_generation BEFORE UPDATE ON account_sources WHEN NEW.generation <= OLD.generation
  AND (NEW.provider IS NOT OLD.provider OR NEW.provider_account_id IS NOT OLD.provider_account_id OR NEW.source_kind IS NOT OLD.source_kind
  OR NEW.refresh_owner IS NOT OLD.refresh_owner OR NEW.home_path IS NOT OLD.home_path OR NEW.base_url IS NOT OLD.base_url OR NEW.secret_ref
  IS NOT OLD.secret_ref OR NEW.client_secret_ref IS NOT OLD.client_secret_ref) BEGIN SELECT RAISE(ABORT, 'an account binding change must bump its generation'); END;
CREATE TRIGGER account_sources_never_replaced BEFORE INSERT ON account_sources WHEN EXISTS (SELECT 1 FROM account_sources
  WHERE account_id = NEW.account_id
  OR (NEW.enabled = 1 AND enabled = 1 AND provider = NEW.provider AND provider_account_id = NEW.provider_account_id))
BEGIN SELECT RAISE(ABORT, 'account_sources rows are never replaced'); END;
CREATE TRIGGER account_sources_enable_never_replaces BEFORE UPDATE OF enabled, provider, provider_account_id ON account_sources
  WHEN NEW.enabled = 1 AND EXISTS (SELECT 1 FROM account_sources WHERE account_id <> OLD.account_id AND enabled = 1
  AND provider = NEW.provider AND provider_account_id = NEW.provider_account_id)
BEGIN SELECT RAISE(ABORT, 'account_sources rows are never replaced'); END;
-- A pin is all three columns or none, and its chain ends at the home's own [dev, ino]; account_sources_home_chain_pins reports non-array text.
CREATE TRIGGER account_sources_home_pin_shape_insert BEFORE INSERT ON account_sources WHEN (NEW.home_dev IS NULL) <> (NEW.home_ino IS NULL)
  OR (NEW.home_dev IS NULL) <> (NEW.home_chain_pins IS NULL) OR (NEW.home_dev IS NOT NULL AND NOT (NEW.source_kind IS 'local'
  AND typeof(NEW.home_dev) = 'integer' AND typeof(NEW.home_ino) = 'integer' AND (typeof(NEW.home_chain_pins) <> 'text'
  OR NOT json_valid(NEW.home_chain_pins) OR json_type(NEW.home_chain_pins) <> 'array' OR (json_array_length(NEW.home_chain_pins) >= 1
  AND NOT EXISTS (SELECT 1 FROM json_each(NEW.home_chain_pins) WHERE type <> 'array' OR json_array_length(value) <> 2
  OR json_type(value, '$[0]') <> 'integer' OR json_type(value, '$[1]') <> 'integer')
  AND json_extract(NEW.home_chain_pins, '$[#-1][0]') = NEW.home_dev AND json_extract(NEW.home_chain_pins, '$[#-1][1]') = NEW.home_ino))))
BEGIN SELECT RAISE(ABORT, 'a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account'); END;
CREATE TRIGGER account_sources_home_pin_shape_update BEFORE UPDATE ON account_sources WHEN (NEW.home_dev IS NULL) <> (NEW.home_ino IS NULL)
  OR (NEW.home_dev IS NULL) <> (NEW.home_chain_pins IS NULL) OR (NEW.home_dev IS NOT NULL AND NOT (NEW.source_kind IS 'local'
  AND typeof(NEW.home_dev) = 'integer' AND typeof(NEW.home_ino) = 'integer' AND (typeof(NEW.home_chain_pins) <> 'text'
  OR NOT json_valid(NEW.home_chain_pins) OR json_type(NEW.home_chain_pins) <> 'array' OR (json_array_length(NEW.home_chain_pins) >= 1
  AND NOT EXISTS (SELECT 1 FROM json_each(NEW.home_chain_pins) WHERE type <> 'array' OR json_array_length(value) <> 2
  OR json_type(value, '$[0]') <> 'integer' OR json_type(value, '$[1]') <> 'integer')
  AND json_extract(NEW.home_chain_pins, '$[#-1][0]') = NEW.home_dev AND json_extract(NEW.home_chain_pins, '$[#-1][1]') = NEW.home_ino))))
BEGIN SELECT RAISE(ABORT, 'a home pin is a complete integer home_dev, home_ino and [[dev, ino], ...] chain ending at the home, on a local account'); END;
CREATE TRIGGER account_sources_home_pin_kept BEFORE UPDATE ON account_sources WHEN NEW.source_kind = 'local'
  AND ((OLD.home_dev IS NOT NULL AND NEW.home_dev IS NULL) OR (OLD.home_chain_pins IS NOT NULL AND NEW.home_chain_pins IS NULL))
BEGIN SELECT RAISE(ABORT, 'a pinned local account home is never unpinned'); END;
-- The first pin records what the account already reaches, so only a change to an existing pin bumps.
CREATE TRIGGER account_sources_home_repin_bumps_generation BEFORE UPDATE ON account_sources WHEN NEW.generation <= OLD.generation
  AND ((OLD.home_dev IS NOT NULL AND (NEW.home_dev IS NOT OLD.home_dev OR NEW.home_ino IS NOT OLD.home_ino))
  OR (OLD.home_chain_pins IS NOT NULL AND NEW.home_chain_pins IS NOT OLD.home_chain_pins))
BEGIN SELECT RAISE(ABORT, 'an account binding change must bump its generation'); END;
-- AFTER, so the account_sources_base_url CHECK reports scheme, userinfo, query and fragment first.
CREATE TRIGGER account_sources_base_url_plain_insert AFTER INSERT ON account_sources WHEN NEW.base_url IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'account_sources_base_url: the authority must be a plain host[:port] with no whitespace or control characters')
  FROM account_sources_base_url_authority WHERE account_id = NEW.account_id AND NOT plain; END;
CREATE TRIGGER account_sources_base_url_plain_update AFTER UPDATE OF base_url ON account_sources WHEN NEW.base_url IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'account_sources_base_url: the authority must be a plain host[:port] with no whitespace or control characters')
  FROM account_sources_base_url_authority WHERE account_id = NEW.account_id AND NOT plain; END;
CREATE TRIGGER account_sources_text_keys BEFORE INSERT ON account_sources WHEN NEW.account_id IS NOT NULL
  AND (typeof(NEW.account_id) <> 'text' OR length(CAST(NEW.account_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'account_sources keys are non-empty text'); END;
-- An epoch compares as an integer, so a REAL or text value never passes for a bump.
CREATE TRIGGER account_sources_generation_integer_insert BEFORE INSERT ON account_sources WHEN NEW.generation IS NOT NULL
  AND typeof(NEW.generation) <> 'integer' BEGIN SELECT RAISE(ABORT, 'account_sources generation must be an integer'); END;
CREATE TRIGGER account_sources_generation_integer_update BEFORE UPDATE OF generation ON account_sources WHEN NEW.generation IS NOT NULL
  AND typeof(NEW.generation) <> 'integer' BEGIN SELECT RAISE(ABORT, 'account_sources generation must be an integer'); END;

CREATE TABLE rotation_attempts (
  attempt_id TEXT NOT NULL PRIMARY KEY, agent_id TEXT NOT NULL, provider TEXT NOT NULL, from_account_id TEXT, to_account_id TEXT,
  reason TEXT NOT NULL CHECK (length(CAST(reason AS BLOB)) BETWEEN 1 AND 256),
  outcome TEXT NOT NULL CONSTRAINT rotation_attempts_outcome CHECK (outcome IN ('pending', 'switched', 'exhausted', 'failed')),
  started_at_ms INTEGER NOT NULL, finished_at_ms INTEGER,
  CONSTRAINT rotation_attempts_finished_at CHECK ((outcome = 'pending') = (finished_at_ms IS NULL))) WITHOUT ROWID;
CREATE INDEX rotation_attempts_agent_idx ON rotation_attempts (agent_id, started_at_ms);
CREATE TRIGGER rotation_attempts_insert_pending BEFORE INSERT ON rotation_attempts WHEN NEW.outcome <> 'pending'
BEGIN SELECT RAISE(ABORT, 'a rotation attempt starts pending'); END;
CREATE TRIGGER rotation_attempts_finish_final BEFORE UPDATE ON rotation_attempts WHEN OLD.outcome <> 'pending'
  OR NEW.attempt_id IS NOT OLD.attempt_id OR NEW.agent_id IS NOT OLD.agent_id OR NEW.provider IS NOT OLD.provider
  OR NEW.from_account_id IS NOT OLD.from_account_id OR (OLD.to_account_id IS NOT NULL AND NEW.to_account_id IS NOT OLD.to_account_id)
  OR NEW.reason IS NOT OLD.reason OR NEW.started_at_ms IS NOT OLD.started_at_ms
BEGIN SELECT RAISE(ABORT, 'a rotation attempt is immutable once finished'); END;
CREATE TRIGGER rotation_attempts_never_replaced BEFORE INSERT ON rotation_attempts
  WHEN EXISTS (SELECT 1 FROM rotation_attempts WHERE attempt_id = NEW.attempt_id)
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rows are never replaced'); END;
CREATE TRIGGER rotation_attempts_never_deleted BEFORE DELETE ON rotation_attempts
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rows are never deleted'); END;
CREATE TRIGGER rotation_attempts_text_keys BEFORE INSERT ON rotation_attempts
  WHEN (NEW.attempt_id IS NOT NULL AND (typeof(NEW.attempt_id) <> 'text' OR length(CAST(NEW.attempt_id AS BLOB)) = 0))
  OR (NEW.agent_id IS NOT NULL AND (typeof(NEW.agent_id) <> 'text' OR length(CAST(NEW.agent_id AS BLOB)) = 0))
  OR (NEW.provider IS NOT NULL AND (typeof(NEW.provider) <> 'text' OR length(CAST(NEW.provider AS BLOB)) = 0))
  OR (NEW.from_account_id IS NOT NULL AND (typeof(NEW.from_account_id) <> 'text' OR length(CAST(NEW.from_account_id AS BLOB)) = 0))
  OR (NEW.to_account_id IS NOT NULL AND (typeof(NEW.to_account_id) <> 'text' OR length(CAST(NEW.to_account_id AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'rotation_attempts keys are non-empty text'); END;
CREATE TRIGGER rotation_attempts_switch_target BEFORE UPDATE ON rotation_attempts
  WHEN (NEW.to_account_id IS NOT NULL AND (typeof(NEW.to_account_id) <> 'text' OR length(CAST(NEW.to_account_id AS BLOB)) = 0))
  OR (NEW.outcome = 'switched' AND NEW.to_account_id IS NULL)
BEGIN SELECT RAISE(ABORT, 'a switched rotation attempt names a non-empty target account'); END;

-- Per role/model owner-approval gate and quota floor.
CREATE TABLE model_approval_policies (
  role TEXT NOT NULL, model TEXT NOT NULL, require_owner_approval INTEGER NOT NULL CHECK (require_owner_approval IN (0,1)),
  min_remaining_quota_pct INTEGER CONSTRAINT model_approval_policies_quota_pct
    CHECK (min_remaining_quota_pct IS NULL OR min_remaining_quota_pct BETWEEN 0 AND 100),
  policy_revision INTEGER NOT NULL CHECK (policy_revision >= 1), updated_at_ms INTEGER NOT NULL, PRIMARY KEY (role, model)) WITHOUT ROWID;
CREATE TRIGGER model_approval_policies_never_deleted BEFORE DELETE ON model_approval_policies
BEGIN SELECT RAISE(ABORT, 'policies are relaxed by a revision bump, never deleted'); END;
CREATE TRIGGER model_approval_policies_change_bumps_revision BEFORE UPDATE ON model_approval_policies WHEN NEW.role IS NOT OLD.role
  OR NEW.model IS NOT OLD.model OR NEW.policy_revision < OLD.policy_revision OR (NEW.policy_revision = OLD.policy_revision
  AND (NEW.require_owner_approval IS NOT OLD.require_owner_approval OR NEW.min_remaining_quota_pct IS NOT OLD.min_remaining_quota_pct))
BEGIN SELECT RAISE(ABORT, 'a policy change must bump its revision'); END;
CREATE TRIGGER model_approval_policies_never_replaced BEFORE INSERT ON model_approval_policies
  WHEN EXISTS (SELECT 1 FROM model_approval_policies WHERE role = NEW.role AND model = NEW.model)
BEGIN SELECT RAISE(ABORT, 'model_approval_policies rows are never replaced'); END;
CREATE TRIGGER model_approval_policies_text_keys BEFORE INSERT ON model_approval_policies
  WHEN (NEW.role IS NOT NULL AND (typeof(NEW.role) <> 'text' OR length(CAST(NEW.role AS BLOB)) = 0))
  OR (NEW.model IS NOT NULL AND (typeof(NEW.model) <> 'text' OR length(CAST(NEW.model AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'model_approval_policies keys are non-empty text'); END;
CREATE TRIGGER model_approval_policies_revision_integer_insert BEFORE INSERT ON model_approval_policies WHEN NEW.policy_revision IS NOT NULL
  AND typeof(NEW.policy_revision) <> 'integer' BEGIN SELECT RAISE(ABORT, 'model_approval_policies policy_revision must be an integer'); END;
CREATE TRIGGER model_approval_policies_revision_integer_update BEFORE UPDATE OF policy_revision ON model_approval_policies
  WHEN NEW.policy_revision IS NOT NULL AND typeof(NEW.policy_revision) <> 'integer'
BEGIN SELECT RAISE(ABORT, 'model_approval_policies policy_revision must be an integer'); END;

-- An approval covers exactly one resolved spawn tuple and one requester; the owner picks a wider `scope` only when approving.
CREATE TABLE model_approval_bindings (
  approval_id TEXT NOT NULL PRIMARY KEY, role TEXT NOT NULL, route_spec TEXT NOT NULL, selected_model TEXT NOT NULL,
  reasoning_effort TEXT NOT NULL, account_id TEXT NOT NULL, account_generation INTEGER NOT NULL CHECK (account_generation >= 1),
  policy_revision INTEGER NOT NULL CHECK (policy_revision >= 1),
  state TEXT NOT NULL CONSTRAINT model_approval_bindings_state CHECK (state IN ('pending', 'approved', 'denied', 'used')),
  requested_at_ms INTEGER NOT NULL, decided_at_ms INTEGER, decided_by TEXT, used_at_ms INTEGER, requester_mission_id TEXT NOT NULL,
  requester_agent_id TEXT NOT NULL,
  scope TEXT NOT NULL DEFAULT 'once' CONSTRAINT model_approval_bindings_scope CHECK (scope IN ('once', 'mission', 'role')),
  CONSTRAINT model_approval_bindings_decided_at CHECK ((state = 'pending') = (decided_at_ms IS NULL)),
  CONSTRAINT model_approval_bindings_decided_by CHECK ((state = 'pending') = (decided_by IS NULL)),
  CONSTRAINT model_approval_bindings_used_at CHECK ((state = 'used') = (used_at_ms IS NOT NULL))) WITHOUT ROWID;
CREATE UNIQUE INDEX model_approval_bindings_live_idx ON model_approval_bindings (role, route_spec, selected_model, reasoning_effort,
  account_id, account_generation, policy_revision, requester_mission_id, requester_agent_id) WHERE state IN ('pending','approved')
  AND scope = 'once';
CREATE TRIGGER model_approval_bindings_insert_pending BEFORE INSERT ON model_approval_bindings WHEN NEW.state <> 'pending'
BEGIN SELECT RAISE(ABORT, 'an approval binding starts pending'); END;
CREATE TRIGGER model_approval_bindings_tuple_immutable BEFORE UPDATE ON model_approval_bindings WHEN NEW.approval_id IS NOT OLD.approval_id
  OR NEW.role IS NOT OLD.role OR NEW.route_spec IS NOT OLD.route_spec OR NEW.selected_model IS NOT OLD.selected_model
  OR NEW.reasoning_effort IS NOT OLD.reasoning_effort OR NEW.account_id IS NOT OLD.account_id
  OR NEW.account_generation IS NOT OLD.account_generation OR NEW.policy_revision IS NOT OLD.policy_revision
  OR NEW.requested_at_ms IS NOT OLD.requested_at_ms BEGIN SELECT RAISE(ABORT, 'an approval binding tuple is immutable'); END;
CREATE TRIGGER model_approval_bindings_transition BEFORE UPDATE OF state ON model_approval_bindings WHEN NEW.state IS NOT OLD.state
  AND NOT ((OLD.state = 'pending' AND NEW.state IN ('approved','denied')) OR (OLD.state = 'approved' AND NEW.state = 'used'))
BEGIN SELECT RAISE(ABORT, 'approval bindings move pending -> approved|denied -> used only'); END;
CREATE TRIGGER model_approval_bindings_never_replaced BEFORE INSERT ON model_approval_bindings WHEN EXISTS (SELECT 1
  FROM model_approval_bindings WHERE approval_id = NEW.approval_id OR (NEW.scope = 'once' AND scope = 'once'
  AND state IN ('pending','approved') AND role = NEW.role AND route_spec = NEW.route_spec AND selected_model = NEW.selected_model
  AND reasoning_effort = NEW.reasoning_effort AND account_id = NEW.account_id AND account_generation = NEW.account_generation
  AND policy_revision = NEW.policy_revision AND requester_mission_id = NEW.requester_mission_id
  AND requester_agent_id = NEW.requester_agent_id)) BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rows are never replaced'); END;
CREATE TRIGGER model_approval_bindings_requester_immutable BEFORE UPDATE ON model_approval_bindings
  WHEN NEW.requester_mission_id IS NOT OLD.requester_mission_id OR NEW.requester_agent_id IS NOT OLD.requester_agent_id
BEGIN SELECT RAISE(ABORT, 'an approval binding requester is immutable'); END;
CREATE TRIGGER model_approval_bindings_decision_final BEFORE UPDATE ON model_approval_bindings WHEN OLD.state <> 'pending'
  AND (NEW.decided_at_ms IS NOT OLD.decided_at_ms OR NEW.decided_by IS NOT OLD.decided_by OR NEW.scope IS NOT OLD.scope)
BEGIN SELECT RAISE(ABORT, 'an approval decision is final'); END;
CREATE TRIGGER model_approval_bindings_scope_on_approval BEFORE UPDATE OF scope ON model_approval_bindings WHEN NEW.scope IS NOT OLD.scope
  AND NOT (OLD.state = 'pending' AND NEW.state = 'approved')
BEGIN SELECT RAISE(ABORT, 'an approval binding scope changes only when it is approved'); END;
-- A state change out of denied/used is refused by model_approval_bindings_transition.
CREATE TRIGGER model_approval_bindings_terminal_final BEFORE UPDATE ON model_approval_bindings WHEN OLD.state IN ('denied','used')
  AND NEW.state IS OLD.state BEGIN SELECT RAISE(ABORT, 'a denied or used approval binding is immutable'); END;
CREATE TRIGGER model_approval_bindings_never_deleted BEFORE DELETE ON model_approval_bindings
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rows are never deleted'); END;
CREATE TRIGGER model_approval_bindings_text_keys BEFORE INSERT ON model_approval_bindings
  WHEN (NEW.approval_id IS NOT NULL AND (typeof(NEW.approval_id) <> 'text' OR length(CAST(NEW.approval_id AS BLOB)) = 0))
  OR (NEW.requester_mission_id IS NOT NULL
  AND (typeof(NEW.requester_mission_id) <> 'text' OR length(CAST(NEW.requester_mission_id AS BLOB)) = 0))
  OR (NEW.requester_agent_id IS NOT NULL AND (typeof(NEW.requester_agent_id) <> 'text' OR length(CAST(NEW.requester_agent_id AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings keys are non-empty text'); END;
-- Only valid wider scopes are named, so an unknown scope still reports model_approval_bindings_scope.
CREATE TRIGGER model_approval_bindings_insert_once BEFORE INSERT ON model_approval_bindings WHEN NEW.scope IN ('mission','role')
BEGIN SELECT RAISE(ABORT, 'an approval binding starts with once scope'); END;
CREATE TRIGGER model_approval_bindings_epochs_integer BEFORE INSERT ON model_approval_bindings
  WHEN (NEW.account_generation IS NOT NULL AND typeof(NEW.account_generation) <> 'integer')
  OR (NEW.policy_revision IS NOT NULL AND typeof(NEW.policy_revision) <> 'integer')
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings epochs are integers'); END;

-- A reusable owner grant for one exact resolved tuple, per mission or per role.
CREATE TABLE model_approval_grants (
  grant_id TEXT NOT NULL PRIMARY KEY, source_approval_id TEXT REFERENCES model_approval_bindings (approval_id),
  scope TEXT NOT NULL CONSTRAINT model_approval_grants_scope CHECK (scope IN ('mission', 'role')), mission_id TEXT, role TEXT NOT NULL,
  route_spec TEXT NOT NULL, selected_model TEXT NOT NULL, reasoning_effort TEXT NOT NULL, account_id TEXT NOT NULL,
  account_generation INTEGER NOT NULL CHECK (typeof(account_generation) = 'integer' AND account_generation >= 1),
  policy_revision INTEGER NOT NULL CHECK (typeof(policy_revision) = 'integer' AND policy_revision >= 1), granted_by TEXT NOT NULL,
  granted_at_ms INTEGER NOT NULL, revoked_at_ms INTEGER, revoked_by TEXT,
  CONSTRAINT model_approval_grants_mission CHECK ((scope = 'mission') = (mission_id IS NOT NULL)),
  CONSTRAINT model_approval_grants_mission_id
    CHECK (mission_id IS NULL OR (typeof(mission_id) = 'text' AND length(CAST(mission_id AS BLOB)) >= 1)),
  CONSTRAINT model_approval_grants_revoker CHECK ((revoked_at_ms IS NULL) = (revoked_by IS NULL)),
  CONSTRAINT model_approval_grants_text CHECK (typeof(grant_id) = 'text' AND length(CAST(grant_id AS BLOB)) >= 1
    AND length(CAST(role AS BLOB)) >= 1 AND length(CAST(route_spec AS BLOB)) >= 1 AND length(CAST(selected_model AS BLOB)) >= 1
    AND length(CAST(reasoning_effort AS BLOB)) >= 1 AND length(CAST(account_id AS BLOB)) >= 1 AND length(CAST(granted_by AS BLOB)) >= 1
    AND (revoked_by IS NULL OR length(CAST(revoked_by AS BLOB)) >= 1))) WITHOUT ROWID;
CREATE UNIQUE INDEX model_approval_grants_active_mission_idx ON model_approval_grants (mission_id, role, route_spec, selected_model,
  reasoning_effort, account_id, account_generation, policy_revision) WHERE revoked_at_ms IS NULL AND scope = 'mission';
CREATE UNIQUE INDEX model_approval_grants_active_role_idx ON model_approval_grants (role, route_spec, selected_model, reasoning_effort,
  account_id, account_generation, policy_revision) WHERE revoked_at_ms IS NULL AND scope = 'role';
CREATE TRIGGER model_approval_grants_insert_active BEFORE INSERT ON model_approval_grants WHEN NEW.revoked_at_ms IS NOT NULL
  OR NEW.revoked_by IS NOT NULL BEGIN SELECT RAISE(ABORT, 'a model approval grant starts active'); END;
CREATE TRIGGER model_approval_grants_immutable BEFORE UPDATE ON model_approval_grants WHEN OLD.revoked_at_ms IS NOT NULL
  OR NEW.grant_id IS NOT OLD.grant_id OR NEW.source_approval_id IS NOT OLD.source_approval_id OR NEW.scope IS NOT OLD.scope
  OR NEW.mission_id IS NOT OLD.mission_id OR NEW.role IS NOT OLD.role OR NEW.route_spec IS NOT OLD.route_spec
  OR NEW.selected_model IS NOT OLD.selected_model OR NEW.reasoning_effort IS NOT OLD.reasoning_effort
  OR NEW.account_id IS NOT OLD.account_id OR NEW.account_generation IS NOT OLD.account_generation
  OR NEW.policy_revision IS NOT OLD.policy_revision OR NEW.granted_by IS NOT OLD.granted_by OR NEW.granted_at_ms IS NOT OLD.granted_at_ms
BEGIN SELECT RAISE(ABORT, 'a model approval grant is immutable once issued and revocation is final'); END;
CREATE TRIGGER model_approval_grants_never_replaced BEFORE INSERT ON model_approval_grants WHEN EXISTS (SELECT 1 FROM model_approval_grants
  WHERE grant_id = NEW.grant_id OR (revoked_at_ms IS NULL AND scope = NEW.scope AND mission_id IS NEW.mission_id AND role = NEW.role
  AND route_spec = NEW.route_spec AND selected_model = NEW.selected_model AND reasoning_effort = NEW.reasoning_effort
  AND account_id = NEW.account_id AND account_generation = NEW.account_generation AND policy_revision = NEW.policy_revision))
BEGIN SELECT RAISE(ABORT, 'model_approval_grants rows are never replaced'); END;
CREATE TRIGGER model_approval_grants_never_deleted BEFORE DELETE ON model_approval_grants
BEGIN SELECT RAISE(ABORT, 'model_approval_grants rows are never deleted'); END;

-- ===== Updates, imports, design gate, browser bindings and lane witnesses =====
-- Activation commit and each resume are one-way, so a replay never runs a turn twice.
CREATE TABLE update_activations (
  update_id TEXT NOT NULL PRIMARY KEY, listed_at_ms INTEGER NOT NULL,
  activation_committed INTEGER NOT NULL DEFAULT 0 CHECK (activation_committed IN (0,1)), activation_committed_at_ms INTEGER,
  CONSTRAINT update_activations_committed_at CHECK ((activation_committed = 1) = (activation_committed_at_ms IS NOT NULL))) WITHOUT ROWID;
CREATE TRIGGER update_activations_insert_uncommitted BEFORE INSERT ON update_activations WHEN NEW.activation_committed <> 0
BEGIN SELECT RAISE(ABORT, 'an activation starts uncommitted'); END;
CREATE TRIGGER update_activations_commit_final BEFORE UPDATE ON update_activations WHEN OLD.activation_committed = 1
  OR NEW.update_id IS NOT OLD.update_id OR NEW.listed_at_ms IS NOT OLD.listed_at_ms
BEGIN SELECT RAISE(ABORT, 'a committed activation is final'); END;
CREATE TRIGGER update_activations_never_replaced BEFORE INSERT ON update_activations
  WHEN EXISTS (SELECT 1 FROM update_activations WHERE update_id = NEW.update_id)
BEGIN SELECT RAISE(ABORT, 'update_activations rows are never replaced'); END;
CREATE TRIGGER update_activations_text_keys BEFORE INSERT ON update_activations WHEN NEW.update_id IS NOT NULL
  AND (typeof(NEW.update_id) <> 'text' OR length(CAST(NEW.update_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'update_activations keys are non-empty text'); END;

-- Pending agents are listed in rowid order.
CREATE TABLE update_resume_list (
  update_id TEXT NOT NULL REFERENCES update_activations (update_id) ON DELETE CASCADE, agent_id TEXT NOT NULL,
  listed_at_ms INTEGER NOT NULL, resumed_at_ms INTEGER, PRIMARY KEY (update_id, agent_id));
CREATE TRIGGER update_resume_list_insert_unresumed BEFORE INSERT ON update_resume_list WHEN NEW.resumed_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a resume entry starts unresumed'); END;
CREATE TRIGGER update_resume_list_resume_once BEFORE UPDATE ON update_resume_list WHEN OLD.resumed_at_ms IS NOT NULL
  OR NEW.update_id IS NOT OLD.update_id OR NEW.agent_id IS NOT OLD.agent_id OR NEW.listed_at_ms IS NOT OLD.listed_at_ms
BEGIN SELECT RAISE(ABORT, 'an agent resumes once per update'); END;
CREATE TRIGGER update_resume_list_after_activation BEFORE UPDATE OF resumed_at_ms ON update_resume_list WHEN NEW.resumed_at_ms IS NOT NULL
  AND NOT EXISTS (SELECT 1 FROM update_activations a WHERE a.update_id = NEW.update_id AND a.activation_committed = 1)
BEGIN SELECT RAISE(ABORT, 'agents resume only after the activation commits'); END;
CREATE TRIGGER update_resume_list_never_replaced BEFORE INSERT ON update_resume_list
  WHEN EXISTS (SELECT 1 FROM update_resume_list WHERE update_id = NEW.update_id AND agent_id = NEW.agent_id)
BEGIN SELECT RAISE(ABORT, 'update_resume_list rows are never replaced'); END;
CREATE TRIGGER update_resume_list_text_keys BEFORE INSERT ON update_resume_list
  WHEN (NEW.update_id IS NOT NULL AND (typeof(NEW.update_id) <> 'text' OR length(CAST(NEW.update_id AS BLOB)) = 0))
  OR (NEW.agent_id IS NOT NULL AND (typeof(NEW.agent_id) <> 'text' OR length(CAST(NEW.agent_id AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'update_resume_list keys are non-empty text'); END;
-- REPLACE deletes a rowid holder unseen; -1 is BEFORE INSERT's omitted-rowid sentinel, so it is refused AFTER, and so is anything below it.
CREATE TRIGGER update_resume_list_rowid_never_replaced BEFORE INSERT ON update_resume_list WHEN NEW._rowid_ <> -1
  AND EXISTS (SELECT 1 FROM update_resume_list WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'update_resume_list rows are never replaced'); END;
CREATE TRIGGER update_resume_list_rowid_not_sentinel AFTER INSERT ON update_resume_list WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'update_resume_list rowid -1 is reserved'); END;
CREATE TRIGGER update_resume_list_rowid_immutable BEFORE UPDATE ON update_resume_list WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'update_resume_list rowid is immutable'); END;
CREATE TRIGGER update_resume_list_rowid_not_below_sentinel AFTER INSERT ON update_resume_list WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'update_resume_list rowids below -1 are reserved'); END;

-- Preview -> Stage -> Commit -> Remove, cancellable until committed.
CREATE TABLE import_sessions (
  import_id TEXT NOT NULL PRIMARY KEY, actor TEXT NOT NULL,
  source_kind TEXT NOT NULL CONSTRAINT import_sessions_source_kind
    CHECK (source_kind IN ('repo', 'dir', 'session', 't3_code', 'claude_code', 'codex')),
  source_path TEXT NOT NULL,
  state TEXT NOT NULL CONSTRAINT import_sessions_state CHECK (state IN ('previewed', 'staged', 'committed', 'cancelled', 'removed')),
  preview BLOB, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
CREATE TRIGGER import_sessions_insert_previewed BEFORE INSERT ON import_sessions WHEN NEW.state <> 'previewed'
BEGIN SELECT RAISE(ABORT, 'an import starts previewed'); END;
CREATE TRIGGER import_sessions_identity_immutable BEFORE UPDATE ON import_sessions WHEN NEW.import_id IS NOT OLD.import_id
  OR NEW.actor IS NOT OLD.actor OR NEW.source_kind IS NOT OLD.source_kind OR NEW.source_path IS NOT OLD.source_path
  OR NEW.created_at_ms IS NOT OLD.created_at_ms BEGIN SELECT RAISE(ABORT, 'an import identity is immutable'); END;
CREATE TRIGGER import_sessions_transition BEFORE UPDATE OF state ON import_sessions WHEN NEW.state IS NOT OLD.state
  AND NOT ((OLD.state = 'previewed' AND NEW.state IN ('staged','cancelled'))
  OR (OLD.state = 'staged' AND NEW.state IN ('committed','cancelled')) OR (OLD.state = 'committed' AND NEW.state = 'removed'))
BEGIN SELECT RAISE(ABORT, 'import sessions move previewed -> staged -> committed -> removed'); END;
CREATE TRIGGER import_sessions_never_replaced BEFORE INSERT ON import_sessions
  WHEN EXISTS (SELECT 1 FROM import_sessions WHERE import_id = NEW.import_id)
BEGIN SELECT RAISE(ABORT, 'import_sessions rows are never replaced'); END;
CREATE TRIGGER import_sessions_text_keys BEFORE INSERT ON import_sessions WHEN NEW.import_id IS NOT NULL
  AND (typeof(NEW.import_id) <> 'text' OR length(CAST(NEW.import_id AS BLOB)) = 0)
BEGIN SELECT RAISE(ABORT, 'import_sessions keys are non-empty text'); END;
CREATE TRIGGER import_sessions_rowid_never_replaced BEFORE INSERT ON import_sessions WHEN NEW._rowid_ <> -1
  AND EXISTS (SELECT 1 FROM import_sessions WHERE _rowid_ = NEW._rowid_)
BEGIN SELECT RAISE(ABORT, 'import_sessions rows are never replaced'); END;
CREATE TRIGGER import_sessions_rowid_not_sentinel AFTER INSERT ON import_sessions WHEN NEW._rowid_ = -1
BEGIN SELECT RAISE(ABORT, 'import_sessions rowid -1 is reserved'); END;
CREATE TRIGGER import_sessions_rowid_immutable BEFORE UPDATE ON import_sessions WHEN NEW._rowid_ IS NOT OLD._rowid_
BEGIN SELECT RAISE(ABORT, 'import_sessions rowid is immutable'); END;
CREATE TRIGGER import_sessions_rowid_not_below_sentinel AFTER INSERT ON import_sessions WHEN NEW._rowid_ < -1
BEGIN SELECT RAISE(ABORT, 'import_sessions rowids below -1 are reserved'); END;

-- A DesignArtifact revision per plan node and its DesignGate decision.
CREATE TABLE design_approvals (
  plan_id TEXT NOT NULL, node_id TEXT NOT NULL, revision INTEGER NOT NULL CHECK (revision >= 1),
  artifact_kind TEXT CONSTRAINT design_approvals_artifact_kind
    CHECK (artifact_kind IS NULL OR artifact_kind IN ('akort_design', 'external_fig')),
  artifact_ref TEXT,
  content_digest TEXT CONSTRAINT design_approvals_digest_len
    CHECK (content_digest IS NULL OR length(CAST(content_digest AS BLOB)) BETWEEN 1 AND 128),
  gate_state TEXT NOT NULL CONSTRAINT design_approvals_gate_state CHECK (gate_state IN ('pending', 'approved', 'revise', 'waived')),
  approver TEXT, decided_at_ms INTEGER,
  waiver_reason TEXT CHECK (waiver_reason IS NULL OR length(CAST(waiver_reason AS BLOB)) BETWEEN 1 AND 1024),
  created_at_ms INTEGER NOT NULL, PRIMARY KEY (plan_id, node_id, revision),
  CONSTRAINT design_approvals_artifact_ref CHECK ((artifact_kind IS NULL) = (artifact_ref IS NULL)),
  CONSTRAINT design_approvals_digest CHECK ((artifact_kind IS NULL) = (content_digest IS NULL)),
  CONSTRAINT design_approvals_needs_artifact CHECK (gate_state = 'waived' OR artifact_kind IS NOT NULL),
  CONSTRAINT design_approvals_native_ext CHECK (artifact_kind IS NOT 'akort_design' OR artifact_ref GLOB '*[^/].akd'
    OR artifact_ref GLOB '*[^/].akdesign' OR artifact_ref GLOB '*[^/].fig'),
  CONSTRAINT design_approvals_approver CHECK ((gate_state = 'pending') = (approver IS NULL)),
  CONSTRAINT design_approvals_decided_at CHECK ((gate_state = 'pending') = (decided_at_ms IS NULL)),
  CONSTRAINT design_approvals_waiver CHECK ((gate_state = 'waived') = (waiver_reason IS NOT NULL))) WITHOUT ROWID;
-- A revision starts pending on its artifact, or as an Owner skip waiver that has none.
CREATE TRIGGER design_approvals_insert_initial BEFORE INSERT ON design_approvals WHEN NEW.gate_state NOT IN ('pending','waived')
BEGIN SELECT RAISE(ABORT, 'a design revision starts pending or waived'); END;
CREATE TRIGGER design_approvals_artifact_immutable BEFORE UPDATE ON design_approvals WHEN NEW.plan_id IS NOT OLD.plan_id
  OR NEW.node_id IS NOT OLD.node_id OR NEW.revision IS NOT OLD.revision OR NEW.artifact_kind IS NOT OLD.artifact_kind
  OR NEW.artifact_ref IS NOT OLD.artifact_ref OR NEW.content_digest IS NOT OLD.content_digest OR NEW.created_at_ms IS NOT OLD.created_at_ms
BEGIN SELECT RAISE(ABORT, 'a design revision is immutable; record a new revision'); END;
CREATE TRIGGER design_approvals_decision_final BEFORE UPDATE ON design_approvals WHEN OLD.gate_state <> 'pending'
BEGIN SELECT RAISE(ABORT, 'a design gate decision is final'); END;
CREATE TRIGGER design_approvals_never_replaced BEFORE INSERT ON design_approvals
  WHEN EXISTS (SELECT 1 FROM design_approvals WHERE plan_id = NEW.plan_id AND node_id = NEW.node_id AND revision = NEW.revision)
BEGIN SELECT RAISE(ABORT, 'design_approvals rows are never replaced'); END;
CREATE TRIGGER design_approvals_pending_transition BEFORE UPDATE OF gate_state ON design_approvals WHEN OLD.gate_state = 'pending'
  AND NEW.gate_state NOT IN ('pending','approved','revise')
BEGIN SELECT RAISE(ABORT, 'a pending design moves to approved or revise only; a waiver is a new revision'); END;
CREATE TRIGGER design_approvals_never_deleted BEFORE DELETE ON design_approvals
BEGIN SELECT RAISE(ABORT, 'design_approvals rows are never deleted'); END;
CREATE TRIGGER design_approvals_text_insert BEFORE INSERT ON design_approvals
  WHEN (NEW.plan_id IS NOT NULL AND (typeof(NEW.plan_id) <> 'text' OR length(CAST(NEW.plan_id AS BLOB)) = 0))
  OR (NEW.node_id IS NOT NULL AND (typeof(NEW.node_id) <> 'text' OR length(CAST(NEW.node_id AS BLOB)) = 0))
  OR (NEW.approver IS NOT NULL AND (typeof(NEW.approver) <> 'text' OR length(CAST(NEW.approver AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'design_approvals keys and approver are non-empty text'); END;
CREATE TRIGGER design_approvals_text_update BEFORE UPDATE ON design_approvals
  WHEN (NEW.plan_id IS NOT NULL AND (typeof(NEW.plan_id) <> 'text' OR length(CAST(NEW.plan_id AS BLOB)) = 0))
  OR (NEW.node_id IS NOT NULL AND (typeof(NEW.node_id) <> 'text' OR length(CAST(NEW.node_id AS BLOB)) = 0))
  OR (NEW.approver IS NOT NULL AND (typeof(NEW.approver) <> 'text' OR length(CAST(NEW.approver AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'design_approvals keys and approver are non-empty text'); END;

-- Per-call browser binding; a changed tab, frame or document never inherits a grant.
CREATE TABLE browser_tab_policies (
  binding_id TEXT NOT NULL PRIMARY KEY, actor TEXT NOT NULL, mission_id TEXT NOT NULL, profile_id TEXT NOT NULL, tab_id TEXT NOT NULL,
  frame_id TEXT NOT NULL, document_id TEXT NOT NULL, origin TEXT NOT NULL,
  attachment TEXT NOT NULL CONSTRAINT browser_tab_policies_attachment CHECK (attachment IN ('akort_tab_group', 'user_attached')),
  external_origin_approval TEXT NOT NULL CONSTRAINT browser_tab_policies_approval
    CHECK (external_origin_approval IN ('not_required', 'pending', 'approved', 'denied')),
  created_at_ms INTEGER NOT NULL, revoked_at_ms INTEGER) WITHOUT ROWID;
CREATE UNIQUE INDEX browser_tab_policies_active_idx ON browser_tab_policies (actor, mission_id, profile_id, tab_id, frame_id, document_id,
  origin) WHERE revoked_at_ms IS NULL;
CREATE TRIGGER browser_tab_policies_insert_initial BEFORE INSERT ON browser_tab_policies WHEN NEW.revoked_at_ms IS NOT NULL
  OR NEW.external_origin_approval NOT IN ('not_required','pending')
BEGIN SELECT RAISE(ABORT, 'a browser binding starts live and undecided'); END;
CREATE TRIGGER browser_tab_policies_binding_immutable BEFORE UPDATE ON browser_tab_policies WHEN NEW.binding_id IS NOT OLD.binding_id
  OR NEW.actor IS NOT OLD.actor OR NEW.mission_id IS NOT OLD.mission_id OR NEW.profile_id IS NOT OLD.profile_id
  OR NEW.tab_id IS NOT OLD.tab_id OR NEW.frame_id IS NOT OLD.frame_id OR NEW.document_id IS NOT OLD.document_id
  OR NEW.origin IS NOT OLD.origin OR NEW.attachment IS NOT OLD.attachment OR NEW.created_at_ms IS NOT OLD.created_at_ms
BEGIN SELECT RAISE(ABORT, 'a browser binding is immutable; revoke and bind again'); END;
CREATE TRIGGER browser_tab_policies_revocation_final BEFORE UPDATE ON browser_tab_policies WHEN OLD.revoked_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a revoked browser binding is final'); END;
CREATE TRIGGER browser_tab_policies_approval_transition BEFORE UPDATE OF external_origin_approval ON browser_tab_policies
  WHEN NEW.external_origin_approval IS NOT OLD.external_origin_approval
  AND NOT (OLD.external_origin_approval = 'pending' AND NEW.external_origin_approval IN ('approved','denied'))
BEGIN SELECT RAISE(ABORT, 'external origin approval moves pending -> approved|denied only'); END;
CREATE TRIGGER browser_tab_policies_never_replaced BEFORE INSERT ON browser_tab_policies WHEN EXISTS (SELECT 1 FROM browser_tab_policies
  WHERE binding_id = NEW.binding_id OR (revoked_at_ms IS NULL AND actor = NEW.actor AND mission_id = NEW.mission_id
  AND profile_id = NEW.profile_id AND tab_id = NEW.tab_id AND frame_id = NEW.frame_id AND document_id = NEW.document_id
  AND origin = NEW.origin)) BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rows are never replaced'); END;
CREATE TRIGGER browser_tab_policies_never_deleted BEFORE DELETE ON browser_tab_policies
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rows are never deleted'); END;
CREATE TRIGGER browser_tab_policies_text_keys BEFORE INSERT ON browser_tab_policies
  WHEN (NEW.binding_id IS NOT NULL AND (typeof(NEW.binding_id) <> 'text' OR length(CAST(NEW.binding_id AS BLOB)) = 0))
  OR (NEW.actor IS NOT NULL AND (typeof(NEW.actor) <> 'text' OR length(CAST(NEW.actor AS BLOB)) = 0))
  OR (NEW.mission_id IS NOT NULL AND (typeof(NEW.mission_id) <> 'text' OR length(CAST(NEW.mission_id AS BLOB)) = 0))
  OR (NEW.profile_id IS NOT NULL AND (typeof(NEW.profile_id) <> 'text' OR length(CAST(NEW.profile_id AS BLOB)) = 0))
  OR (NEW.tab_id IS NOT NULL AND (typeof(NEW.tab_id) <> 'text' OR length(CAST(NEW.tab_id AS BLOB)) = 0))
  OR (NEW.frame_id IS NOT NULL AND (typeof(NEW.frame_id) <> 'text' OR length(CAST(NEW.frame_id AS BLOB)) = 0))
  OR (NEW.document_id IS NOT NULL AND (typeof(NEW.document_id) <> 'text' OR length(CAST(NEW.document_id AS BLOB)) = 0))
  OR (NEW.origin IS NOT NULL AND (typeof(NEW.origin) <> 'text' OR length(CAST(NEW.origin AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies keys are non-empty text'); END;

-- The red-before-green witness, one immutable row per lane attempt.
CREATE TABLE lane_completion_witnesses (
  plan_id TEXT NOT NULL, node_id TEXT NOT NULL, attempt INTEGER NOT NULL CHECK (attempt >= 1),
  test_command TEXT NOT NULL CHECK (length(CAST(test_command AS BLOB)) BETWEEN 1 AND 4096),
  test_ids TEXT NOT NULL CONSTRAINT lane_completion_witnesses_test_ids
    CHECK (json_valid(test_ids) AND json_type(test_ids) = 'array' AND length(CAST(test_ids AS BLOB)) <= 65536),
  red_at_sha TEXT NOT NULL CONSTRAINT lane_completion_witnesses_red_sha
    CHECK (length(red_at_sha) IN (40,64) AND red_at_sha NOT GLOB '*[^0-9a-f]*'),
  red_exit_code INTEGER NOT NULL CONSTRAINT lane_completion_witnesses_red_exit CHECK (red_exit_code <> 0),
  red_output_digest TEXT NOT NULL CONSTRAINT lane_completion_witnesses_red_digest
    CHECK (length(CAST(red_output_digest AS BLOB)) BETWEEN 1 AND 128),
  red_excerpt TEXT NOT NULL CONSTRAINT lane_completion_witnesses_red_excerpt CHECK (length(CAST(red_excerpt AS BLOB)) <= 4096),
  green_at_sha TEXT NOT NULL CHECK (length(green_at_sha) IN (40,64) AND green_at_sha NOT GLOB '*[^0-9a-f]*'),
  green_exit_code INTEGER NOT NULL CONSTRAINT lane_completion_witnesses_green_exit CHECK (green_exit_code = 0),
  green_output_digest TEXT NOT NULL CHECK (length(CAST(green_output_digest AS BLOB)) BETWEEN 1 AND 128),
  green_excerpt TEXT NOT NULL CONSTRAINT lane_completion_witnesses_green_excerpt CHECK (length(CAST(green_excerpt AS BLOB)) <= 4096),
  head_sha TEXT NOT NULL CHECK (length(head_sha) IN (40,64) AND head_sha NOT GLOB '*[^0-9a-f]*'),
  diffstat TEXT NOT NULL CHECK (length(CAST(diffstat AS BLOB)) <= 16384), tests_passed INTEGER NOT NULL CHECK (tests_passed >= 0),
  tests_failed INTEGER NOT NULL CHECK (tests_failed >= 0), recorded_at INTEGER NOT NULL, PRIMARY KEY (plan_id, node_id, attempt)) WITHOUT ROWID;
CREATE TRIGGER lane_completion_witnesses_test_ids_are_strings BEFORE INSERT ON lane_completion_witnesses WHEN json_valid(NEW.test_ids)
  AND json_type(NEW.test_ids) = 'array' AND EXISTS (SELECT 1 FROM json_each(NEW.test_ids) WHERE type <> 'text')
BEGIN SELECT RAISE(ABORT, 'test_ids is a JSON array of strings'); END;
CREATE TRIGGER lane_completion_witnesses_immutable BEFORE UPDATE ON lane_completion_witnesses
BEGIN SELECT RAISE(ABORT, 'a lane completion witness is immutable'); END;
CREATE TRIGGER lane_completion_witnesses_never_replaced BEFORE INSERT ON lane_completion_witnesses
  WHEN EXISTS (SELECT 1 FROM lane_completion_witnesses WHERE plan_id = NEW.plan_id AND node_id = NEW.node_id AND attempt = NEW.attempt)
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses rows are never replaced'); END;
CREATE TRIGGER lane_completion_witnesses_text_keys BEFORE INSERT ON lane_completion_witnesses
  WHEN (NEW.test_ids IS NOT NULL AND typeof(NEW.test_ids) <> 'text')
  OR (NEW.plan_id IS NOT NULL AND (typeof(NEW.plan_id) <> 'text' OR length(CAST(NEW.plan_id AS BLOB)) = 0))
  OR (NEW.node_id IS NOT NULL AND (typeof(NEW.node_id) <> 'text' OR length(CAST(NEW.node_id AS BLOB)) = 0))
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses keys and test_ids are non-empty text'); END;
