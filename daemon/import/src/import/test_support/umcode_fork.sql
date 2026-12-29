-- SPDX-License-Identifier: AGPL-3.0-only
-- Umcode fork/orchestration.sqlite at user_version 25: the tables an import reads.
PRAGMA user_version = 25;
CREATE TABLE fork_orch_roles (
  slug           TEXT PRIMARY KEY CHECK (length(slug) BETWEEN 2 AND 40 AND slug GLOB '[a-z]*' AND slug NOT GLOB '*[^a-z0-9-]*'),
  label          TEXT NOT NULL CHECK (length(label) BETWEEN 1 AND 40),
  kind           TEXT NOT NULL CHECK (kind IN ('core','preset','custom')),
  glyph          TEXT NOT NULL,
  tint           TEXT NOT NULL,
  inherits_from  TEXT CHECK (inherits_from IN ('implementer','speccer','reviewer')),
  upstream_role  TEXT NOT NULL CHECK (upstream_role IN ('implementation','research','review','design','test','general')),
  chain_json     TEXT NOT NULL DEFAULT '[]',
  max_concurrent INTEGER CHECK (max_concurrent IS NULL OR max_concurrent BETWEEN 1 AND 64),
  pool_name      TEXT CHECK (pool_name IS NULL OR (length(pool_name) BETWEEN 1 AND 32 AND pool_name GLOB '[a-z0-9_-]*' AND pool_name NOT GLOB '*[^a-z0-9_-]*')),
  sort_key       INTEGER NOT NULL,
  revision       INTEGER NOT NULL,
  updated_at     TEXT NOT NULL, can_delegate INTEGER NOT NULL DEFAULT 0 CHECK (can_delegate IN (0,1)), batch_completions INTEGER NOT NULL DEFAULT 0 CHECK (batch_completions IN (0,1)), owned_by TEXT REFERENCES fork_orch_roles (slug),
  CHECK (kind = 'custom' OR ((kind = 'core') = (inherits_from IS NULL)))
);
CREATE TABLE fork_orch_reservations (
  id               TEXT PRIMARY KEY,
  root_thread_id   TEXT NOT NULL,
  parent_thread_id TEXT NOT NULL,
  kind             TEXT NOT NULL CHECK (kind IN ('local_delegate','remote_delegate','script_attempt')),
  request_key      TEXT NOT NULL,
  request_namespace TEXT,
  client_request_id TEXT,
  environment_id   TEXT,
  state            TEXT NOT NULL CHECK (state IN ('reserved','bound','released')),
  lease_until      TEXT,
  task_id          TEXT,
  child_thread_id  TEXT,
  child_run_id     TEXT,
  role_slug        TEXT,
  role_source      TEXT,
  route_json       TEXT,
  release_reason   TEXT CHECK (release_reason IN ('refused','failed','interrupted','replayed','abandoned','terminal','stopped','held','lease_expired','cancelling')),
  created_at       TEXT NOT NULL,
  updated_at       TEXT NOT NULL, review_subject TEXT, exclusive_resource TEXT
  CHECK (exclusive_resource IS NULL OR (length(exclusive_resource) BETWEEN 1 AND 48 AND exclusive_resource NOT GLOB '*[^a-z0-9._:-]*')),
  UNIQUE (kind, request_key),
  CHECK (kind = 'script_attempt' OR (request_namespace IS NOT NULL AND client_request_id IS NOT NULL)),
  CHECK ((kind = 'remote_delegate') = (environment_id IS NOT NULL))
);
CREATE INDEX fork_orch_reservations_live ON fork_orch_reservations (root_thread_id) WHERE state <> 'released';
CREATE UNIQUE INDEX fork_orch_reservations_live_resource ON fork_orch_reservations (root_thread_id, exclusive_resource)
WHERE exclusive_resource IS NOT NULL AND state <> 'released';
CREATE TABLE fork_orch_members (
  thread_id        TEXT PRIMARY KEY,
  root_thread_id   TEXT NOT NULL,
  parent_thread_id TEXT NOT NULL,
  depth            INTEGER NOT NULL CHECK (depth BETWEEN 1 AND 64),
  kind             TEXT NOT NULL CHECK (kind IN ('subagent','script_worker')),
  task_id          TEXT,
  script_run_id    TEXT,
  call_name        TEXT,
  attempt          INTEGER,
  child_run_id     TEXT,
  reservation_id   TEXT,
  role_slug        TEXT CHECK (role_slug IS NULL OR (length(role_slug) BETWEEN 2 AND 40 AND role_slug GLOB '[a-z]*' AND role_slug NOT GLOB '*[^a-z0-9-]*')),
  role_source      TEXT CHECK (role_source IN ('delegate_role','orch_delegate','script_opt')),
  route_json       TEXT,
  source           TEXT NOT NULL CHECK (source IN ('delegate','follower','fallback','boot','grandfather')),
  created_at       TEXT NOT NULL,
  ended_at         TEXT,
  deleted_at       TEXT, review_subject TEXT,
  CHECK ((role_slug IS NULL) = (role_source IS NULL)),
  CHECK (deleted_at IS NULL OR ended_at IS NOT NULL),
  CHECK ((kind = 'script_worker') = (script_run_id IS NOT NULL AND call_name IS NOT NULL AND attempt IS NOT NULL))
);
CREATE INDEX fork_orch_members_root ON fork_orch_members (root_thread_id);
CREATE INDEX fork_orch_members_parent ON fork_orch_members (parent_thread_id);
CREATE UNIQUE INDEX fork_orch_members_task ON fork_orch_members (task_id) WHERE task_id IS NOT NULL;
CREATE INDEX fork_orch_members_child_run ON fork_orch_members (child_run_id) WHERE child_run_id IS NOT NULL;
CREATE TABLE fork_orch_todos (
  thread_id        TEXT NOT NULL,
  id               TEXT NOT NULL CHECK (id GLOB '[a-z0-9]*' AND length(id) <= 48),
  title            TEXT NOT NULL,
  status           TEXT NOT NULL CHECK (status IN ('pending','in_progress','done','dropped')),
  front_state      TEXT CHECK (front_state IN ('parked','needs_owner')),
  why              TEXT,
  unpark_condition TEXT,
  done_condition   TEXT,
  ref              TEXT,
  owner_thread_id  TEXT,
  origin_thread_id TEXT NOT NULL,
  checklist_json   TEXT NOT NULL DEFAULT '[]',
  journal_json     TEXT NOT NULL DEFAULT '[]',
  sort_key         INTEGER NOT NULL,
  revision         INTEGER NOT NULL,
  created_at       TEXT NOT NULL,
  updated_at       TEXT NOT NULL,
  closed_at        TEXT,
  closed_by        TEXT CHECK (closed_by IN ('agent','owner','system')),
  close_reason     TEXT,
  last_front_state TEXT CHECK (last_front_state IN ('parked','needs_owner')),
  handed_up_from   TEXT,
  PRIMARY KEY (thread_id, id),
  CHECK (front_state IS NULL OR (why IS NOT NULL AND unpark_condition IS NOT NULL)),
  CHECK (front_state IS NULL OR status IN ('pending','in_progress')),
  CHECK ((status IN ('done','dropped')) = (closed_at IS NOT NULL)),
  CHECK ((closed_at IS NULL) = (closed_by IS NULL))
);
CREATE INDEX fork_orch_todos_open ON fork_orch_todos (thread_id, sort_key) WHERE status IN ('pending','in_progress');
CREATE INDEX fork_orch_todos_owner ON fork_orch_todos (owner_thread_id) WHERE owner_thread_id IS NOT NULL AND status IN ('pending','in_progress');
CREATE TABLE fork_orch_plans (
  plan_id         TEXT PRIMARY KEY CHECK (plan_id GLOB 'plan_*' AND length(plan_id) <= 40),
  root_thread_id  TEXT NOT NULL,
  title           TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 80),
  state           TEXT NOT NULL CHECK (state IN ('active','archived')),
  archive_reason  TEXT CHECK (archive_reason IN ('agent_replace','owner_archive','root_deleted')),
  policy_json     TEXT NOT NULL DEFAULT '{"rules":[],"builtins":[]}' CHECK (length(policy_json) <= 60000),
  policy_revision INTEGER NOT NULL DEFAULT 1,
  next_finding    INTEGER NOT NULL DEFAULT 1,
  next_decision   INTEGER NOT NULL DEFAULT 1,
  revision        INTEGER NOT NULL,
  created_by      TEXT NOT NULL,
  created_at      TEXT NOT NULL,
  updated_at      TEXT NOT NULL,
  archived_at     TEXT, workspace_path TEXT
  CHECK (workspace_path IS NULL OR length(workspace_path) BETWEEN 1 AND 1024), workspace_common_dir TEXT
  CHECK (workspace_common_dir IS NULL OR length(workspace_common_dir) BETWEEN 1 AND 1024), ambient_json TEXT NOT NULL DEFAULT '[]'
  CHECK (length(ambient_json) <= 4000), structural_revision INTEGER NOT NULL DEFAULT 1, review_state TEXT NOT NULL DEFAULT 'unreviewed'
  CHECK (review_state IN ('unreviewed', 'in_review', 'approved', 'owner_approved')), review_revision INTEGER, review_generation INTEGER NOT NULL DEFAULT 0, reviewer_thread_id TEXT
  CHECK (reviewer_thread_id IS NULL OR length(CAST(reviewer_thread_id AS BLOB)) <= 4096), review_reason TEXT
  CHECK (review_reason IS NULL OR review_reason IN ('rejected', 'changed', 'revoked')), review_note TEXT
  CHECK (review_note IS NULL OR length(review_note) <= 1000), reviewed_at TEXT, compacted_count INTEGER NOT NULL DEFAULT 0,
  CHECK ((state = 'archived') = (archived_at IS NOT NULL)),
  CHECK ((state = 'archived') = (archive_reason IS NOT NULL))
);
CREATE UNIQUE INDEX fork_orch_plans_active ON fork_orch_plans (root_thread_id) WHERE state = 'active';
CREATE TABLE fork_orch_plan_stamps (
  plan_id           TEXT NOT NULL,
  node_id           TEXT NOT NULL,
  stamp_id          INTEGER NOT NULL,
  launch_attempt_id TEXT NOT NULL,
  worktree_path     TEXT NOT NULL,
  base_commit_sha   TEXT NOT NULL,
  verified_head_sha TEXT NOT NULL,
  diff_hash         TEXT NOT NULL CHECK (length(diff_hash) = 64 AND diff_hash NOT GLOB '*[^0-9a-f]*'),
  policy_revision   INTEGER NOT NULL,
  changed_count     INTEGER NOT NULL,
  stats_json        TEXT NOT NULL CHECK (length(stats_json) <= 2000),
  verified_by       TEXT NOT NULL,
  verified_at       TEXT NOT NULL, evidence_kind TEXT NOT NULL DEFAULT 'commit'
  CHECK (evidence_kind IN ('commit','tree')), base_tree TEXT, verified_commit_sha TEXT,
  PRIMARY KEY (plan_id, node_id, stamp_id),
  UNIQUE (plan_id, node_id, launch_attempt_id, verified_head_sha, policy_revision),
  FOREIGN KEY (plan_id, node_id) REFERENCES fork_orch_plan_nodes (plan_id, node_id)
) WITHOUT ROWID;
CREATE TABLE "fork_orch_plan_nodes" (
  plan_id              TEXT NOT NULL REFERENCES fork_orch_plans (plan_id),
  node_id              TEXT NOT NULL CHECK (node_id GLOB '[a-z0-9]*' AND node_id NOT GLOB '*[^a-z0-9-]*' AND length(node_id) <= 48),
  title                TEXT NOT NULL CHECK (length(title) BETWEEN 1 AND 80),
  kind                 TEXT NOT NULL CHECK (kind IN ('seam','lane','build','review','decision','hotfix','milestone')),
  status               TEXT NOT NULL CHECK (status IN ('pending','running','done','failed','blocked')),
  allow_empty          INTEGER NOT NULL DEFAULT 0 CHECK (allow_empty IN (0,1)),
  owned_json           TEXT NOT NULL DEFAULT '[]' CHECK (length(owned_json) <= 24000),
  produces_json        TEXT NOT NULL DEFAULT '[]' CHECK (length(produces_json) <= 6000),
  consumes_json        TEXT NOT NULL DEFAULT '[]' CHECK (length(consumes_json) <= 6000),
  launch_attempt_id    TEXT CHECK (launch_attempt_id IS NULL OR (launch_attempt_id GLOB 'la_*' AND length(launch_attempt_id) <= 40)),
  launch_count         INTEGER NOT NULL DEFAULT 0 CHECK (launch_count BETWEEN 0 AND 20),
  dispatch_command_id  TEXT CHECK (dispatch_command_id IS NULL OR length(dispatch_command_id) <= 400),
  client_request_alias TEXT CHECK (client_request_alias IS NULL OR length(client_request_alias) <= 256),
  dispatch_epoch       INTEGER NOT NULL DEFAULT 0,
  claimed_at           TEXT,
  claim_root_head      TEXT CHECK (claim_root_head IS NULL OR (length(claim_root_head) IN (40,64) AND claim_root_head NOT GLOB '*[^0-9a-f]*')),
  thread_id            TEXT,
  task_id              TEXT,
  worktree_path        TEXT CHECK (worktree_path IS NULL OR length(worktree_path) <= 1024),
  base_commit_sha      TEXT CHECK (base_commit_sha IS NULL OR (length(base_commit_sha) IN (40,64) AND base_commit_sha NOT GLOB '*[^0-9a-f]*')),
  base_source          TEXT CHECK (base_source IN ('prepared','manual','unknown')),
  stamp_id             INTEGER,
  verified_head_sha    TEXT CHECK (verified_head_sha IS NULL OR (length(verified_head_sha) IN (40,64) AND verified_head_sha NOT GLOB '*[^0-9a-f]*')),
  artifact_path        TEXT CHECK (artifact_path IS NULL OR length(artifact_path) <= 100),
  notes                TEXT CHECK (notes IS NULL OR length(notes) <= 1000),
  sort_key             INTEGER NOT NULL,
  revision             INTEGER NOT NULL,
  created_at           TEXT NOT NULL,
  updated_at           TEXT NOT NULL,
  started_at           TEXT,
  finished_at          TEXT,
  last_thread_id       TEXT,
  last_head            TEXT,
  done_via             TEXT CHECK (done_via IS NULL OR done_via IN ('verify','report','direct','decision')),
  attested_sha         TEXT CHECK (attested_sha IS NULL OR (length(attested_sha) IN (40,64) AND attested_sha NOT GLOB '*[^0-9a-f]*')),
  review_slot          TEXT CHECK (review_slot IS NULL OR (length(review_slot) BETWEEN 1 AND 48 AND review_slot NOT GLOB '*[^a-z0-9._:-]*')),
  reuse_thread_id      TEXT,
  base_tree            TEXT CHECK (base_tree IS NULL OR (length(base_tree) IN (40,64) AND base_tree NOT GLOB '*[^0-9a-f]*')),
  spec                 TEXT CHECK (spec IS NULL OR length(spec) <= 1000),
  exclusive_resource   TEXT CHECK (exclusive_resource IS NULL OR (length(exclusive_resource) BETWEEN 1 AND 48 AND exclusive_resource NOT GLOB '*[^a-z0-9._:-]*')),
  review_pending       INTEGER NOT NULL DEFAULT 0 CHECK (review_pending IN (0, 1)),
  compacted_into       TEXT,
  PRIMARY KEY (plan_id, node_id),
  FOREIGN KEY (plan_id, node_id, stamp_id) REFERENCES fork_orch_plan_stamps (plan_id, node_id, stamp_id),
  CHECK (kind NOT IN ('review','decision','milestone') OR owned_json = '[]'),
  CHECK (kind <> 'decision' OR (status IN ('pending','done') AND launch_attempt_id IS NULL AND thread_id IS NULL)),
  CHECK (kind <> 'milestone' OR (launch_attempt_id IS NULL AND thread_id IS NULL AND produces_json = '[]' AND consumes_json = '[]')),
  CHECK (compacted_into IS NULL OR (status = 'done' AND kind <> 'milestone')),
  CHECK (status <> 'running' OR launch_attempt_id IS NOT NULL),
  CHECK ((launch_attempt_id IS NULL) = (claimed_at IS NULL)),
  CHECK (launch_attempt_id IS NULL OR status IN ('running','done','failed','blocked')),
  CHECK (
    (base_source IS NULL AND base_commit_sha IS NULL)
    OR (base_source = 'unknown' AND base_commit_sha IS NULL)
    OR (base_source IN ('prepared','manual') AND base_commit_sha IS NOT NULL)
  ),
  CHECK ((stamp_id IS NULL) = (verified_head_sha IS NULL))
);
CREATE INDEX fork_orch_plan_nodes_running ON fork_orch_plan_nodes (plan_id) WHERE status = 'running';
CREATE INDEX fork_orch_plan_nodes_thread ON fork_orch_plan_nodes (thread_id) WHERE thread_id IS NOT NULL;
CREATE UNIQUE INDEX fork_orch_plan_nodes_running_slot ON fork_orch_plan_nodes (plan_id, review_slot)
WHERE review_slot IS NOT NULL AND status = 'running';
CREATE UNIQUE INDEX fork_orch_plan_nodes_running_resource ON fork_orch_plan_nodes (plan_id, exclusive_resource)
WHERE exclusive_resource IS NOT NULL AND status = 'running';
CREATE UNIQUE INDEX fork_orch_plan_nodes_milestone ON fork_orch_plan_nodes (plan_id) WHERE kind = 'milestone';
CREATE INDEX fork_orch_plan_nodes_live ON fork_orch_plan_nodes (plan_id) WHERE compacted_into IS NULL;
CREATE TABLE fork_orch_plan_edges (
  plan_id    TEXT NOT NULL,
  node_id    TEXT NOT NULL,
  depends_on TEXT NOT NULL,
  PRIMARY KEY (plan_id, node_id, depends_on),
  FOREIGN KEY (plan_id, node_id) REFERENCES fork_orch_plan_nodes (plan_id, node_id),
  FOREIGN KEY (plan_id, depends_on) REFERENCES fork_orch_plan_nodes (plan_id, node_id),
  CHECK (node_id <> depends_on)
) WITHOUT ROWID;
CREATE INDEX fork_orch_plan_edges_target ON fork_orch_plan_edges (plan_id, depends_on);
CREATE TABLE "fork_orch_plan_decisions" (
  plan_id                TEXT NOT NULL REFERENCES fork_orch_plans (plan_id),
  decision_id            TEXT NOT NULL CHECK (decision_id GLOB 'D[1-9]*' AND decision_id NOT GLOB 'D*[^0-9]*' AND length(decision_id) <= 6),
  node_id                TEXT NOT NULL,
  question               TEXT NOT NULL CHECK (length(question) BETWEEN 1 AND 800),
  options_json           TEXT NOT NULL DEFAULT '[]' CHECK (length(options_json) <= 6400),
  linked_json            TEXT NOT NULL DEFAULT '[]' CHECK (length(linked_json) <= 200),
  status                 TEXT NOT NULL CHECK (status IN ('pending','resolved')),
  answer                 TEXT CHECK (answer IS NULL OR length(answer) BETWEEN 1 AND 2000),
  option_id              TEXT,
  deferred_json          TEXT NOT NULL DEFAULT '[]',
  resolved_by            TEXT,
  resolved_at            TEXT,
  created_by             TEXT NOT NULL,
  revision               INTEGER NOT NULL,
  created_at             TEXT NOT NULL,
  updated_at             TEXT NOT NULL,
  context                TEXT CHECK (context IS NULL OR length(context) <= 1200),
  supersedes_decision_id TEXT,
  PRIMARY KEY (plan_id, decision_id),
  UNIQUE (plan_id, node_id),
  FOREIGN KEY (plan_id, node_id) REFERENCES fork_orch_plan_nodes (plan_id, node_id),
  FOREIGN KEY (plan_id, supersedes_decision_id) REFERENCES fork_orch_plan_decisions (plan_id, decision_id),
  CHECK ((status = 'resolved') = (answer IS NOT NULL AND resolved_by IS NOT NULL AND resolved_at IS NOT NULL)),
  CHECK (status = 'resolved' OR (option_id IS NULL AND deferred_json = '[]')),
  CHECK (supersedes_decision_id IS NULL OR supersedes_decision_id <> decision_id)
);
CREATE INDEX fork_orch_plan_decisions_pending ON fork_orch_plan_decisions (plan_id) WHERE status = 'pending';
CREATE TABLE fork_orch_plan_findings (
  plan_id      TEXT NOT NULL REFERENCES fork_orch_plans (plan_id),
  finding_id   TEXT NOT NULL CHECK (finding_id GLOB 'F[1-9]*' AND finding_id NOT GLOB 'F*[^0-9]*' AND length(finding_id) <= 6),
  source       TEXT NOT NULL CHECK (length(source) BETWEEN 1 AND 40 AND source NOT GLOB '*[^a-z0-9._:-]*'),
  severity     TEXT NOT NULL CHECK (severity IN ('P0','P1','P2','info')),
  summary      TEXT NOT NULL CHECK (length(summary) BETWEEN 1 AND 120),
  node_id      TEXT,
  status       TEXT NOT NULL CHECK (status IN ('open','assigned','verified_closed','owner_deferred')),
  deferred_by  TEXT,
  note         TEXT CHECK (note IS NULL OR length(note) <= 1000),
  created_by   TEXT NOT NULL,
  closed_by    TEXT,
  revision     INTEGER NOT NULL,
  created_at   TEXT NOT NULL,
  updated_at   TEXT NOT NULL,
  PRIMARY KEY (plan_id, finding_id),
  FOREIGN KEY (plan_id, node_id) REFERENCES fork_orch_plan_nodes (plan_id, node_id),
  FOREIGN KEY (plan_id, deferred_by) REFERENCES fork_orch_plan_decisions (plan_id, decision_id),
  CHECK (status <> 'assigned' OR node_id IS NOT NULL),
  CHECK ((status = 'owner_deferred') = (deferred_by IS NOT NULL)),
  CHECK (status <> 'verified_closed' OR (note IS NOT NULL AND closed_by IS NOT NULL))
);
CREATE INDEX fork_orch_plan_findings_open ON fork_orch_plan_findings (plan_id, node_id) WHERE status IN ('open','assigned');
CREATE INDEX fork_orch_plan_findings_deferred ON fork_orch_plan_findings (plan_id, deferred_by) WHERE deferred_by IS NOT NULL;
CREATE INDEX fork_orch_plan_findings_active
ON fork_orch_plan_findings (plan_id, CAST(substr(finding_id, 2) AS INTEGER) ASC)
WHERE status IN ('open', 'assigned');
CREATE INDEX fork_orch_plan_findings_closed_node
ON fork_orch_plan_findings (plan_id, node_id, CAST(substr(finding_id, 2) AS INTEGER) DESC)
WHERE status NOT IN ('open', 'assigned');
