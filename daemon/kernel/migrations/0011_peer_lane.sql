-- B7 peer lanes (Wave 3D-1): the peer's durable copy of each dispatch's fence tuple and outcome.
-- `peer_lane::current_fence` is the only reader; `dispatch_id` is already the primary key.

ALTER TABLE dispatch_worktrees ADD COLUMN owner_epoch INTEGER NOT NULL DEFAULT 1
  CHECK (owner_epoch >= 1);
ALTER TABLE dispatch_worktrees ADD COLUMN dispatch_fence INTEGER NOT NULL DEFAULT 0
  CHECK (dispatch_fence >= 0);
ALTER TABLE dispatch_worktrees ADD COLUMN lane_id TEXT;
ALTER TABLE dispatch_worktrees ADD COLUMN attempt_id TEXT;
ALTER TABLE dispatch_worktrees ADD COLUMN tip_sha TEXT;
ALTER TABLE dispatch_worktrees ADD COLUMN exit_code INTEGER;
-- The finalized return (signed attestation or no-change manifest), persisted before the first send so a
-- restart resends it instead of discarding finished work.
ALTER TABLE dispatch_worktrees ADD COLUMN return_upload BLOB;

-- B5 origin: the worktree DispatchBranch validated, read back for restart and recovery.
ALTER TABLE remote_dispatches ADD COLUMN worktree_path TEXT;

-- A stale origin message must never roll the peer's fence or epoch back.
CREATE TRIGGER dispatch_worktrees_fence_monotonic
BEFORE UPDATE OF owner_epoch, dispatch_fence ON dispatch_worktrees
WHEN NEW.owner_epoch < OLD.owner_epoch OR NEW.dispatch_fence < OLD.dispatch_fence
BEGIN
  SELECT RAISE(ABORT, 'dispatch fence and epoch never decrease');
END;

-- origin
ALTER TABLE remote_dispatches ADD COLUMN include_untracked INTEGER NOT NULL DEFAULT 0 CHECK (include_untracked IN (0,1));
ALTER TABLE remote_dispatches ADD COLUMN repo_common_dir TEXT;
ALTER TABLE remote_dispatches ADD COLUMN wip_pack TEXT;
ALTER TABLE remote_dispatches ADD COLUMN wip_removed_at_ms INTEGER;
ALTER TABLE remote_dispatches ADD COLUMN start_request BLOB;
ALTER TABLE remote_dispatches ADD COLUMN start_acked_at_ms INTEGER;
ALTER TABLE remote_dispatches ADD COLUMN cancel_origin TEXT CHECK (cancel_origin IS NULL OR cancel_origin IN ('user','start_refused','start_expired'));
ALTER TABLE remote_dispatches ADD COLUMN return_id TEXT;
ALTER TABLE remote_dispatches ADD COLUMN return_attempt_id TEXT;
ALTER TABLE remote_dispatches ADD COLUMN failure_reason TEXT;
ALTER TABLE remote_dispatches ADD COLUMN peer_exit_proven_at_ms INTEGER;
ALTER TABLE remote_dispatches ADD COLUMN operator_confirmed_at_ms INTEGER;
-- Terminal pre-0011 rows only: they can never re-enter the evidence trigger. Active legacy rows are refused by the G4 cutover.
UPDATE remote_dispatches SET start_request = x'', start_acked_at_ms = 0
 WHERE start_request IS NULL
   AND state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer');
CREATE INDEX remote_dispatches_state_idx ON remote_dispatches (state);
CREATE INDEX remote_dispatches_wip_gc_idx ON remote_dispatches (state, dispatch_id)
  WHERE wip_removed_at_ms IS NULL AND state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer');
CREATE TRIGGER remote_dispatches_terminal_needs_evidence
BEFORE UPDATE OF state ON remote_dispatches
WHEN NEW.state IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')
 AND OLD.state NOT IN ('completed','no_change','cancelled','failed','dispatch_orphaned_on_offline_peer')
 AND NOT (NEW.start_request IS NULL OR NEW.return_id IS NOT NULL OR NEW.peer_exit_proven_at_ms IS NOT NULL
          OR (NEW.state = 'dispatch_orphaned_on_offline_peer' AND NEW.operator_confirmed_at_ms IS NOT NULL))
BEGIN SELECT RAISE(ABORT, 'terminal dispatch state needs durable evidence'); END;
CREATE TRIGGER remote_dispatches_return_identity_immutable
BEFORE UPDATE OF return_id, return_attempt_id ON remote_dispatches
WHEN OLD.return_id IS NOT NULL AND (NEW.return_id IS NOT OLD.return_id OR NEW.return_attempt_id IS NOT OLD.return_attempt_id)
BEGIN SELECT RAISE(ABORT, 'return identity is immutable'); END;
CREATE TRIGGER remote_dispatches_snapshot_immutable
BEFORE UPDATE OF dispatched_sha, base_sha, start_request ON remote_dispatches
WHEN (OLD.dispatched_sha <> '' AND NEW.dispatched_sha IS NOT OLD.dispatched_sha)
  OR (OLD.base_sha <> '' AND NEW.base_sha IS NOT OLD.base_sha)
  OR (OLD.start_request IS NOT NULL AND NEW.start_request IS NOT OLD.start_request)
BEGIN SELECT RAISE(ABORT, 'dispatch snapshot is immutable'); END;

-- staging tuple, start pins, staged-attempt GC
ALTER TABLE quarantine_attempts ADD COLUMN origin_env_id TEXT;
ALTER TABLE quarantine_attempts ADD COLUMN repo_id TEXT;
ALTER TABLE quarantine_attempts ADD COLUMN owner_epoch INTEGER;
ALTER TABLE quarantine_attempts ADD COLUMN dispatch_fence INTEGER;
ALTER TABLE quarantine_attempts ADD COLUMN ref_name TEXT;
ALTER TABLE quarantine_attempts ADD COLUMN pack_names TEXT;
ALTER TABLE quarantine_attempts ADD COLUMN staged_at_ms INTEGER;
ALTER TABLE quarantine_attempts ADD COLUMN pinned_at_ms INTEGER;
ALTER TABLE quarantine_attempts ADD COLUMN gc_due_at_ms INTEGER;
ALTER TABLE quarantine_attempts ADD COLUMN gc_claimed_at_ms INTEGER;
ALTER TABLE quarantine_attempts ADD COLUMN gc_done_at_ms INTEGER;
-- The origin pin key a peer receive verified under, written by the `staged` transition (B7).
ALTER TABLE quarantine_attempts ADD COLUMN pin_ed25519 BLOB CHECK (pin_ed25519 IS NULL OR length(pin_ed25519) = 32);
-- Legacy attempts stay unpinned: the G4 cutover refuses every active legacy lane, so only terminal lanes' attempts remain.
CREATE TRIGGER quarantine_attempts_binding_immutable
BEFORE UPDATE OF origin_env_id, repo_id, owner_epoch, dispatch_fence, ref_name, pack_names, pin_ed25519 ON quarantine_attempts
WHEN OLD.origin_env_id IS NOT NULL AND (NEW.origin_env_id IS NOT OLD.origin_env_id OR NEW.repo_id IS NOT OLD.repo_id
  OR NEW.owner_epoch IS NOT OLD.owner_epoch OR NEW.dispatch_fence IS NOT OLD.dispatch_fence OR NEW.ref_name IS NOT OLD.ref_name
  OR (OLD.pack_names IS NOT NULL AND NEW.pack_names IS NOT OLD.pack_names)
  OR (OLD.pin_ed25519 IS NOT NULL AND NEW.pin_ed25519 IS NOT OLD.pin_ed25519))
BEGIN SELECT RAISE(ABORT, 'attempt binding is immutable'); END;
CREATE INDEX quarantine_attempts_gc_idx ON quarantine_attempts (state, gc_due_at_ms)
  WHERE direction = 'peer_receive' AND state = 'staged' AND pinned_at_ms IS NULL AND gc_done_at_ms IS NULL;

-- peer
ALTER TABLE dispatch_worktrees ADD COLUMN slot_released_at_ms INTEGER;
ALTER TABLE dispatch_worktrees ADD COLUMN failure_detail TEXT CHECK (failure_detail IS NULL OR length(failure_detail) <= 4096);
CREATE INDEX dispatch_worktrees_slot_held_idx ON dispatch_worktrees (dispatch_id)
  WHERE slot_released_at_ms IS NULL AND slot_id <> '';

-- commands
ALTER TABLE remote_commands ADD COLUMN dispatch_id TEXT;
ALTER TABLE remote_commands ADD COLUMN slot_claim TEXT;
ALTER TABLE remote_commands ADD COLUMN exec_spec BLOB;
ALTER TABLE remote_commands ADD COLUMN request_sha256 BLOB;
CREATE INDEX remote_commands_dispatch_idx ON remote_commands (dispatch_id, state);
CREATE INDEX remote_commands_unproven_idx ON remote_commands (command_id)
  WHERE sandbox_cgroup_path IS NOT NULL AND sandbox_exited_at_ms IS NULL;

-- every work and cgroup runs root a build has used, for the quiescent cutover
CREATE TABLE mesh_roots_seen (
  kind TEXT NOT NULL CHECK (kind IN ('work_root','cgroup_runs')),
  path TEXT NOT NULL,
  boot_id TEXT NOT NULL,
  first_seen_ms INTEGER NOT NULL,
  last_seen_ms INTEGER NOT NULL,
  PRIMARY KEY (kind, path)
);

-- outbox
CREATE TRIGGER peer_outbox_payload_immutable
BEFORE UPDATE OF payload, owner_epoch, dispatch_fence ON peer_outbox
BEGIN SELECT RAISE(ABORT, 'peer outbox payload is immutable'); END;
