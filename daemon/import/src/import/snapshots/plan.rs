// SPDX-License-Identifier: AGPL-3.0-only
//! Snapshot plan finalization, item capping, digesting, and workspace path normalization.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fs;

use sha2::{Digest, Sha256};

use super::super::source::ScannedItem;
use super::super::umcode::SkippedMarker;
use super::time::{checked_timestamp_ms, parse_timestamp_ms, thread_updated_at_ms};
use super::title::clip_clean;
use super::types::{MigrationItemMeta, MigrationPlan};
use super::{MAX_DETAIL_BYTES, MAX_IMPORT_ITEMS, MAX_ITEM_SOURCE_PATH_BYTES, MAX_TITLE_BYTES};

/// Keeps a source that only owns sessions, so that its preview can store them.
const OWNED_ONLY_NOTICE: &str = "notice:umcode_sessions_only";

pub(super) fn finalize_plan(
    root: &str,
    mut plan: MigrationPlan,
    version: &str,
) -> (MigrationPlan, Vec<ScannedItem>, String) {
    let mut items = Vec::new();
    let mut item_meta = BTreeMap::new();
    let mut over_limit = 0usize;

    let mut project_max_updated_ms: HashMap<String, i64> = HashMap::new();
    for thread in &plan.threads {
        if let Some(key) = thread.project_key.as_deref()
            && let Some(ts_ms) = thread_updated_at_ms(thread)
        {
            project_max_updated_ms
                .entry(key.to_owned())
                .and_modify(|cur| *cur = (*cur).max(ts_ms))
                .or_insert(ts_ms);
        }
    }

    let mut push_item = |source_path: String, meta: MigrationItemMeta| -> bool {
        if items.len() >= MAX_IMPORT_ITEMS {
            over_limit += 1;
            return false;
        }
        if source_path.len() > MAX_ITEM_SOURCE_PATH_BYTES {
            let clipped = bounded(&source_path, "#skipped:path_too_long");
            items.push(ScannedItem {
                source_path: clipped,
                skipped: true,
            });
            return false;
        }
        item_meta.insert(source_path.clone(), meta);
        items.push(ScannedItem {
            source_path,
            skipped: false,
        });
        true
    };

    plan.projects.retain(|project| {
        let workspace_root = project
            .workspace_root
            .as_deref()
            .and_then(validate_workspace_root);
        let detail = workspace_root
            .clone()
            .or_else(|| project.default_model.clone())
            .unwrap_or_default();
        let own_ts = project.updated_at.as_deref().and_then(parse_timestamp_ms);
        let updated_at_ms = match (
            project_max_updated_ms.get(&project.project_key).copied(),
            own_ts,
        ) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        }
        .and_then(checked_timestamp_ms);
        push_item(
            project.source_path.clone(),
            MigrationItemMeta {
                item_kind: "project".into(),
                title: project.title.clone(),
                detail: clip_clean(&detail, MAX_DETAIL_BYTES),
                project_key: Some(project.project_key.clone()),
                message_count: None,
                workspace_root,
                updated_at_ms,
            },
        )
    });

    plan.threads.retain(|thread| {
        push_item(
            thread.source_path.clone(),
            MigrationItemMeta {
                item_kind: "thread".into(),
                title: thread.title.clone(),
                detail: clip_clean(&thread.detail, MAX_DETAIL_BYTES),
                project_key: thread.project_key.clone(),
                message_count: Some(thread.message_count),
                workspace_root: thread
                    .workspace_root
                    .as_deref()
                    .and_then(validate_workspace_root),
                updated_at_ms: thread_updated_at_ms(thread),
            },
        )
    });

    // After the limit, so the order never decides what is kept; equal times keep the order of the source.
    plan.threads
        .sort_by_cached_key(|thread| Reverse(thread_updated_at_ms(thread)));

    plan.mcp_servers.retain(|server| {
        push_item(
            server.source_path.clone(),
            MigrationItemMeta {
                item_kind: "mcp_server".into(),
                title: server.server_key.clone(),
                detail: clip_clean(&server.detail, MAX_DETAIL_BYTES),
                project_key: None,
                message_count: None,
                workspace_root: None,
                updated_at_ms: None,
            },
        )
    });

    if let Some(prefs) = &plan.preferences {
        let mut parts = Vec::new();
        if let Some(provider) = &prefs.default_provider {
            parts.push(provider.as_str());
        }
        if let Some(model) = &prefs.default_model {
            parts.push(model.as_str());
        }
        if let Some(effort) = &prefs.default_effort {
            parts.push(effort.as_str());
        }
        let kept = push_item(
            "preferences:default".into(),
            MigrationItemMeta {
                item_kind: "preferences".into(),
                title: "Default model preferences".into(),
                detail: clip_clean(&parts.join(" · "), MAX_DETAIL_BYTES),
                project_key: None,
                message_count: None,
                workspace_root: None,
                updated_at_ms: None,
            },
        );
        if !kept {
            plan.preferences = None;
        }
    }

    if over_limit > 0 {
        items.push(ScannedItem {
            source_path: bounded(root, &format!("#skipped:over_limit:{over_limit}")),
            skipped: true,
        });
    }

    if items.is_empty() && plan.markers.is_empty() && !plan.owned_sessions.is_empty() {
        tracing::info!(
            reason = "umcode_sessions_only",
            count = plan.owned_sessions.len(),
            "an Umcode source has sessions but nothing to import"
        );
        plan.markers.push(SkippedMarker {
            source_path: OWNED_ONLY_NOTICE.to_owned(),
            item_kind: "notice",
            title:
                "No Umcode thread to import; Claude Code and Codex imports leave out its sessions"
                    .to_owned(),
        });
    }

    for marker in &plan.markers {
        let source_path = bounded(&marker.source_path, "");
        item_meta.insert(
            source_path.clone(),
            MigrationItemMeta {
                item_kind: marker.item_kind.into(),
                title: clip_clean(&marker.title, MAX_TITLE_BYTES),
                detail: String::new(),
                project_key: None,
                message_count: None,
                workspace_root: None,
                updated_at_ms: None,
            },
        );
        items.push(ScannedItem {
            source_path,
            skipped: true,
        });
    }

    let mut hasher = Sha256::new();
    hasher.update(plan.flavor.as_str().as_bytes());
    hasher.update([0]);
    hasher.update(version.as_bytes());
    hasher.update([0]);
    for item in &items {
        hasher.update(item.source_path.as_bytes());
        hasher.update([0, u8::from(item.skipped)]);
        if let Some(meta) = item_meta.get(&item.source_path) {
            hasher.update(meta.item_kind.as_bytes());
            hasher.update([0]);
        }
    }
    let digest = hex::encode(hasher.finalize());
    plan.item_meta = item_meta;
    (plan, items, digest)
}

pub(super) fn bounded(prefix: &str, suffix: &str) -> String {
    let mut end = prefix
        .len()
        .min(MAX_ITEM_SOURCE_PATH_BYTES.saturating_sub(suffix.len()));
    while !prefix.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &prefix[..end])
}

fn validate_workspace_root(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > akort_proto::MAX_ACCOUNT_HOME_PATH_BYTES
        || raw.chars().any(char::is_control)
    {
        return None;
    }
    Some(raw.to_owned())
}

pub(in crate::import) fn canonical_or_trimmed_cwd(raw: &str) -> Option<String> {
    if raw.chars().any(char::is_control) {
        return None;
    }
    let trimmed = akort_proto::normalize_folder_path(raw);
    let trimmed = Some(trimmed.as_str()).filter(|path| *path != "/")?;
    validate_workspace_root(trimmed)?;
    if akort_host_fs::worktree::is_agent_scratch_spelling(trimmed) {
        return Some(trimmed.to_owned());
    }
    if let Ok(canon) = fs::canonicalize(trimmed)
        && let Some(s) = canon.to_str()
    {
        return validate_workspace_root(akort_proto::strip_windows_verbatim_drive(s));
    }
    Some(trimmed.to_owned())
}

pub(in crate::import) fn project_key_from_cwd(cwd: &str) -> (String, String) {
    akort_host_fs::worktree::deterministic_cwd_project_key(cwd)
}
