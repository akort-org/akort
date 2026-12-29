-- SPDX-License-Identifier: AGPL-3.0-only
-- Umcode statev2.sqlite after migration 128: the tables an import reads.
CREATE TABLE projection_projects (
  project_id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  workspace_root TEXT NOT NULL,
  scripts_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  deleted_at TEXT
, default_model_selection_json TEXT, default_thread_env_mode TEXT, favicon_path TEXT, auto_pull INTEGER NOT NULL DEFAULT 0, project_icon_json TEXT, pinned_at TEXT, archived_at TEXT, has_custom_title INTEGER NOT NULL DEFAULT 0, tracked_folders_json TEXT NOT NULL DEFAULT '[]');
CREATE INDEX idx_projection_projects_updated_at
ON projection_projects(updated_at);
CREATE INDEX idx_projection_projects_workspace_root_deleted_at
ON projection_projects(workspace_root, deleted_at);
CREATE TABLE projection_threads (
  thread_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  title TEXT NOT NULL,
  branch TEXT,
  worktree_path TEXT,
  latest_turn_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  deleted_at TEXT
, runtime_mode TEXT NOT NULL DEFAULT 'full-access', interaction_mode TEXT NOT NULL DEFAULT 'default', model_selection_json TEXT, archived_at TEXT, latest_user_message_at TEXT, pending_approval_count INTEGER NOT NULL DEFAULT 0, pending_user_input_count INTEGER NOT NULL DEFAULT 0, has_actionable_proposed_plan INTEGER NOT NULL DEFAULT 0, settled_override TEXT, settled_at TEXT, snoozed_until TEXT, snoozed_at TEXT, title_regeneration_request_id TEXT, title_regeneration_started_at TEXT, pinned_at TEXT, pin_order_key TEXT, linked_pull_request_json TEXT, unsettled_at TEXT, branch_pull_request_json TEXT, active_order_key TEXT, title_state_json TEXT, auto_settle_disabled_at TEXT);
CREATE INDEX idx_projection_threads_project_archived_at
ON projection_threads(project_id, archived_at);
CREATE INDEX idx_projection_threads_project_deleted_created
ON projection_threads(project_id, deleted_at, created_at);
CREATE INDEX idx_projection_threads_shell_active
ON projection_threads(deleted_at, archived_at, project_id, created_at, thread_id);
CREATE INDEX idx_projection_threads_shell_archived
ON projection_threads(deleted_at, archived_at, project_id, thread_id);
CREATE TABLE projection_thread_messages (
  message_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  role TEXT NOT NULL,
  text TEXT NOT NULL,
  is_streaming INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
, attachments_json TEXT, context_json TEXT);
CREATE INDEX idx_projection_thread_messages_thread_created_id
ON projection_thread_messages(thread_id, created_at, message_id);
CREATE TABLE projection_thread_sessions (
  thread_id TEXT PRIMARY KEY,
  status TEXT NOT NULL,
  provider_name TEXT,
  provider_session_id TEXT,
  provider_thread_id TEXT,
  active_turn_id TEXT,
  last_error TEXT,
  updated_at TEXT NOT NULL
, runtime_mode TEXT NOT NULL DEFAULT 'full-access', provider_instance_id TEXT);
CREATE INDEX idx_projection_thread_sessions_provider_session
ON projection_thread_sessions(provider_session_id);
CREATE INDEX idx_projection_thread_sessions_instance
ON projection_thread_sessions(provider_instance_id);
CREATE TABLE projection_thread_pull_requests (
  thread_id TEXT NOT NULL,
  host TEXT NOT NULL,
  repository TEXT NOT NULL,
  number INTEGER NOT NULL,
  url TEXT NOT NULL,
  source TEXT NOT NULL,
  linked_at TEXT NOT NULL,
  snapshot_json TEXT,
  stack_json TEXT,
  PRIMARY KEY (thread_id, host, repository, number)
);
CREATE INDEX idx_projection_thread_pull_requests_pr
ON projection_thread_pull_requests(host, repository, number);
CREATE TABLE provider_session_runtime (
  thread_id TEXT PRIMARY KEY,
  provider_name TEXT NOT NULL,
  adapter_key TEXT NOT NULL,
  runtime_mode TEXT NOT NULL DEFAULT 'full-access',
  status TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  resume_cursor_json TEXT,
  runtime_payload_json TEXT
, provider_instance_id TEXT);
CREATE INDEX idx_provider_session_runtime_status
ON provider_session_runtime(status);
CREATE INDEX idx_provider_session_runtime_provider
ON provider_session_runtime(provider_name);
CREATE INDEX idx_provider_session_runtime_instance
ON provider_session_runtime(provider_instance_id);
CREATE TABLE orchestration_v2_projection_threads (
  thread_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  title TEXT NOT NULL,
  default_provider TEXT NOT NULL,
  runtime_mode TEXT NOT NULL,
  interaction_mode TEXT NOT NULL,
  active_provider_thread_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  archived_at TEXT,
  deleted_at TEXT,
  payload_json TEXT NOT NULL
, provider_instance_id TEXT, fork_run_ids_json TEXT);
CREATE INDEX orchestration_v2_projection_threads_project_updated_idx ON orchestration_v2_projection_threads(project_id, updated_at);
CREATE INDEX orchestration_v2_projection_threads_subagent_result_idx
ON orchestration_v2_projection_threads(
  thread_id, json_extract(payload_json, '$.lineage.parentThreadId')
)
WHERE CASE WHEN json_valid(payload_json) THEN
  json_extract(payload_json, '$.lineage.relationshipToParent') = 'subagent'
  AND json_extract(payload_json, '$.lineage.parentThreadId') IS NOT NULL
  AND json_extract(payload_json, '$.forkedFrom.type') = 'node'
  ELSE 0 END;
CREATE INDEX orchestration_v2_projection_threads_worktree_path_idx
ON orchestration_v2_projection_threads(
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.worktreePath') END
);
CREATE INDEX orchestration_v2_projection_threads_root_thread_idx
ON orchestration_v2_projection_threads(
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.rootThreadId') END
);
CREATE INDEX orchestration_v2_projection_threads_active_shell_idx
ON orchestration_v2_projection_threads(
  updated_at,
  thread_id,
  project_id,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.relationshipToParent') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.parentThreadId') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.rootThreadId') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.lineage.sideChat') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.settledOverride') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.settledAt') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.pinnedAt') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.pinOrderKey') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.snoozedUntil') END,
  CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pullRequests[0]') END
)
WHERE deleted_at IS NULL AND archived_at IS NULL;
CREATE INDEX orchestration_v2_projection_threads_worktree_path_key_idx
ON orchestration_v2_projection_threads(
  CASE WHEN json_valid(payload_json)
    THEN lower(rtrim(replace(trim(json_extract(payload_json, '$.worktreePath')), '\', '/'), '/'))
  END
);
CREATE INDEX orchestration_v2_projection_threads_pull_requests_idx
ON orchestration_v2_projection_threads(updated_at, thread_id, archived_at)
WHERE deleted_at IS NULL
  AND (CASE WHEN json_valid(payload_json) THEN json_type(payload_json, '$.pullRequests[0]') END) IS NOT NULL;
CREATE INDEX orchestration_v2_projection_threads_limit_wake_idx
ON orchestration_v2_projection_threads(
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.limitRecovery.autoResume') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.limitRecovery.resetAt') END,
  CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.snoozedUntil') END
)
WHERE deleted_at IS NULL
  AND CASE WHEN json_valid(payload_json) THEN json_extract(payload_json, '$.limitRecovery.autoResume') END = 1;
CREATE TABLE orchestration_v2_projection_runs (
  run_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  ordinal INTEGER NOT NULL,
  provider TEXT NOT NULL,
  provider_thread_id TEXT,
  status TEXT NOT NULL,
  requested_at TEXT NOT NULL,
  completed_at TEXT,
  payload_json TEXT NOT NULL
, provider_instance_id TEXT);
CREATE UNIQUE INDEX orchestration_v2_projection_runs_thread_ordinal_idx ON orchestration_v2_projection_runs(thread_id, ordinal);
CREATE INDEX orchestration_v2_projection_runs_provider_thread_idx ON orchestration_v2_projection_runs(provider_thread_id);
CREATE INDEX orchestration_v2_projection_runs_thread_status_idx ON orchestration_v2_projection_runs(thread_id, status);
CREATE INDEX orchestration_v2_projection_runs_recovery_idx
ON orchestration_v2_projection_runs(status, thread_id)
WHERE status IN ('queued', 'preparing', 'starting', 'running', 'waiting');
CREATE INDEX orchestration_v2_projection_runs_delegated_delivery_idx
ON orchestration_v2_projection_runs(thread_id)
WHERE CASE WHEN json_valid(payload_json)
  THEN json_type(payload_json, '$.delegatedCompletion.delivery') = 'object'
  ELSE 0 END;
CREATE INDEX orchestration_v2_projection_runs_last_executed_idx
ON orchestration_v2_projection_runs(
  thread_id, (completed_at IS NULL) DESC, completed_at DESC, ordinal DESC, run_id DESC
)
WHERE status <> 'queued'
  AND NOT (status = 'cancelled' AND json_extract(payload_json, '$.startedAt') IS NULL);
CREATE INDEX orchestration_v2_projection_runs_run_status_idx
ON orchestration_v2_projection_runs(run_id, status);
CREATE INDEX orchestration_v2_projection_runs_delegated_task_idx
ON orchestration_v2_projection_runs(thread_id, json_extract(payload_json, '$.delegatedTaskId'))
WHERE json_valid(payload_json) AND json_extract(payload_json, '$.delegatedTaskId') IS NOT NULL;
CREATE INDEX orchestration_v2_projection_runs_hidden_items_idx
ON orchestration_v2_projection_runs(thread_id, status, run_id)
WHERE status IN ('rolled_back', 'queued', 'cancelled');
CREATE INDEX orchestration_v2_projection_runs_scheduled_prompt_idx
ON orchestration_v2_projection_runs(thread_id, json_extract(payload_json, '$.userMessageId'), ordinal)
WHERE json_valid(payload_json)
  AND json_extract(payload_json, '$.userMessageId') GLOB 'scheduled-task-message:*';
CREATE TABLE orchestration_v2_projection_subagents (
  subagent_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  run_id TEXT,
  parent_node_id TEXT NOT NULL,
  provider TEXT NOT NULL,
  provider_thread_id TEXT,
  child_thread_id TEXT,
  origin TEXT NOT NULL,
  status TEXT NOT NULL,
  started_at TEXT,
  completed_at TEXT,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL
, driver TEXT, provider_instance_id TEXT, completion_delivery_state TEXT);
CREATE INDEX orchestration_v2_projection_subagents_thread_idx ON orchestration_v2_projection_subagents(thread_id, started_at, subagent_id);
CREATE INDEX orchestration_v2_projection_subagents_parent_node_idx ON orchestration_v2_projection_subagents(parent_node_id);
CREATE INDEX orchestration_v2_projection_subagents_provider_thread_idx ON orchestration_v2_projection_subagents(provider_thread_id);
CREATE INDEX orchestration_v2_projection_subagents_child_thread_idx ON orchestration_v2_projection_subagents(child_thread_id);
CREATE INDEX orchestration_v2_projection_subagents_settled_idx
ON orchestration_v2_projection_subagents(thread_id, status, completion_delivery_state, run_id);
CREATE INDEX orchestration_v2_projection_subagents_routable_idx
ON orchestration_v2_projection_subagents(thread_id, subagent_id)
WHERE origin = 'provider_native' AND status = 'completed';
CREATE TABLE orchestration_v2_projection_messages (
  message_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  run_id TEXT,
  node_id TEXT,
  role TEXT NOT NULL,
  streaming INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL
, search_text TEXT);
CREATE INDEX orchestration_v2_projection_messages_thread_created_idx ON orchestration_v2_projection_messages(thread_id, created_at, message_id);
CREATE INDEX orchestration_v2_projection_messages_run_idx ON orchestration_v2_projection_messages(run_id);
CREATE INDEX orchestration_v2_projection_messages_node_idx ON orchestration_v2_projection_messages(node_id);
CREATE INDEX orchestration_v2_projection_messages_latest_user_idx
ON orchestration_v2_projection_messages(thread_id, updated_at DESC, message_id DESC)
WHERE role = 'user';
CREATE INDEX orchestration_v2_projection_messages_delegated_task_idx
    ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
    WHERE role = 'user' AND json_valid(payload_json) AND (
  json_extract(payload_json, '$.notification.source.kind') = 'monitor'
  OR json_extract(payload_json, '$.delegatedCompletion') IS NOT NULL
);
CREATE INDEX orchestration_v2_projection_messages_deferred_command_idx
ON orchestration_v2_projection_messages(thread_id, created_at, message_id)
WHERE role = 'user' AND json_valid(payload_json) AND trim(json_extract(payload_json, '$.text'), char(32,9,10,13,11,12,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288,65279)) GLOB '/*';
CREATE TABLE orchestration_v2_projection_provider_threads (
  provider_thread_id TEXT PRIMARY KEY,
  thread_id TEXT,
  owner_node_id TEXT,
  provider TEXT NOT NULL,
  provider_session_id TEXT,
  status TEXT NOT NULL,
  first_run_ordinal INTEGER,
  last_run_ordinal INTEGER,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL
, driver TEXT, provider_instance_id TEXT);
CREATE INDEX orchestration_v2_projection_provider_threads_thread_idx ON orchestration_v2_projection_provider_threads(thread_id);
CREATE INDEX orchestration_v2_projection_provider_threads_session_idx ON orchestration_v2_projection_provider_threads(provider_session_id);
CREATE INDEX orchestration_v2_projection_provider_threads_owner_idx ON orchestration_v2_projection_provider_threads(owner_node_id);
CREATE INDEX orchestration_v2_projection_provider_threads_instance_status_idx ON orchestration_v2_projection_provider_threads(provider_instance_id, status);
CREATE INDEX orchestration_v2_projection_provider_threads_pending_tasks_idx
ON orchestration_v2_projection_provider_threads(thread_id)
WHERE CASE WHEN json_valid(payload_json)
  THEN json_array_length(payload_json, '$.pendingBackgroundTasks') > 0
  ELSE 0 END;
CREATE TABLE orchestration_v2_projection_provider_sessions (
  provider_session_id TEXT PRIMARY KEY,
  thread_id TEXT,
  provider TEXT NOT NULL,
  status TEXT NOT NULL,
  model TEXT,
  updated_at TEXT NOT NULL,
  payload_json TEXT NOT NULL
, driver TEXT, provider_instance_id TEXT);
CREATE INDEX orchestration_v2_projection_provider_sessions_thread_idx ON orchestration_v2_projection_provider_sessions(thread_id);
CREATE INDEX orchestration_v2_projection_provider_sessions_provider_status_idx ON orchestration_v2_projection_provider_sessions(provider, status);
CREATE INDEX orchestration_v2_projection_provider_sessions_instance_status_idx ON orchestration_v2_projection_provider_sessions(provider_instance_id, status);
CREATE TABLE orchestration_v2_projection_provider_session_bindings (
  provider_session_id TEXT NOT NULL,
  thread_id TEXT NOT NULL,
  PRIMARY KEY (provider_session_id, thread_id)
);
CREATE INDEX orchestration_v2_projection_provider_session_bindings_thread_idx
ON orchestration_v2_projection_provider_session_bindings(thread_id);
CREATE TABLE orchestration_v2_projection_plans (
  plan_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  run_id TEXT,
  node_id TEXT NOT NULL,
  kind TEXT NOT NULL,
  status TEXT NOT NULL,
  payload_json TEXT NOT NULL
);
CREATE INDEX orchestration_v2_projection_plans_thread_idx ON orchestration_v2_projection_plans(thread_id);
CREATE INDEX orchestration_v2_projection_plans_run_idx ON orchestration_v2_projection_plans(run_id);
