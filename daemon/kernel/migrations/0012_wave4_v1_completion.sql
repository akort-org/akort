-- Wave 4 (1.0.0) completion: read grants, account pools, model approvals, updater resume, imports, DesignGate, browser bindings, F165 witness.

-- 4B §2: owner-issued, read-only grants checked against the canonical target thread id.
CREATE TABLE thread_read_grants (
  grant_id TEXT NOT NULL PRIMARY KEY,
  grantor_principal TEXT NOT NULL,
  grantee_kind TEXT NOT NULL CONSTRAINT thread_read_grants_grantee_kind CHECK (grantee_kind IN ('principal','agent')),
  grantee_id TEXT NOT NULL,
  target_thread_id TEXT NOT NULL,
  target_mission_id TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  revoked_at_ms INTEGER,
  revoked_by TEXT,
  CONSTRAINT thread_read_grants_revoker CHECK ((revoked_at_ms IS NULL) = (revoked_by IS NULL))
);
CREATE UNIQUE INDEX thread_read_grants_active_idx
  ON thread_read_grants (grantee_kind, grantee_id, target_thread_id) WHERE revoked_at_ms IS NULL;
CREATE TRIGGER thread_read_grants_insert_active
BEFORE INSERT ON thread_read_grants WHEN NEW.revoked_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a read grant starts active'); END;
CREATE TRIGGER thread_read_grants_binding_immutable
BEFORE UPDATE ON thread_read_grants
WHEN NEW.grant_id IS NOT OLD.grant_id
  OR NEW.grantor_principal IS NOT OLD.grantor_principal OR NEW.grantee_kind IS NOT OLD.grantee_kind
  OR NEW.grantee_id IS NOT OLD.grantee_id OR NEW.target_thread_id IS NOT OLD.target_thread_id
  OR NEW.target_mission_id IS NOT OLD.target_mission_id OR NEW.created_at_ms IS NOT OLD.created_at_ms
  OR OLD.revoked_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a read grant is immutable once issued and revocation is final'); END;

-- 4B §3: one pool per provider; secrets stay in the keychain or vault, and one enabled row per provider account is its sole refresh owner.
CREATE TABLE account_sources (
  account_id TEXT NOT NULL PRIMARY KEY,
  provider TEXT NOT NULL CONSTRAINT account_sources_provider
    CHECK (provider IN ('claude','codex','antigravity','opencode','local_v1')),
  -- The provider-issued account id, identical whichever source (native or proxy) reaches it.
  provider_account_id TEXT NOT NULL CONSTRAINT account_sources_provider_account_id
    CHECK (length(CAST(provider_account_id AS BLOB)) BETWEEN 1 AND 256),
  source_kind TEXT NOT NULL CONSTRAINT account_sources_source_kind CHECK (source_kind IN ('local','cliproxy','custom')),
  priority INTEGER NOT NULL CHECK (priority >= 0),
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
  refresh_owner TEXT NOT NULL CONSTRAINT account_sources_refresh_owner
    CHECK (refresh_owner IN ('local_harness','cliproxy','none')),
  home_path TEXT CONSTRAINT account_sources_home_path
    CHECK (home_path IS NULL OR (length(CAST(home_path AS BLOB)) BETWEEN 1 AND 4096
      AND instr(CAST(home_path AS BLOB), x'00') = 0)),
  base_url TEXT CONSTRAINT account_sources_base_url
    CHECK (base_url IS NULL OR ((base_url GLOB 'https://?*' OR base_url GLOB 'http://?*')
      AND base_url NOT GLOB '*[@?#]*' AND length(CAST(base_url AS BLOB)) <= 2048)),
  secret_ref TEXT CONSTRAINT account_sources_secret_ref
    CHECK (secret_ref IS NULL OR (length(CAST(secret_ref AS BLOB)) <= 512
      AND (secret_ref GLOB 'keychain:?*' OR secret_ref GLOB 'vault:?*'))),
  generation INTEGER NOT NULL DEFAULT 1 CHECK (generation >= 1),
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  CONSTRAINT account_sources_local_owner CHECK ((source_kind = 'local') = (refresh_owner = 'local_harness')),
  CONSTRAINT account_sources_proxy_owner CHECK ((source_kind = 'cliproxy') = (refresh_owner = 'cliproxy')),
  CONSTRAINT account_sources_local_home CHECK ((source_kind = 'local') = (home_path IS NOT NULL)),
  CONSTRAINT account_sources_remote_url CHECK ((source_kind = 'local') = (base_url IS NULL)),
  CONSTRAINT account_sources_proxy_secret CHECK (source_kind <> 'cliproxy' OR secret_ref IS NOT NULL)
);
CREATE UNIQUE INDEX account_sources_one_refresh_owner_idx
  ON account_sources (provider, provider_account_id) WHERE enabled = 1;
CREATE INDEX account_sources_pool_idx ON account_sources (provider, priority) WHERE enabled = 1;
-- Accounts are disabled, never deleted, so a recreated id can never restart a generation an old approval holds.
CREATE TRIGGER account_sources_never_deleted
BEFORE DELETE ON account_sources
BEGIN SELECT RAISE(ABORT, 'accounts are disabled, never deleted'); END;
CREATE TRIGGER account_sources_id_immutable
BEFORE UPDATE OF account_id ON account_sources
WHEN NEW.account_id IS NOT OLD.account_id
BEGIN SELECT RAISE(ABORT, 'an account id is immutable'); END;
CREATE TRIGGER account_sources_generation_monotonic
BEFORE UPDATE OF generation ON account_sources
WHEN NEW.generation < OLD.generation
BEGIN SELECT RAISE(ABORT, 'account generation never decreases'); END;
-- Approvals bind account_generation, so any change to what the account reaches must stale them.
CREATE TRIGGER account_sources_binding_change_bumps_generation
BEFORE UPDATE ON account_sources
WHEN NEW.generation <= OLD.generation
 AND (NEW.provider IS NOT OLD.provider OR NEW.provider_account_id IS NOT OLD.provider_account_id
      OR NEW.source_kind IS NOT OLD.source_kind OR NEW.refresh_owner IS NOT OLD.refresh_owner
      OR NEW.home_path IS NOT OLD.home_path OR NEW.base_url IS NOT OLD.base_url
      OR NEW.secret_ref IS NOT OLD.secret_ref)
BEGIN SELECT RAISE(ABORT, 'an account binding change must bump its generation'); END;

-- 4B §1: per role/model owner-approval gate and quota floor.
CREATE TABLE model_approval_policies (
  role TEXT NOT NULL,
  model TEXT NOT NULL,
  require_owner_approval INTEGER NOT NULL CHECK (require_owner_approval IN (0,1)),
  min_remaining_quota_pct INTEGER CONSTRAINT model_approval_policies_quota_pct
    CHECK (min_remaining_quota_pct IS NULL OR min_remaining_quota_pct BETWEEN 0 AND 100),
  policy_revision INTEGER NOT NULL CHECK (policy_revision >= 1),
  updated_at_ms INTEGER NOT NULL,
  PRIMARY KEY (role, model)
);
CREATE TRIGGER model_approval_policies_never_deleted
BEFORE DELETE ON model_approval_policies
BEGIN SELECT RAISE(ABORT, 'policies are relaxed by a revision bump, never deleted'); END;
CREATE TRIGGER model_approval_policies_change_bumps_revision
BEFORE UPDATE ON model_approval_policies
WHEN NEW.role IS NOT OLD.role OR NEW.model IS NOT OLD.model
  OR NEW.policy_revision < OLD.policy_revision
  OR (NEW.policy_revision = OLD.policy_revision
      AND (NEW.require_owner_approval IS NOT OLD.require_owner_approval
           OR NEW.min_remaining_quota_pct IS NOT OLD.min_remaining_quota_pct))
BEGIN SELECT RAISE(ABORT, 'a policy change must bump its revision'); END;

-- An approval covers exactly one resolved spawn tuple; any change to the tuple needs a new approval.
CREATE TABLE model_approval_bindings (
  approval_id TEXT NOT NULL PRIMARY KEY,
  role TEXT NOT NULL,
  route_spec TEXT NOT NULL,
  selected_model TEXT NOT NULL,
  reasoning_effort TEXT NOT NULL,
  account_id TEXT NOT NULL,
  account_generation INTEGER NOT NULL CHECK (account_generation >= 1),
  policy_revision INTEGER NOT NULL CHECK (policy_revision >= 1),
  state TEXT NOT NULL CONSTRAINT model_approval_bindings_state
    CHECK (state IN ('pending','approved','denied','used')),
  requested_at_ms INTEGER NOT NULL,
  decided_at_ms INTEGER,
  decided_by TEXT,
  used_at_ms INTEGER,
  CONSTRAINT model_approval_bindings_decided_at CHECK ((state = 'pending') = (decided_at_ms IS NULL)),
  CONSTRAINT model_approval_bindings_decided_by CHECK ((state = 'pending') = (decided_by IS NULL)),
  CONSTRAINT model_approval_bindings_used_at CHECK ((state = 'used') = (used_at_ms IS NOT NULL))
);
CREATE UNIQUE INDEX model_approval_bindings_live_idx
  ON model_approval_bindings (role, route_spec, selected_model, reasoning_effort, account_id,
                              account_generation, policy_revision)
  WHERE state IN ('pending','approved');
CREATE TRIGGER model_approval_bindings_insert_pending
BEFORE INSERT ON model_approval_bindings WHEN NEW.state <> 'pending'
BEGIN SELECT RAISE(ABORT, 'an approval binding starts pending'); END;
CREATE TRIGGER model_approval_bindings_tuple_immutable
BEFORE UPDATE ON model_approval_bindings
WHEN NEW.approval_id IS NOT OLD.approval_id OR NEW.role IS NOT OLD.role
  OR NEW.route_spec IS NOT OLD.route_spec OR NEW.selected_model IS NOT OLD.selected_model
  OR NEW.reasoning_effort IS NOT OLD.reasoning_effort OR NEW.account_id IS NOT OLD.account_id
  OR NEW.account_generation IS NOT OLD.account_generation OR NEW.policy_revision IS NOT OLD.policy_revision
  OR NEW.requested_at_ms IS NOT OLD.requested_at_ms
BEGIN SELECT RAISE(ABORT, 'an approval binding tuple is immutable'); END;
CREATE TRIGGER model_approval_bindings_transition
BEFORE UPDATE OF state ON model_approval_bindings
WHEN NEW.state IS NOT OLD.state
 AND NOT ((OLD.state = 'pending' AND NEW.state IN ('approved','denied'))
          OR (OLD.state = 'approved' AND NEW.state = 'used'))
BEGIN SELECT RAISE(ABORT, 'approval bindings move pending -> approved|denied -> used only'); END;

-- 4C §4: the updater resume list; activation commit and each resume are one-way, so a replay never runs a turn twice.
CREATE TABLE update_activations (
  update_id TEXT NOT NULL PRIMARY KEY,
  listed_at_ms INTEGER NOT NULL,
  activation_committed INTEGER NOT NULL DEFAULT 0 CHECK (activation_committed IN (0,1)),
  activation_committed_at_ms INTEGER,
  CONSTRAINT update_activations_committed_at
    CHECK ((activation_committed = 1) = (activation_committed_at_ms IS NOT NULL))
);
CREATE TRIGGER update_activations_insert_uncommitted
BEFORE INSERT ON update_activations WHEN NEW.activation_committed <> 0
BEGIN SELECT RAISE(ABORT, 'an activation starts uncommitted'); END;
CREATE TRIGGER update_activations_commit_final
BEFORE UPDATE ON update_activations
WHEN OLD.activation_committed = 1 OR NEW.update_id IS NOT OLD.update_id
  OR NEW.listed_at_ms IS NOT OLD.listed_at_ms
BEGIN SELECT RAISE(ABORT, 'a committed activation is final'); END;

CREATE TABLE update_resume_list (
  update_id TEXT NOT NULL REFERENCES update_activations (update_id) ON DELETE CASCADE,
  agent_id TEXT NOT NULL,
  listed_at_ms INTEGER NOT NULL,
  resumed_at_ms INTEGER,
  PRIMARY KEY (update_id, agent_id)
);
CREATE TRIGGER update_resume_list_insert_unresumed
BEFORE INSERT ON update_resume_list WHEN NEW.resumed_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a resume entry starts unresumed'); END;
CREATE TRIGGER update_resume_list_resume_once
BEFORE UPDATE ON update_resume_list
WHEN OLD.resumed_at_ms IS NOT NULL OR NEW.update_id IS NOT OLD.update_id
  OR NEW.agent_id IS NOT OLD.agent_id OR NEW.listed_at_ms IS NOT OLD.listed_at_ms
BEGIN SELECT RAISE(ABORT, 'an agent resumes once per update'); END;
CREATE TRIGGER update_resume_list_after_activation
BEFORE UPDATE OF resumed_at_ms ON update_resume_list
WHEN NEW.resumed_at_ms IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM update_activations a WHERE a.update_id = NEW.update_id AND a.activation_committed = 1)
BEGIN SELECT RAISE(ABORT, 'agents resume only after the activation commits'); END;

-- 4B §3: account rotation and failover attempts.
CREATE TABLE rotation_attempts (
  attempt_id TEXT NOT NULL PRIMARY KEY,
  agent_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  from_account_id TEXT,
  to_account_id TEXT,
  reason TEXT NOT NULL CHECK (length(CAST(reason AS BLOB)) BETWEEN 1 AND 256),
  outcome TEXT NOT NULL CONSTRAINT rotation_attempts_outcome
    CHECK (outcome IN ('pending','switched','exhausted','failed')),
  started_at_ms INTEGER NOT NULL,
  finished_at_ms INTEGER,
  CONSTRAINT rotation_attempts_finished_at CHECK ((outcome = 'pending') = (finished_at_ms IS NULL))
);
CREATE INDEX rotation_attempts_agent_idx ON rotation_attempts (agent_id, started_at_ms);
CREATE TRIGGER rotation_attempts_insert_pending
BEFORE INSERT ON rotation_attempts WHEN NEW.outcome <> 'pending'
BEGIN SELECT RAISE(ABORT, 'a rotation attempt starts pending'); END;
CREATE TRIGGER rotation_attempts_finish_final
BEFORE UPDATE ON rotation_attempts
WHEN OLD.outcome <> 'pending' OR NEW.attempt_id IS NOT OLD.attempt_id OR NEW.agent_id IS NOT OLD.agent_id
  OR NEW.provider IS NOT OLD.provider OR NEW.from_account_id IS NOT OLD.from_account_id
  OR (OLD.to_account_id IS NOT NULL AND NEW.to_account_id IS NOT OLD.to_account_id) OR NEW.reason IS NOT OLD.reason
  OR NEW.started_at_ms IS NOT OLD.started_at_ms
BEGIN SELECT RAISE(ABORT, 'a rotation attempt is immutable once finished'); END;

-- 4B §4: Import pipeline Preview -> Stage -> Commit -> Remove, cancellable until committed.
CREATE TABLE import_sessions (
  import_id TEXT NOT NULL PRIMARY KEY,
  actor TEXT NOT NULL,
  source_kind TEXT NOT NULL CONSTRAINT import_sessions_source_kind CHECK (source_kind IN ('repo','session')),
  source_path TEXT NOT NULL,
  state TEXT NOT NULL CONSTRAINT import_sessions_state
    CHECK (state IN ('previewed','staged','committed','cancelled','removed')),
  preview BLOB,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL
);
CREATE TRIGGER import_sessions_insert_previewed
BEFORE INSERT ON import_sessions WHEN NEW.state <> 'previewed'
BEGIN SELECT RAISE(ABORT, 'an import starts previewed'); END;
CREATE TRIGGER import_sessions_identity_immutable
BEFORE UPDATE ON import_sessions
WHEN NEW.import_id IS NOT OLD.import_id OR NEW.actor IS NOT OLD.actor
  OR NEW.source_kind IS NOT OLD.source_kind OR NEW.source_path IS NOT OLD.source_path
  OR NEW.created_at_ms IS NOT OLD.created_at_ms
BEGIN SELECT RAISE(ABORT, 'an import identity is immutable'); END;
CREATE TRIGGER import_sessions_transition
BEFORE UPDATE OF state ON import_sessions
WHEN NEW.state IS NOT OLD.state
 AND NOT ((OLD.state = 'previewed' AND NEW.state IN ('staged','cancelled'))
          OR (OLD.state = 'staged' AND NEW.state IN ('committed','cancelled'))
          OR (OLD.state = 'committed' AND NEW.state = 'removed'))
BEGIN SELECT RAISE(ABORT, 'import sessions move previewed -> staged -> committed -> removed'); END;

-- 4F §1-3: a DesignArtifact revision per plan node and its DesignGate decision.
CREATE TABLE design_approvals (
  plan_id TEXT NOT NULL,
  node_id TEXT NOT NULL,
  revision INTEGER NOT NULL CHECK (revision >= 1),
  artifact_kind TEXT CONSTRAINT design_approvals_artifact_kind
    CHECK (artifact_kind IS NULL OR artifact_kind IN ('akort_design','external_fig')),
  artifact_ref TEXT,
  content_digest TEXT CONSTRAINT design_approvals_digest_len
    CHECK (content_digest IS NULL OR length(CAST(content_digest AS BLOB)) BETWEEN 1 AND 128),
  gate_state TEXT NOT NULL CONSTRAINT design_approvals_gate_state
    CHECK (gate_state IN ('pending','approved','revise','waived')),
  approver TEXT,
  decided_at_ms INTEGER,
  waiver_reason TEXT CHECK (waiver_reason IS NULL OR length(CAST(waiver_reason AS BLOB)) BETWEEN 1 AND 1024),
  created_at_ms INTEGER NOT NULL,
  PRIMARY KEY (plan_id, node_id, revision),
  CONSTRAINT design_approvals_artifact_ref CHECK ((artifact_kind IS NULL) = (artifact_ref IS NULL)),
  CONSTRAINT design_approvals_digest CHECK ((artifact_kind IS NULL) = (content_digest IS NULL)),
  CONSTRAINT design_approvals_needs_artifact CHECK (gate_state = 'waived' OR artifact_kind IS NOT NULL),
  CONSTRAINT design_approvals_native_ext
    CHECK (artifact_kind IS NOT 'akort_design' OR artifact_ref GLOB '*[^/].akd'
      OR artifact_ref GLOB '*[^/].akdesign' OR artifact_ref GLOB '*[^/].fig'),
  CONSTRAINT design_approvals_approver CHECK ((gate_state = 'pending') = (approver IS NULL)),
  CONSTRAINT design_approvals_decided_at CHECK ((gate_state = 'pending') = (decided_at_ms IS NULL)),
  CONSTRAINT design_approvals_waiver CHECK ((gate_state = 'waived') = (waiver_reason IS NOT NULL))
);
-- A revision starts pending on its artifact, or as an Owner skip waiver that has none.
CREATE TRIGGER design_approvals_insert_initial
BEFORE INSERT ON design_approvals WHEN NEW.gate_state NOT IN ('pending','waived')
BEGIN SELECT RAISE(ABORT, 'a design revision starts pending or waived'); END;
CREATE TRIGGER design_approvals_artifact_immutable
BEFORE UPDATE ON design_approvals
WHEN NEW.plan_id IS NOT OLD.plan_id OR NEW.node_id IS NOT OLD.node_id OR NEW.revision IS NOT OLD.revision
  OR NEW.artifact_kind IS NOT OLD.artifact_kind OR NEW.artifact_ref IS NOT OLD.artifact_ref
  OR NEW.content_digest IS NOT OLD.content_digest OR NEW.created_at_ms IS NOT OLD.created_at_ms
BEGIN SELECT RAISE(ABORT, 'a design revision is immutable; record a new revision'); END;
CREATE TRIGGER design_approvals_decision_final
BEFORE UPDATE ON design_approvals
WHEN OLD.gate_state <> 'pending'
BEGIN SELECT RAISE(ABORT, 'a design gate decision is final'); END;

-- 4E §3: per-call browser binding; a changed tab, frame or document never inherits a grant.
CREATE TABLE browser_tab_policies (
  binding_id TEXT NOT NULL PRIMARY KEY,
  actor TEXT NOT NULL,
  mission_id TEXT NOT NULL,
  profile_id TEXT NOT NULL,
  tab_id TEXT NOT NULL,
  frame_id TEXT NOT NULL,
  document_id TEXT NOT NULL,
  origin TEXT NOT NULL,
  attachment TEXT NOT NULL CONSTRAINT browser_tab_policies_attachment
    CHECK (attachment IN ('akort_tab_group','user_attached')),
  external_origin_approval TEXT NOT NULL CONSTRAINT browser_tab_policies_approval
    CHECK (external_origin_approval IN ('not_required','pending','approved','denied')),
  created_at_ms INTEGER NOT NULL,
  revoked_at_ms INTEGER
);
CREATE UNIQUE INDEX browser_tab_policies_active_idx
  ON browser_tab_policies (actor, mission_id, profile_id, tab_id, frame_id, document_id, origin)
  WHERE revoked_at_ms IS NULL;
CREATE TRIGGER browser_tab_policies_insert_initial
BEFORE INSERT ON browser_tab_policies
WHEN NEW.revoked_at_ms IS NOT NULL OR NEW.external_origin_approval NOT IN ('not_required','pending')
BEGIN SELECT RAISE(ABORT, 'a browser binding starts live and undecided'); END;
CREATE TRIGGER browser_tab_policies_binding_immutable
BEFORE UPDATE ON browser_tab_policies
WHEN NEW.binding_id IS NOT OLD.binding_id OR NEW.actor IS NOT OLD.actor
  OR NEW.mission_id IS NOT OLD.mission_id OR NEW.profile_id IS NOT OLD.profile_id
  OR NEW.tab_id IS NOT OLD.tab_id OR NEW.frame_id IS NOT OLD.frame_id
  OR NEW.document_id IS NOT OLD.document_id OR NEW.origin IS NOT OLD.origin
  OR NEW.attachment IS NOT OLD.attachment OR NEW.created_at_ms IS NOT OLD.created_at_ms
BEGIN SELECT RAISE(ABORT, 'a browser binding is immutable; revoke and bind again'); END;
CREATE TRIGGER browser_tab_policies_revocation_final
BEFORE UPDATE ON browser_tab_policies
WHEN OLD.revoked_at_ms IS NOT NULL
BEGIN SELECT RAISE(ABORT, 'a revoked browser binding is final'); END;
CREATE TRIGGER browser_tab_policies_approval_transition
BEFORE UPDATE OF external_origin_approval ON browser_tab_policies
WHEN NEW.external_origin_approval IS NOT OLD.external_origin_approval
 AND NOT (OLD.external_origin_approval = 'pending' AND NEW.external_origin_approval IN ('approved','denied'))
BEGIN SELECT RAISE(ABORT, 'external origin approval moves pending -> approved|denied only'); END;

-- F165: the red-before-green witness, one immutable row per lane attempt.
CREATE TABLE lane_completion_witnesses (
  plan_id TEXT NOT NULL,
  node_id TEXT NOT NULL,
  attempt INTEGER NOT NULL CHECK (attempt >= 1),
  test_command TEXT NOT NULL CHECK (length(CAST(test_command AS BLOB)) BETWEEN 1 AND 4096),
  test_ids TEXT NOT NULL CONSTRAINT lane_completion_witnesses_test_ids
    CHECK (json_valid(test_ids) AND json_type(test_ids) = 'array' AND length(CAST(test_ids AS BLOB)) <= 65536),
  red_at_sha TEXT NOT NULL CONSTRAINT lane_completion_witnesses_red_sha
    CHECK (length(red_at_sha) IN (40,64) AND red_at_sha NOT GLOB '*[^0-9a-f]*'),
  red_exit_code INTEGER NOT NULL CONSTRAINT lane_completion_witnesses_red_exit CHECK (red_exit_code <> 0),
  red_output_digest TEXT NOT NULL CONSTRAINT lane_completion_witnesses_red_digest
    CHECK (length(CAST(red_output_digest AS BLOB)) BETWEEN 1 AND 128),
  red_excerpt TEXT NOT NULL CONSTRAINT lane_completion_witnesses_red_excerpt
    CHECK (length(CAST(red_excerpt AS BLOB)) <= 4096),
  green_at_sha TEXT NOT NULL CHECK (length(green_at_sha) IN (40,64) AND green_at_sha NOT GLOB '*[^0-9a-f]*'),
  green_exit_code INTEGER NOT NULL CONSTRAINT lane_completion_witnesses_green_exit CHECK (green_exit_code = 0),
  green_output_digest TEXT NOT NULL CHECK (length(CAST(green_output_digest AS BLOB)) BETWEEN 1 AND 128),
  green_excerpt TEXT NOT NULL CONSTRAINT lane_completion_witnesses_green_excerpt
    CHECK (length(CAST(green_excerpt AS BLOB)) <= 4096),
  head_sha TEXT NOT NULL CHECK (length(head_sha) IN (40,64) AND head_sha NOT GLOB '*[^0-9a-f]*'),
  diffstat TEXT NOT NULL CHECK (length(CAST(diffstat AS BLOB)) <= 16384),
  tests_passed INTEGER NOT NULL CHECK (tests_passed >= 0),
  tests_failed INTEGER NOT NULL CHECK (tests_failed >= 0),
  recorded_at INTEGER NOT NULL,
  PRIMARY KEY (plan_id, node_id, attempt)
);
CREATE TRIGGER lane_completion_witnesses_test_ids_are_strings
BEFORE INSERT ON lane_completion_witnesses
WHEN json_valid(NEW.test_ids) AND json_type(NEW.test_ids) = 'array'
 AND EXISTS (SELECT 1 FROM json_each(NEW.test_ids) WHERE type <> 'text')
BEGIN SELECT RAISE(ABORT, 'test_ids is a JSON array of strings'); END;
CREATE TRIGGER lane_completion_witnesses_immutable
BEFORE UPDATE ON lane_completion_witnesses
BEGIN SELECT RAISE(ABORT, 'a lane completion witness is immutable'); END;

-- REPLACE deletes a conflicting row without firing delete triggers (recursive_triggers is off), so no key may be reused.
CREATE TRIGGER thread_read_grants_never_replaced
BEFORE INSERT ON thread_read_grants
WHEN EXISTS (SELECT 1 FROM thread_read_grants WHERE grant_id = NEW.grant_id
             OR (revoked_at_ms IS NULL AND grantee_kind = NEW.grantee_kind
                 AND grantee_id = NEW.grantee_id AND target_thread_id = NEW.target_thread_id))
BEGIN SELECT RAISE(ABORT, 'thread_read_grants rows are never replaced'); END;
CREATE TRIGGER account_sources_never_replaced
BEFORE INSERT ON account_sources
WHEN EXISTS (SELECT 1 FROM account_sources WHERE account_id = NEW.account_id
             OR (NEW.enabled = 1 AND enabled = 1 AND provider = NEW.provider
                 AND provider_account_id = NEW.provider_account_id))
BEGIN SELECT RAISE(ABORT, 'account_sources rows are never replaced'); END;
CREATE TRIGGER account_sources_enable_never_replaces
BEFORE UPDATE OF enabled, provider, provider_account_id ON account_sources
WHEN NEW.enabled = 1 AND EXISTS (SELECT 1 FROM account_sources WHERE account_id <> OLD.account_id
  AND enabled = 1 AND provider = NEW.provider AND provider_account_id = NEW.provider_account_id)
BEGIN SELECT RAISE(ABORT, 'account_sources rows are never replaced'); END;
CREATE TRIGGER model_approval_policies_never_replaced
BEFORE INSERT ON model_approval_policies
WHEN EXISTS (SELECT 1 FROM model_approval_policies WHERE role = NEW.role AND model = NEW.model)
BEGIN SELECT RAISE(ABORT, 'model_approval_policies rows are never replaced'); END;
CREATE TRIGGER model_approval_bindings_never_replaced
BEFORE INSERT ON model_approval_bindings
WHEN EXISTS (SELECT 1 FROM model_approval_bindings WHERE approval_id = NEW.approval_id
             OR (state IN ('pending','approved') AND role = NEW.role AND route_spec = NEW.route_spec
                 AND selected_model = NEW.selected_model AND reasoning_effort = NEW.reasoning_effort
                 AND account_id = NEW.account_id AND account_generation = NEW.account_generation
                 AND policy_revision = NEW.policy_revision))
BEGIN SELECT RAISE(ABORT, 'model_approval_bindings rows are never replaced'); END;
CREATE TRIGGER update_activations_never_replaced
BEFORE INSERT ON update_activations
WHEN EXISTS (SELECT 1 FROM update_activations WHERE update_id = NEW.update_id)
BEGIN SELECT RAISE(ABORT, 'update_activations rows are never replaced'); END;
CREATE TRIGGER update_resume_list_never_replaced
BEFORE INSERT ON update_resume_list
WHEN EXISTS (SELECT 1 FROM update_resume_list WHERE update_id = NEW.update_id AND agent_id = NEW.agent_id)
BEGIN SELECT RAISE(ABORT, 'update_resume_list rows are never replaced'); END;
CREATE TRIGGER rotation_attempts_never_replaced
BEFORE INSERT ON rotation_attempts
WHEN EXISTS (SELECT 1 FROM rotation_attempts WHERE attempt_id = NEW.attempt_id)
BEGIN SELECT RAISE(ABORT, 'rotation_attempts rows are never replaced'); END;
CREATE TRIGGER import_sessions_never_replaced
BEFORE INSERT ON import_sessions
WHEN EXISTS (SELECT 1 FROM import_sessions WHERE import_id = NEW.import_id)
BEGIN SELECT RAISE(ABORT, 'import_sessions rows are never replaced'); END;
CREATE TRIGGER design_approvals_never_replaced
BEFORE INSERT ON design_approvals
WHEN EXISTS (SELECT 1 FROM design_approvals
             WHERE plan_id = NEW.plan_id AND node_id = NEW.node_id AND revision = NEW.revision)
BEGIN SELECT RAISE(ABORT, 'design_approvals rows are never replaced'); END;
CREATE TRIGGER browser_tab_policies_never_replaced
BEFORE INSERT ON browser_tab_policies
WHEN EXISTS (SELECT 1 FROM browser_tab_policies WHERE binding_id = NEW.binding_id
             OR (revoked_at_ms IS NULL AND actor = NEW.actor AND mission_id = NEW.mission_id
                 AND profile_id = NEW.profile_id AND tab_id = NEW.tab_id AND frame_id = NEW.frame_id
                 AND document_id = NEW.document_id AND origin = NEW.origin))
BEGIN SELECT RAISE(ABORT, 'browser_tab_policies rows are never replaced'); END;
CREATE TRIGGER lane_completion_witnesses_never_replaced
BEFORE INSERT ON lane_completion_witnesses
WHEN EXISTS (SELECT 1 FROM lane_completion_witnesses
             WHERE plan_id = NEW.plan_id AND node_id = NEW.node_id AND attempt = NEW.attempt)
BEGIN SELECT RAISE(ABORT, 'lane_completion_witnesses rows are never replaced'); END;
