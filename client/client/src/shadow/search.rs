use super::Shared;
use super::world::{Row, World, ref_id};
use crate::{ClientError, v1};

use v1::SearchKind as K;

const COMMANDS: [(&str, &str, &str); 9] = [
    ("cmd-pause-tree", "Pause tree", "⌘⇧P"),
    ("cmd-resume-tree", "Resume tree", "⌘⇧R"),
    ("cmd-stop-agent", "Stop agent", "⌘."),
    ("cmd-resume-all", "Resume all", ""),
    ("cmd-queue-message", "Queue message", "⌥↩"),
    ("cmd-steer", "Steer active turn", "⌘↩"),
    ("cmd-land-lane", "Land lane", ""),
    ("cmd-triage-finding", "Triage finding", ""),
    ("cmd-open-pr", "Open pull request", "⌘⇧O"),
];

const SETTINGS: [(&str, &str); 7] = [
    ("setting-harnesses", "Harnesses"),
    ("setting-accounts", "Accounts and pools"),
    ("setting-fallback", "Fallback policy"),
    ("setting-mcp", "MCP servers"),
    ("setting-environments", "Environments"),
    ("setting-roles", "Roles"),
    ("setting-appearance", "Appearance"),
];

struct Entry {
    kind: K,
    id: String,
    label: String,
    breadcrumb: String,
    host: String,
    role: Option<String>,
    state: Option<i32>,
    shortcut: Option<String>,
    stale: Option<prost_types::Timestamp>,
}

impl Entry {
    fn new(kind: K, id: &str, label: &str, breadcrumb: &str, host: &str) -> Self {
        Self {
            kind,
            id: id.to_owned(),
            label: label.to_owned(),
            breadcrumb: breadcrumb.to_owned(),
            host: host.to_owned(),
            role: None,
            state: None,
            shortcut: None,
            stale: None,
        }
    }
}

fn ref_kind(kind: K) -> &'static str {
    match kind {
        K::Mission => "mission",
        K::Agent => "agent",
        K::Request => "owner_request",
        K::Pr => "pull_request",
        K::Setting => "setting",
        K::Stage => "stage",
        K::Command => "command",
        K::Harness => "harness",
        K::Model => "model",
        K::Pool => "pool",
        K::Account => "account",
    }
}

/// Lower is better: exact ID or label, prefix, word prefix, substring, then fuzzy subsequence.
fn score(query: &str, entry: &Entry) -> Option<u8> {
    let label = entry.label.to_lowercase();
    if query.is_empty() {
        return Some(5);
    }
    if entry.id.to_lowercase() == query || label == query {
        return Some(0);
    }
    if label.starts_with(query) {
        return Some(1);
    }
    if label
        .split([' ', '/', '-', '·'])
        .any(|word| word.starts_with(query))
    {
        return Some(2);
    }
    if label.contains(query) || entry.breadcrumb.to_lowercase().contains(query) {
        return Some(3);
    }
    let mut chars = label.chars();
    query
        .chars()
        .filter(|c| !c.is_whitespace())
        .all(|q| chars.any(|c| c == q))
        .then_some(4)
}

impl World {
    fn search_index(&self) -> Vec<Entry> {
        let mut out = Vec::new();
        for (id, rec) in &self.missions {
            let project = self
                .labels
                .get(&rec.mission.project_id)
                .cloned()
                .unwrap_or_default();
            out.push(Entry::new(
                K::Mission,
                id,
                &rec.mission.title,
                &project,
                &rec.execution_environment_id,
            ));
        }
        for (id, rec) in &self.agents {
            let mission = self
                .labels
                .get(&rec.mission_id)
                .cloned()
                .unwrap_or_default();
            let mut entry = Entry::new(
                K::Agent,
                id,
                &rec.agent.title,
                &mission,
                &rec.agent.execution_environment_id,
            );
            entry.role = Some(rec.agent.role_key.clone());
            entry.state = rec.agent.state;
            entry.stale = self
                .environments
                .get(&rec.agent.execution_environment_id)
                .and_then(|e| e.stale_since);
            out.push(entry);
        }
        for (id, request) in &self.requests {
            let label = self.labels.get(id).cloned().unwrap_or_else(|| id.clone());
            let source = self
                .agents
                .get(&request.source_id)
                .map(|a| a.agent.title.clone())
                .unwrap_or_default();
            out.push(Entry::new(
                K::Request,
                id,
                &label,
                &source,
                ref_id(&request.route_ref),
            ));
        }
        for (id, pr) in &self.prs {
            let label = self
                .labels
                .get(id)
                .cloned()
                .unwrap_or_else(|| format!("#{}", pr.number));
            out.push(Entry::new(K::Pr, id, &label, &pr.repo_id, &self.env_id));
        }
        for (id, label) in SETTINGS {
            out.push(Entry::new(K::Setting, id, label, "Settings", &self.env_id));
        }
        for (id, stage) in &self.stages {
            let mission = self
                .labels
                .get(ref_id(&stage.owner))
                .cloned()
                .unwrap_or_default();
            out.push(Entry::new(
                K::Stage,
                id,
                &format!("{} stage", stage.name),
                &mission,
                &self.env_id,
            ));
        }
        for (id, label, shortcut) in COMMANDS {
            let mut entry = Entry::new(K::Command, id, label, "Commands", &self.env_id);
            entry.shortcut = (!shortcut.is_empty()).then(|| shortcut.to_owned());
            out.push(entry);
        }
        for (key, harness) in &self.harnesses {
            out.push(Entry::new(
                K::Harness,
                key,
                &harness.label,
                "Harnesses",
                &self.env_id,
            ));
        }
        for (id, model) in &self.models {
            out.push(Entry::new(
                K::Model,
                id,
                &model.label,
                &model.harness_key,
                &model.host_environment_id,
            ));
        }
        for (key, pool) in &self.pools {
            out.push(Entry::new(
                K::Pool,
                key,
                &pool.label,
                &pool.harness_key,
                &self.env_id,
            ));
        }
        for (key, rec) in &self.accounts {
            let pool = self
                .pools
                .get(&rec.pool_key)
                .map(|p| p.label.clone())
                .unwrap_or_default();
            out.push(Entry::new(
                K::Account,
                key,
                &rec.account.label,
                &pool,
                &self.env_id,
            ));
        }
        out
    }
}

impl Shared {
    /// Blank queries return commands and missions as contextual recents; secrets are never indexed.
    pub(crate) fn search(&self, req: v1::SearchRequest) -> Result<v1::SearchResponse, ClientError> {
        let w = self.world.lock();
        let query = req.query.trim().to_lowercase();
        let mut kinds = Vec::new();
        for raw in &req.kinds {
            kinds.push(
                K::try_from(*raw).map_err(|_| {
                    ClientError::InvalidArgument(format!("unknown search kind {raw}"))
                })?,
            );
        }
        let rows: Vec<Row<v1::SearchHit>> = w
            .search_index()
            .into_iter()
            .filter(|e| kinds.is_empty() || kinds.contains(&e.kind))
            .filter(|e| !query.is_empty() || matches!(e.kind, K::Command | K::Mission))
            .filter_map(|e| {
                let score = score(&query, &e)?;
                let key = format!("{score}:{}:{}", e.label.to_lowercase(), e.id);
                let hit = v1::SearchHit {
                    r#ref: Some(w.r(ref_kind(e.kind), &e.id, 0)),
                    kind: Some(e.kind as i32),
                    label: e.label,
                    breadcrumb: e.breadcrumb,
                    host_id: e.host,
                    role_key: e.role,
                    state: e.state,
                    shortcut_key: e.shortcut,
                    stale_since: e.stale,
                };
                Some(Row::new(key, e.id, hit))
            })
            .collect();
        let scope = format!("search|{query}|{:?}", req.kinds);
        let paged = w.page(&scope, req.window.as_ref(), rows)?;
        Ok(v1::SearchResponse {
            rows: paged.rows,
            page: Some(paged.page),
            at: Some(paged.at),
        })
    }
}
