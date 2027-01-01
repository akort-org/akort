// SPDX-License-Identifier: AGPL-3.0-only
//! Finds the sessions of a Claude Code folder and the subagent files that belong to them.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Component, Path};

use serde_json::Value;

use super::evidence::set_parents;
use super::head::{Class, classify, is_agent_file};
use super::warm::warm;
use crate::error::Rejection;
use crate::import::envelope::thread_title;
use crate::import::snapshots::MAX_PREVIEW_CLAUDE_SESSIONS;
use crate::import::snapshots::dir::{Dir, DirEntry, Entry, Loaded, load_bounded, split};
use crate::import::snapshots::header::ReadBudget;
use crate::import::snapshots::nest::{ChildHead, ChildMap, Nest, NodeKey, NodeKind, SessionNode};
use crate::import::snapshots::session::{SessionFile, non_empty_str};
use crate::import::snapshots::types::MigrationPlan;
use crate::import::source::SourceKind;

const SUBAGENTS: &str = "subagents";
/// Folder levels below `subagents` that are searched.
const MAX_FOLDER_DEPTH: usize = 3;
const MAX_SIDECAR_BYTES: usize = 64 * 1024;

/// One session file with content, in the folder that holds it.
struct Listed {
    folder: String,
    name: String,
    mtime_ns: i64,
    has_sidecar: bool,
}

impl Listed {
    fn rel_path(&self) -> String {
        join(&self.folder, &self.name)
    }
}

/// The session files of the source, and the folders beside them.
#[derive(Default)]
struct Listing {
    files: Vec<Listed>,
    folders: BTreeSet<String>,
}

impl Listing {
    fn add(&mut self, folder: &str, entries: &[DirEntry]) {
        self.files.extend(session_files(folder, entries));
        let folders = entries.iter().filter(|entry| entry.kind == Entry::Dir);
        self.folders
            .extend(folders.map(|entry| join(folder, &entry.name)));
    }
}

/// An agent file whose header was read.
pub(super) struct Agent {
    pub rel_path: String,
    mtime_ns: i64,
    pub head: ChildHead,
    /// The tool use that launched it, as its sidecar names it.
    pub tool_use_id: Option<String>,
}

impl Agent {
    /// `session` names the session the agent belongs to, whether or not that one was found.
    fn into_node(self, session: &str) -> SessionNode {
        SessionNode {
            key: agent_key(session, &self.head.identity.source_id),
            rel_path: self.rel_path,
            mtime_ns: self.mtime_ns,
            kind: NodeKind::Child(Box::new(self.head)),
        }
    }
}

/// A kept session, named by its path without the ending, which is also the folder of its agents.
pub(super) struct Session {
    pub base: String,
    /// The session id its file names.
    id: Option<String>,
    pub agents: Vec<Agent>,
}

impl Session {
    /// True for an agent that names this session, by its file or its id, or names none.
    fn owns(&self, agent: &Agent) -> bool {
        let Some(claim) = agent.head.identity.claim.as_deref() else {
            return true;
        };
        let name = self.base.rsplit('/').next();
        name == Some(claim) || self.id.as_deref() == Some(claim)
    }
}

pub(super) fn root_key(base: &str) -> NodeKey {
    NodeKey::new("", base)
}

pub(super) fn agent_key(base: &str, agent_id: &str) -> NodeKey {
    NodeKey::new(base, agent_id)
}

pub(super) fn root_file(base: &str) -> String {
    format!("{base}.jsonl")
}

fn base_of(rel_path: &str) -> &str {
    rel_path.strip_suffix(".jsonl").unwrap_or(rel_path)
}

fn join(folder: &str, name: &str) -> String {
    if folder.is_empty() {
        name.to_owned()
    } else {
        format!("{folder}/{name}")
    }
}

/// What one scan left out, logged once per reason.
#[derive(Default)]
pub(super) struct Skipped {
    empty: usize,
    sidecars_unread: usize,
    folders_unread: usize,
    folders_too_deep: usize,
    sessions_differ: usize,
    listing_ended: bool,
    pub transcripts_cut: usize,
    pub parents_unknown: usize,
}

impl Skipped {
    fn report(&self) {
        let source = SourceKind::ClaudeCode.as_str();
        for (reason, count) in [
            ("claude_subagent_sidecar_unread", self.sidecars_unread),
            ("claude_subagent_folder_unread", self.folders_unread),
            ("claude_subagent_folder_too_deep", self.folders_too_deep),
            ("claude_subagent_session_differs", self.sessions_differ),
            ("claude_subagent_evidence_cut", self.transcripts_cut),
            ("claude_subagent_parent_unknown", self.parents_unknown),
            ("session_listing_budget", usize::from(self.listing_ended)),
        ] {
            if count > 0 {
                tracing::warn!(reason, source, count);
            }
        }
        if self.empty > 0 {
            tracing::info!(reason = "session_empty", source, count = self.empty);
        }
    }
}

/// A chosen file is a session or nothing; its siblings are not read.
pub(super) fn scan_file(path: &Path, plan: &mut MigrationPlan) -> Result<ChildMap, Rejection> {
    let (parent, name) = split(path)?;
    let dir = Dir::open(parent)?;
    let mut nest = Nest::new(SourceKind::ClaudeCode, 1);
    let mut skipped = Skipped::default();
    let by_path = is_agent_file(name) || is_below_subagents(path);
    let found = match SessionFile::open(&dir, name) {
        Ok(file) => classify(&file, name, by_path, None, &ReadBudget::for_scan()),
        Err(_) => {
            nest.add_unread();
            None
        }
    };
    let kind = match found.map(|found| found.class) {
        Some(Class::Child(head)) => Some(NodeKind::Child(head)),
        Some(class) => root_kind(class, &mut nest, &mut skipped),
        None => None,
    };
    if let Some(kind) = kind {
        nest.add(SessionNode {
            key: root_key(base_of(name)),
            rel_path: name.to_owned(),
            mtime_ns: 0,
            kind,
        });
    }
    skipped.report();
    Ok(nest.finish_file(plan))
}

fn is_below_subagents(path: &Path) -> bool {
    path.components()
        .any(|part| matches!(part, Component::Normal(name) if name == SUBAGENTS))
}

/// The node of a session, or `None` for a file that was counted as left out.
fn root_kind(class: Class, nest: &mut Nest, skipped: &mut Skipped) -> Option<NodeKind> {
    match class {
        Class::Root {
            thread,
            ownership_unknown,
        } => Some(NodeKind::Root {
            thread,
            ownership_unknown,
        }),
        Class::Managed => Some(NodeKind::Managed),
        Class::Child(_) => None,
        Class::Unread => {
            nest.add_unread();
            None
        }
        Class::Empty => {
            skipped.empty += 1;
            None
        }
    }
}

/// Adds the sessions in the source and in its `projects`, with their agents, to the plan.
pub(super) fn scan_folder(
    dir: &Dir,
    root: &Path,
    entries: &[DirEntry],
    budget: &mut usize,
    plan: &mut MigrationPlan,
) -> Result<ChildMap, Rejection> {
    let listing = list_sessions(dir, entries, budget)?;
    let mut scan = FolderScan {
        dir,
        nest: Nest::new(SourceKind::ClaudeCode, MAX_PREVIEW_CLAUDE_SESSIONS),
        skipped: Skipped::default(),
    };
    // A quarter is kept for the agents, however many sessions there are.
    let total = ReadBudget::for_scan().left();
    let reads = ReadBudget::new(total - total / 4);
    let paths: Vec<String> = listing.files.iter().map(Listed::rel_path).collect();
    warm(dir, &paths);
    let legacy = scan.add_roots(&listing, is_below_subagents(root), &reads);
    let reads = ReadBudget::new(reads.left() + total / 4);
    scan.add_agents(&listing, legacy, budget, &reads);
    scan.count_orphans(&listing, budget);
    scan.skipped.listing_ended = *budget == 0;
    scan.skipped.report();
    Ok(scan.nest.finish(plan))
}

/// Newest first, so a limit always leaves out the oldest.
fn list_sessions(
    dir: &Dir,
    entries: &[DirEntry],
    budget: &mut usize,
) -> Result<Listing, Rejection> {
    let mut listing = Listing::default();
    listing.add("", entries);
    if listing.folders.remove("projects") && *budget > 0 {
        let projects = dir.child("projects")?;
        for project in projects.entries(budget)? {
            if *budget == 0 {
                break;
            }
            if project.kind != Entry::Dir || project.name == SUBAGENTS {
                continue;
            }
            let Ok(project_dir) = projects.child(&project.name) else {
                continue;
            };
            let folder = join("projects", &project.name);
            listing.add(&folder, &project_dir.entries(budget)?);
        }
    }
    listing.files.sort_by_cached_key(|file| {
        let newest = Reverse(file.mtime_ns);
        (newest, file.rel_path())
    });
    Ok(listing)
}

fn session_files(folder: &str, entries: &[DirEntry]) -> Vec<Listed> {
    let files = entries.iter().filter(|entry| {
        entry.kind == Entry::File && entry.size > 0 && entry.name.ends_with(".jsonl")
    });
    let listed = files.map(|entry| {
        let sidecar = sidecar_of(&entry.name);
        // The entries are sorted by name.
        let at = entries.binary_search_by(|other| other.name.as_str().cmp(&sidecar));
        Listed {
            folder: folder.to_owned(),
            name: entry.name.clone(),
            mtime_ns: entry.mtime_ns,
            has_sidecar: at.is_ok_and(|at| entries[at].kind == Entry::File),
        }
    });
    listed.collect()
}

fn sidecar_of(rel_path: &str) -> String {
    format!("{}.meta.json", base_of(rel_path))
}

struct FolderScan<'a> {
    dir: &'a Dir,
    nest: Nest,
    skipped: Skipped,
}

/// Subagents found beside the sessions, with the session each belongs to, when it was found.
type Legacy = Vec<(String, bool, Agent)>;

impl FolderScan<'_> {
    fn add_roots(
        &mut self,
        listing: &Listing,
        below_subagents: bool,
        reads: &ReadBudget,
    ) -> Legacy {
        let mut bases: HashSet<String> = HashSet::new();
        let mut by_id: HashMap<(String, String), String> = HashMap::new();
        let mut agents = Vec::new();
        for listed in &listing.files {
            let by_path =
                is_agent_file(&listed.name) || (below_subagents && listed.folder.is_empty());
            let rel_path = listed.rel_path();
            let Ok(file) = SessionFile::open(self.dir, &rel_path) else {
                self.nest.add_unread();
                continue;
            };
            let mtime_ns = Some(listed.mtime_ns);
            let Some(found) = classify(&file, &rel_path, by_path, mtime_ns, reads) else {
                continue;
            };
            let class = match found.class {
                Class::Child(head) => {
                    agents.push((&listed.folder, self.agent(listed, *head, reads)));
                    continue;
                }
                class => class,
            };
            let Some(kind) = root_kind(class, &mut self.nest, &mut self.skipped) else {
                continue;
            };
            let base = base_of(&rel_path).to_owned();
            if let Some(id) = found.session_id {
                let named = by_id.entry((listed.folder.clone(), id));
                named.or_insert_with(|| base.clone());
            }
            self.nest.add(SessionNode {
                key: root_key(&base),
                rel_path,
                mtime_ns: listed.mtime_ns,
                kind,
            });
            bases.insert(base);
        }
        let agents = agents.into_iter().map(|(folder, agent)| {
            let claim = agent.head.identity.claim.clone().unwrap_or_default();
            let base = join(folder, &claim);
            if bases.contains(&base) {
                return (base, true, agent);
            }
            match by_id.get(&(folder.clone(), claim)) {
                Some(base) => (base.clone(), true, agent),
                None => (base, false, agent),
            }
        });
        agents.collect()
    }

    fn agent(&mut self, listed: &Listed, mut head: ChildHead, reads: &ReadBudget) -> Agent {
        let rel_path = listed.rel_path();
        let mut tool_use_id = None;
        if listed.has_sidecar {
            match read_sidecar(self.dir, &rel_path, reads) {
                Some(sidecar) => {
                    head.role_name = text_of(&sidecar, "agentType");
                    let title = text_of(&sidecar, "description");
                    let title = title.and_then(|title| thread_title(&title));
                    head.title = title.or(head.title);
                    tool_use_id = text_of(&sidecar, "toolUseId");
                }
                None => self.skipped.sidecars_unread += 1,
            }
        }
        Agent {
            rel_path,
            mtime_ns: listed.mtime_ns,
            head,
            tool_use_id,
        }
    }

    /// Adds the agents of the kept sessions, and the legacy ones of all others.
    fn add_agents(
        &mut self,
        listing: &Listing,
        legacy: Legacy,
        budget: &mut usize,
        reads: &ReadBudget,
    ) {
        let kept = self.nest.kept_roots();
        let mut sessions: Vec<Session> = kept
            .into_iter()
            .map(|root| Session {
                base: base_of(&root.rel_path).to_owned(),
                id: match &root.kind {
                    NodeKind::Root { thread, .. } => thread.native_session_id.clone(),
                    NodeKind::Managed | NodeKind::Child(_) => None,
                },
                agents: Vec::new(),
            })
            .collect();
        let places = sessions.iter().enumerate();
        let places: HashMap<String, usize> = places
            .map(|(at, session)| (session.base.clone(), at))
            .collect();
        for (base, is_found, mut agent) in legacy {
            if let Some(&at) = places.get(&base) {
                sessions[at].agents.push(agent);
                continue;
            }
            agent.head.parent = is_found.then(|| root_key(&base));
            self.nest.add(agent.into_node(&base));
        }
        for session in &mut sessions {
            if !listing.folders.contains(&session.base) {
                continue;
            }
            for listed in self.agent_files(&session.base, budget) {
                match self.read_agent(&listed, reads) {
                    Some(agent) if session.owns(&agent) => session.agents.push(agent),
                    Some(_) => self.skipped.sessions_differ += 1,
                    None => {}
                }
            }
        }
        for session in &mut sessions {
            self.keep_newest(session);
        }
        // After every header, since transcripts may use up the budget.
        for session in &mut sessions {
            set_parents(self.dir, session, reads, &mut self.skipped);
        }
        for session in sessions {
            for agent in session.agents {
                self.nest.add(agent.into_node(&session.base));
            }
        }
    }

    /// Keeps the file of each agent that the nest would keep, before any of them counts as evidence.
    fn keep_newest(&mut self, session: &mut Session) {
        let mut agents = std::mem::take(&mut session.agents);
        agents.sort_by(|a, b| {
            let rank = |agent: &Agent| Reverse((agent.mtime_ns, agent.rel_path.clone()));
            let by_id = a.head.identity.source_id.cmp(&b.head.identity.source_id);
            by_id.then_with(|| rank(a).cmp(&rank(b)))
        });
        for agent in agents {
            let id = &agent.head.identity.source_id;
            let kept = session.agents.last();
            if kept.is_some_and(|kept| kept.head.identity.source_id == *id) {
                self.nest.add(agent.into_node(&session.base));
            } else {
                session.agents.push(agent);
            }
        }
    }

    fn read_agent(&mut self, listed: &Listed, reads: &ReadBudget) -> Option<Agent> {
        let rel_path = listed.rel_path();
        let Ok(file) = SessionFile::open(self.dir, &rel_path) else {
            self.nest.add_unread();
            return None;
        };
        let found = classify(&file, &rel_path, true, Some(listed.mtime_ns), reads)?;
        match found.class {
            Class::Child(head) => Some(self.agent(listed, *head, reads)),
            class => {
                root_kind(class, &mut self.nest, &mut self.skipped);
                None
            }
        }
    }

    /// The agent files of one session folder, in any folder below its `subagents`.
    fn agent_files(&mut self, base: &str, budget: &mut usize) -> Vec<Listed> {
        let mut found = Vec::new();
        let rel_path = join(base, SUBAGENTS);
        if let Some(dir) = open_folder(self.dir, &rel_path) {
            self.walk(&dir, &rel_path, MAX_FOLDER_DEPTH, budget, &mut found);
        }
        found
    }

    fn walk(
        &mut self,
        dir: &Dir,
        rel_path: &str,
        levels: usize,
        budget: &mut usize,
        found: &mut Vec<Listed>,
    ) {
        if *budget == 0 {
            return;
        }
        let Ok(entries) = dir.entries(budget) else {
            self.skipped.folders_unread += 1;
            return;
        };
        let files = session_files(rel_path, &entries).into_iter();
        found.extend(files.filter(|file| is_agent_file(&file.name)));
        for entry in entries.iter().filter(|entry| entry.kind == Entry::Dir) {
            if levels == 0 {
                self.skipped.folders_too_deep += 1;
                continue;
            }
            match dir.child(&entry.name) {
                Ok(below) => {
                    let rel_path = join(rel_path, &entry.name);
                    self.walk(&below, &rel_path, levels - 1, budget, found);
                }
                Err(_) => self.skipped.folders_unread += 1,
            }
        }
    }

    /// Counts the agent files in folders without a session file, with what is left of the listing budget.
    fn count_orphans(&mut self, listing: &Listing, budget: &mut usize) {
        let files = listing.files.iter().map(Listed::rel_path);
        let sessions: HashSet<String> = files.map(|path| base_of(&path).to_owned()).collect();
        for folder in &listing.folders {
            if *budget == 0 {
                break;
            }
            if !sessions.contains(folder) {
                let orphans = self.agent_files(folder, budget).len();
                self.nest.add_orphans(orphans);
            }
        }
    }
}

fn open_folder(dir: &Dir, rel_path: &str) -> Option<Dir> {
    let mut parts = rel_path.split('/');
    let mut folder = dir.child(parts.next()?).ok()?;
    for part in parts {
        folder = folder.child(part).ok()?;
    }
    Some(folder)
}

/// The `agent-<id>.meta.json` beside an agent file.
fn read_sidecar(dir: &Dir, rel_path: &str, reads: &ReadBudget) -> Option<Value> {
    if reads.left() <= MAX_SIDECAR_BYTES as u64 {
        return None;
    }
    let file = dir.open_relative_file(&sidecar_of(rel_path)).ok()?;
    let loaded = load_bounded(file, MAX_SIDECAR_BYTES).ok();
    let Some(Loaded::Bytes(bytes)) = loaded else {
        // One byte more tells that it is too long.
        reads.charge(MAX_SIDECAR_BYTES as u64 + 1);
        return None;
    };
    reads.charge(bytes.len() as u64);
    let sidecar: Value = serde_json::from_slice(&bytes).ok()?;
    sidecar.is_object().then_some(sidecar)
}

fn text_of(sidecar: &Value, name: &str) -> Option<String> {
    non_empty_str(sidecar.get(name)).map(str::to_owned)
}
