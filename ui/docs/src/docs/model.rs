//! What the Docs page shows, built from the store snapshot and the docs index.

use std::collections::BTreeSet;

use super::data::{DocsLoadState, cache_key, docs_ui_state};
use super::forge_repo::ForgeRepo;
use crate::v1;
use akort_ui_session::project_index::active_docs_project_id;
use akort_ui_session::session::DesktopSession;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DocsServiceStatus {
    Unsupported { reason: String },
    Empty,
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocSubsystemEntry {
    pub id: String,
    pub kind: v1::DocKind,
    pub title: String,
    pub summary: String,
    pub rel_path: String,
    pub owns_paths: Vec<String>,
    pub stale: bool,
    pub stale_files: Vec<String>,
    pub last_verified_commit: String,
    pub token_estimate: u64,
}

impl From<&v1::DocMeta> for DocSubsystemEntry {
    fn from(meta: &v1::DocMeta) -> Self {
        let kind = meta
            .kind
            .and_then(|raw| v1::DocKind::try_from(raw).ok())
            .unwrap_or(v1::DocKind::Overview);
        Self {
            id: meta.id.clone(),
            kind,
            title: meta.title.clone(),
            summary: meta.summary.clone(),
            rel_path: meta.rel_path.clone(),
            owns_paths: meta.owns_paths.clone(),
            stale: meta.stale,
            stale_files: meta.stale_files.clone(),
            last_verified_commit: meta.last_verified_commit.clone(),
            token_estimate: meta.token_estimate,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrGuideSummaryRow {
    pub pr_id: String,
    pub pr_label: String,
    pub head_sha: String,
    pub entry_count: usize,
    pub stale: bool,
    pub has_witness: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocsViewModel {
    pub service_status: DocsServiceStatus,
    pub subsystems: Vec<DocSubsystemEntry>,
    pub stale_subsystem_count: usize,
    pub pr_guides: Vec<PrGuideSummaryRow>,
    pub stale_pr_guide_count: usize,
}
pub fn doc_kind_label(kind: v1::DocKind) -> &'static str {
    match kind {
        v1::DocKind::Overview => "Overview",
        v1::DocKind::Domain => "Domain",
        v1::DocKind::Invariant => "Invariant",
        v1::DocKind::Decision => "Decision",
        v1::DocKind::Runbook => "Runbook",
        v1::DocKind::External => "External",
    }
}

pub fn build_docs_view_model(
    session: &DesktopSession,
    docs_override: Option<&[v1::DocMeta]>,
) -> DocsViewModel {
    if let Some(docs) = docs_override {
        return build_docs_view_model_from_snapshot(&session.snapshot, Some(docs));
    }
    let cached = active_docs_project_id(session).and_then(|project_id| {
        let key = cache_key(session, &project_id);
        let state = docs_ui_state().lock();
        state
            .caches
            .get(&key)
            .map(|entry| entry.index_state.clone())
    });
    match cached {
        Some(DocsLoadState::Ready(docs)) => {
            build_docs_view_model_from_snapshot(&session.snapshot, Some(&docs))
        }
        Some(DocsLoadState::Error(reason)) => {
            let mut model = build_docs_view_model_from_snapshot(&session.snapshot, None);
            model.service_status = DocsServiceStatus::Unsupported { reason };
            model
        }
        _ => build_docs_view_model_from_snapshot(&session.snapshot, None),
    }
}

pub(super) fn build_docs_view_model_from_snapshot(
    snapshot: &akort_client::StoreSnapshot,
    docs_override: Option<&[v1::DocMeta]>,
) -> DocsViewModel {
    let (service_status, subsystems) = match docs_override {
        Some(docs) if !docs.is_empty() => (
            DocsServiceStatus::Ready,
            docs.iter().map(DocSubsystemEntry::from).collect::<Vec<_>>(),
        ),
        Some(_) => (DocsServiceStatus::Empty, Vec::new()),
        None => (
            DocsServiceStatus::Unsupported {
                reason: "Project docs index has not been loaded yet".to_owned(),
            },
            Vec::new(),
        ),
    };
    let stale_subsystem_count = subsystems.iter().filter(|entry| entry.stale).count();

    let mut guide_pr_ids: BTreeSet<String> = snapshot
        .pr_guides
        .values()
        .map(|entry| entry.pr_id.clone())
        .chain(snapshot.stale_pr_guides.iter().cloned())
        .chain(snapshot.prs.keys().cloned())
        .collect();
    if !snapshot.stale.contains("guides") && guide_pr_ids.is_empty() {
        guide_pr_ids = snapshot.prs.keys().cloned().collect();
    }

    let mut pr_guides = Vec::with_capacity(guide_pr_ids.len());
    for pr_id in guide_pr_ids {
        if pr_id.is_empty() {
            continue;
        }
        let entries = snapshot.pr_guide(&pr_id);
        let has_witness = entries.iter().any(|entry| entry.red_before_green.is_some());
        let stale = snapshot.is_pr_guide_stale(&pr_id);
        let pr = snapshot.prs.get(&pr_id);
        let pr_label = pr.map_or_else(
            || pr_id.clone(),
            |pull| {
                if pull.number > 0 {
                    format!("#{} {}", pull.number, pull.branch)
                } else {
                    pr_id.clone()
                }
            },
        );
        let head_sha = pr.map(|pull| pull.head_sha.clone()).unwrap_or_default();
        pr_guides.push(PrGuideSummaryRow {
            pr_id,
            pr_label,
            head_sha,
            entry_count: entries.len(),
            stale,
            has_witness,
        });
    }
    pr_guides.sort_by(|a, b| a.pr_id.cmp(&b.pr_id));
    let stale_pr_guide_count = pr_guides.iter().filter(|row| row.stale).count();

    DocsViewModel {
        service_status,
        subsystems,
        stale_subsystem_count,
        pr_guides,
        stale_pr_guide_count,
    }
}

// Retained strictly for integration test compatibility; unused by live render_docs.
pub fn docs_initialize_disabled_reason(status: &DocsServiceStatus) -> String {
    match status {
        DocsServiceStatus::Unsupported { reason } => reason.clone(),
        DocsServiceStatus::Empty => {
            "DocsService Upsert is not wired in akort-client yet".to_owned()
        }
        DocsServiceStatus::Ready => {
            "DocsService RebuildIndex is not wired in akort-client yet".to_owned()
        }
    }
}

pub fn stale_reaudit_targets(model: &DocsViewModel) -> Vec<(String, String)> {
    model
        .pr_guides
        .iter()
        .filter(|row| row.stale && !row.head_sha.is_empty())
        .map(|row| (row.pr_id.clone(), row.head_sha.clone()))
        .collect()
}

/// A commit "Mark as checked" may record, with the pull request it comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VerificationCommit {
    pub(super) sha: String,
    pub(super) source: String,
}

/// `workspace_ref.kind` of a project whose workspace is the repository its docs live in.
const REPO_BINDING_KIND: &str = "repo_binding";

/// The commit to record for this project's docs, or why none is known to be from their repository.
pub(super) fn verification_commit(
    snapshot: &akort_client::StoreSnapshot,
    project: Option<&v1::Project>,
    selected_pr_id: &str,
) -> Result<VerificationCommit, &'static str> {
    let bound = project.and_then(|project| {
        let workspace = project.workspace_ref.as_ref()?;
        let repo = ForgeRepo::from_remote(&workspace.id)?;
        (workspace.kind == REPO_BINDING_KIND).then_some((project.r#ref.as_ref()?.id.as_str(), repo))
    });
    let Some((project_id, repo)) = bound else {
        return Err("Akort cannot tell which commit this doc's repository is at");
    };
    let in_docs_repo = |pr: &v1::PullRequest| {
        let owner = snapshot.plan_nodes.get(&pr.lane_id).map(|n| &n.owner);
        let mission = owner.and_then(|agent| snapshot.agent_mission(agent));
        !pr.head_sha.trim().is_empty()
            && ForgeRepo::from_pr(pr).as_ref() == Some(&repo)
            && mission
                .and_then(|id| snapshot.missions.get(&id))
                .is_some_and(|m| m.project_id == project_id)
    };
    let commit = |pr: &v1::PullRequest| VerificationCommit {
        sha: pr.head_sha.trim().to_owned(),
        source: format!("#{} {}", pr.number, pr.branch),
    };
    if let Some(pr) = snapshot
        .prs
        .get(selected_pr_id)
        .filter(|pr| in_docs_repo(pr))
    {
        return Ok(commit(pr));
    }
    let mut candidates = snapshot.prs.values().filter(|pr| in_docs_repo(pr));
    match (candidates.next(), candidates.next()) {
        (None, _) => Err("No pull request from this doc's repository to take a commit from"),
        (Some(only), None) => Ok(commit(only)),
        (Some(_), Some(_)) => Err("Several pull requests match. Select the one you checked in PRs"),
    }
}

pub(super) fn starter_overview_markdown(project_id: &str) -> Vec<u8> {
    format!(
        "---\ntitle: Project Overview\nkind: overview\nsummary: Subsystem map for {project_id}\n---\n\n# Project Overview\n\nDocument core modules, invariants, and runbooks for `{project_id}`.\n"
    )
    .into_bytes()
}

/// Comma-separated paths; spaces belong to the path.
pub(super) fn parse_file_paths(raw: &str) -> Vec<String> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect()
}
