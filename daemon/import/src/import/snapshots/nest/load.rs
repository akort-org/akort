// SPDX-License-Identifier: AGPL-3.0-only
//! Opens the kept child files again and turns them into the agents of a loaded tree.

#[cfg(test)]
use std::collections::BTreeMap;

use super::{Child, ChildMap, Identity, Nested, count};
use crate::error::Rejection;
use crate::import::commit::source_display_name;
use crate::import::snapshots::dir::Dir;
use crate::import::snapshots::header::{HeadRecords, MAX_HEAD_BYTES, ReadBudget};
use crate::import::snapshots::session::{RawTurns, SessionFile};
use crate::import::snapshots::types::{LoadedThreadTurns, MigrationTurn};
use crate::import::snapshots::{MAX_TITLE_BYTES, scrubbed_turn};
use crate::import::source::SourceKind;
use crate::import::t3::{
    FALLBACK_ROLE, MAX_CHILD_TURN_BYTES, bounded_turn, role_key, shown, turn_share,
};
use crate::import::umcode::{AgentSlot, LoadedAgent, LoadedTree, SYSTEM_ROLE, Tally, TreeOutline};

const MAX_CHILD_TAIL_BYTES: u64 = 1024 * 1024;
const MAX_LOAD_BYTES: u64 = 256 * 1024 * 1024;
const UNTITLED: &str = "Subagent";

/// What the start of a child file says when it is opened again.
pub(in crate::import::snapshots) enum Recheck {
    Child(Identity),
    /// Readable, but no longer a subagent.
    Other,
    Unread,
}

/// How a source reads its child files.
pub(in crate::import::snapshots) trait ChildFormat {
    /// Reads the identity again, by the same rules as the scan, from the handle the turns come from.
    fn recheck(&self, records: &mut HeadRecords<'_>, child: &Child) -> Recheck;

    /// The newest `max_turns` messages in the last `tail_bytes` of the file.
    fn turns(
        &self,
        file: &SessionFile,
        tail_bytes: u64,
        max_turns: usize,
    ) -> Result<RawTurns, Rejection>;
}

/// Loads the trees of all `loaded` roots at once.
#[cfg(test)]
pub(super) fn load_trees(
    source: SourceKind,
    dir: &Dir,
    children: &ChildMap,
    format: &impl ChildFormat,
    loaded: &mut BTreeMap<String, LoadedThreadTurns>,
) {
    load_trees_within(MAX_LOAD_BYTES, source, dir, children, format, loaded);
}

#[cfg(test)]
pub(super) fn load_trees_within(
    max_bytes: u64,
    source: SourceKind,
    dir: &Dir,
    children: &ChildMap,
    format: &impl ChildFormat,
    loaded: &mut BTreeMap<String, LoadedThreadTurns>,
) {
    let selected = loaded.keys().map(String::as_str);
    let mut loader = TreeLoader::within(max_bytes, source, dir, children, format, selected);
    for (path, turns) in loaded.iter_mut() {
        loader.add(path, turns);
    }
    loader.report();
}

/// Adds agent trees to loaded roots; its budget covers all selected roots, however they are batched.
pub(in crate::import::snapshots) struct TreeLoader<'a, F> {
    source: SourceKind,
    dir: &'a Dir,
    children: &'a ChildMap,
    format: &'a F,
    /// For identities and transcripts together.
    budget: ReadBudget,
    /// Kept back for the identities still to be checked. The scan paid for all of them within the same
    /// limit, so none runs out here, whatever is selected.
    identity_bytes: u64,
    files_left: usize,
    max_turns: usize,
    max_bytes: usize,
    totals: Totals,
}

enum Read {
    Turns(RawTurns),
    Missing,
    Changed,
}

impl<'a, F: ChildFormat> TreeLoader<'a, F> {
    /// `dir` is the root of the source, `selected` every root that will be added.
    pub(in crate::import::snapshots) fn new<'p>(
        source: SourceKind,
        dir: &'a Dir,
        children: &'a ChildMap,
        format: &'a F,
        selected: impl Iterator<Item = &'p str>,
    ) -> Self {
        Self::within(MAX_LOAD_BYTES, source, dir, children, format, selected)
    }

    fn within<'p>(
        max_bytes: u64,
        source: SourceKind,
        dir: &'a Dir,
        children: &'a ChildMap,
        format: &'a F,
        selected: impl Iterator<Item = &'p str>,
    ) -> Self {
        let selected = selected.filter_map(|path| children.roots.get(path));
        let selected: Vec<&Child> = selected.flat_map(|nested| &nested.children).collect();
        // Over all kept children, not only the selected ones, as for Umcode.
        let all = children.roots.values().map(|nested| nested.children.len());
        let share = turn_share(all.sum());
        Self {
            source,
            dir,
            children,
            format,
            budget: ReadBudget::new(max_bytes),
            identity_bytes: selected.iter().map(|child| child.head.identity_bytes).sum(),
            files_left: selected.len(),
            max_turns: share.turns,
            max_bytes: share.bytes,
            totals: Totals::default(),
        }
    }

    /// Adds the tree of the root `path` when it has children.
    pub(in crate::import::snapshots) fn add(&mut self, path: &str, turns: &mut LoadedThreadTurns) {
        let children = self.children;
        let Some(nested) = children.roots.get(path) else {
            return;
        };
        let changed_before = self.totals.changed;
        turns.tree = Some(Box::new(self.tree(nested)));
        if self.totals.changed > changed_before {
            // The commit refuses a selected thread without a session as drifted.
            turns.session = None;
        }
    }

    /// Logs once what all added trees left out.
    pub(in crate::import::snapshots) fn report(&self) {
        self.totals.report(self.source);
    }

    fn tree(&mut self, nested: &Nested) -> LoadedTree {
        // Where the children of each child go: to its agent, or past it when it was dropped.
        let mut slots: Vec<AgentSlot> = Vec::with_capacity(nested.children.len());
        let mut agents = Vec::with_capacity(nested.children.len());
        for child in &nested.children {
            let parent = match child.parent {
                AgentSlot::Root => AgentSlot::Root,
                AgentSlot::Child(above) => slots[above],
            };
            let slot = match self.read(child) {
                Read::Turns(raw) => {
                    agents.push(self.agent(child, parent, raw));
                    AgentSlot::Child(agents.len() - 1)
                }
                Read::Missing => {
                    self.totals.missing += 1;
                    parent
                }
                Read::Changed => {
                    self.totals.changed += 1;
                    parent
                }
            };
            slots.push(slot);
        }
        LoadedTree {
            outline: TreeOutline {
                agents: Tally {
                    found: nested.found,
                    kept: count(agents.len()),
                },
                ..TreeOutline::default()
            },
            agents,
            ..LoadedTree::default()
        }
    }

    /// Every transcript may read an equal part of what the identities leave, so no file starves a later one.
    fn read(&mut self, child: &Child) -> Read {
        let files = self.files_left.max(1) as u64;
        self.files_left = self.files_left.saturating_sub(1);
        let spare = self.budget.left().saturating_sub(self.identity_bytes) / files;
        let own = child.head.identity_bytes;
        self.identity_bytes = self.identity_bytes.saturating_sub(own);
        let Ok(file) = SessionFile::open(self.dir, &child.rel_path) else {
            return Read::Missing;
        };
        // A file that grew is read further ahead, which must not use what others need.
        let head_bytes = MAX_HEAD_BYTES.min(own.saturating_add(spare));
        let Ok(mut records) = self.budget.open(&file, head_bytes) else {
            return Read::Missing;
        };
        match self.format.recheck(&mut records, child) {
            Recheck::Child(identity) if identity == child.head.identity => {}
            Recheck::Child(_) | Recheck::Other => return Read::Changed,
            Recheck::Unread => return Read::Missing,
        }
        drop(records);
        let allowance = self.budget.left().saturating_sub(self.identity_bytes) / files;
        let tail_bytes = MAX_CHILD_TAIL_BYTES.min(allowance).min(file.len());
        self.budget.charge(tail_bytes);
        let turns = self.format.turns(&file, tail_bytes, self.max_turns);
        turns.map_or(Read::Missing, Read::Turns)
    }

    fn agent(&mut self, child: &Child, parent: AgentSlot, raw: RawTurns) -> LoadedAgent {
        let RawTurns {
            turns: messages,
            total,
            cut,
            ..
        } = raw;
        // At most half of the share, so the two newest messages always fit.
        let turn_cap = MAX_CHILD_TURN_BYTES.min(self.max_bytes / 2);
        let mut left = self.max_bytes;
        let mut shortened = 0;
        let mut turns = Vec::new();
        for message in messages.into_iter().rev().take(self.max_turns) {
            let text = message.text.as_bytes();
            let (turn, is_cut) = bounded_turn(message.role, text, message.created_at, turn_cap);
            let Some(turn) = turn else {
                continue;
            };
            if turn.text.len() > left {
                break;
            }
            left -= turn.text.len();
            shortened += usize::from(is_cut);
            turns.push(turn);
        }
        turns.reverse();
        let earlier = total.saturating_sub(turns.len());
        self.totals.messages_found += total;
        self.totals.messages_kept += turns.len();
        self.totals.tails_cut += usize::from(cut);
        self.totals.shortened += shortened;

        let head = &child.head;
        let role_name = head.role_name.as_deref().map(str::trim);
        let role_name = role_name.filter(|name| !name.is_empty());
        let role = role_name.and_then(agent_role);
        match (role, role_name) {
            (Some(_), _) => {}
            (None, Some(_)) => self.totals.roles_unknown += 1,
            (None, None) => self.totals.roles_missing += 1,
        }
        turns.extend(note(
            self.source,
            role_name,
            child.depth,
            (earlier, cut),
            shortened,
        ));
        LoadedAgent {
            source_id: head.identity.source_id.clone(),
            parent,
            title: head.title.clone().unwrap_or_else(|| UNTITLED.to_owned()),
            role_key: role.unwrap_or(FALLBACK_ROLE),
            failed: false,
            provider: head.provider.clone(),
            model: head.model.clone(),
            native_session_id: head.native_session_id.clone(),
            turns,
        }
    }
}

/// The Umcode roles, and the built-in agent types of Claude Code and Codex.
pub(super) fn agent_role(name: &str) -> Option<&'static str> {
    match name {
        "Explore" | "explorer" => Some("researcher"),
        "Plan" => Some("speccer"),
        "code-reviewer" => Some("reviewer"),
        "worker" => Some("implementer"),
        _ => role_key(name),
    }
}

/// The closing system note; `earlier` counts the messages left out, a lower bound when the read was cut.
fn note(
    source: SourceKind,
    role_name: Option<&str>,
    depth: usize,
    (earlier, cut): (usize, bool),
    shortened: usize,
) -> Option<MigrationTurn> {
    let plural = |count: usize| if count == 1 { "" } else { "s" };
    let mut parts = vec![
        format!(
            "Imported from {}; not resumed.",
            source_display_name(source)
        ),
        "Status there: unknown.".to_owned(),
    ];
    if let Some(name) = role_name {
        parts.push(format!("Role: {}.", shown(name, MAX_TITLE_BYTES)));
    }
    parts.push(format!("Depth: {depth}."));
    match (earlier, cut) {
        (0, false) => {}
        (0, true) => parts.push("Earlier messages not imported.".to_owned()),
        (_, true) => parts.push(format!(
            "More than {earlier} earlier message{} not imported.",
            plural(earlier)
        )),
        (_, false) => parts.push(format!(
            "{earlier} earlier message{} not imported.",
            plural(earlier)
        )),
    }
    if shortened > 0 {
        parts.push(format!(
            "{shortened} long text{} shortened.",
            plural(shortened)
        ));
    }
    scrubbed_turn(SYSTEM_ROLE, &parts.join(" "), None)
}

/// Sums over one load, so each reason is logged once.
#[derive(Default)]
struct Totals {
    missing: usize,
    changed: usize,
    messages_found: usize,
    messages_kept: usize,
    /// Files whose older messages were neither read nor counted.
    tails_cut: usize,
    shortened: usize,
    roles_unknown: usize,
    roles_missing: usize,
}

impl Totals {
    fn report(&self, source: SourceKind) {
        let source = source.as_str();
        for (reason, count) in [
            ("subagent_file_missing", self.missing),
            ("subagent_file_changed", self.changed),
        ] {
            if count > 0 {
                tracing::warn!(reason, source, count);
            }
        }
        if self.messages_kept < self.messages_found || self.tails_cut > 0 || self.shortened > 0 {
            tracing::warn!(
                reason = "subagent_turns_capped",
                source,
                found = self.messages_found,
                kept = self.messages_kept,
                files_cut = self.tails_cut,
                shortened = self.shortened
            );
        }
        if self.roles_unknown > 0 || self.roles_missing > 0 {
            tracing::warn!(
                reason = "subagent_role_unknown",
                source,
                count = self.roles_unknown,
                without_role = self.roles_missing
            );
        }
    }
}
