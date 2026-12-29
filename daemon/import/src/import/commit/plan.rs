// SPDX-License-Identifier: AGPL-3.0-only
//! Writes the todos, plan and pull request lanes of an imported tree.

use std::collections::{HashMap, HashSet};

use akort_proto::v1;

use super::tree::{Placed, Scrubber, initial_node_meta};
use crate::import::source::scrub_session_text;
use crate::import::umcode::{LoadedPr, LoadedTree};
use crate::state::Entity;
use crate::storage::Tx;

/// Pull requests stored before or during this import, by lowercase repository and number.
pub(super) struct StoredPrs(HashSet<(String, u64)>);

/// The pull requests of one tree that may be written, and why the others are not.
pub(super) struct ChosenPrs<'a> {
    pub write: Vec<&'a LoadedPr>,
    pub already_linked: u32,
    pub invalid: u32,
}

impl StoredPrs {
    pub(super) fn load(tx: &Tx) -> Self {
        let rows = tx.rows::<v1::PullRequest>().values();
        Self(rows.map(|pr| pr_key(&pr.repo_id, pr.number)).collect())
    }

    /// Claims every free pull request of `tree`; a stored one is never written again.
    pub(super) fn choose<'a>(&mut self, tree: &'a LoadedTree) -> ChosenPrs<'a> {
        let mut chosen = ChosenPrs {
            write: Vec::new(),
            already_linked: 0,
            invalid: 0,
        };
        for pr in &tree.prs {
            if pr.number == 0 || !is_plain_id(&pr.repo_id) || !is_plain_id(&pr.forge_key) {
                chosen.invalid += 1;
            } else if self.0.insert(pr_key(&pr.repo_id, pr.number)) {
                chosen.write.push(pr);
            } else {
                chosen.already_linked += 1;
            }
        }
        chosen
    }
}

fn pr_key(repo_id: &str, number: u64) -> (String, u64) {
    (repo_id.to_lowercase(), number)
}

/// An identity is written as it is or not at all, so one the scrub would change is refused.
fn is_plain_id(raw: &str) -> bool {
    let scrubbed = scrub_session_text(raw);
    !raw.is_empty() && scrubbed.fully_scrubbed && scrubbed.text == raw
}

pub(super) fn put_work(
    tx: &mut Tx,
    at: &Placed,
    tree: &LoadedTree,
    prs: &[&LoadedPr],
    scrub: &mut Scrubber,
    created: &mut Vec<v1::Ref>,
) {
    put_todos(tx, at, tree, scrub, created);

    let mut node_ids = Vec::with_capacity(tree.plan_nodes.len());
    for node in &tree.plan_nodes {
        let title = scrub.title(&node.title);
        let owner = node.owner.map(|slot| at.agent(slot));
        let id = put_node(tx, at, title, node.kind, node.done, owner, created);
        node_ids.push(id);
    }
    let lane_ids: Vec<String> = prs
        .iter()
        .map(|pr| {
            let title = scrub.title(&pr.lane_title);
            let owner = Some(at.agent(pr.owner));
            put_node(tx, at, title, v1::PlanNodeKind::Lane, true, owner, created)
        })
        .collect();

    for &(prerequisite, dependent) in &tree.plan_edges {
        let id = tx.next_id("edge");
        let edge_ref = tx.make_ref(v1::Edge::KIND, &id, 1);
        tx.put(v1::Edge {
            r#ref: Some(edge_ref.clone()),
            prerequisite_id: node_ids[prerequisite].clone(),
            dependent_id: node_ids[dependent].clone(),
            required_output: String::new(),
        });
        created.push(edge_ref);
    }
    for finding in &tree.findings {
        let id = tx.next_id("finding");
        let finding_ref = tx.make_ref(v1::Finding::KIND, &id, 1);
        tx.put(v1::Finding {
            r#ref: Some(finding_ref.clone()),
            lane_id: node_ids[finding.node].clone(),
            summary: scrub.text(&finding.summary),
            severity: finding.severity.map(|severity| severity as i32),
            state: Some(finding.state as i32),
            disposition: finding.disposition.map(|choice| choice as i32),
            reason: finding.reason.as_deref().map(|text| scrub.text(text)),
            revisit_when: finding.revisit_when.as_deref().map(|text| scrub.text(text)),
            ..Default::default()
        });
        created.push(finding_ref);
    }
    for (pr, lane_id) in prs.iter().zip(&lane_ids) {
        put_pr(tx, pr, lane_id, scrub, created);
    }
}

fn put_todos(
    tx: &mut Tx,
    at: &Placed,
    tree: &LoadedTree,
    scrub: &mut Scrubber,
    created: &mut Vec<v1::Ref>,
) {
    let mut ordinals: HashMap<&str, u64> = HashMap::new();
    for todo in &tree.todos {
        let agent_id = at.agent(todo.agent);
        let ordinal = ordinals.entry(agent_id).or_default();
        *ordinal += 1;
        let id = tx.next_id("todo");
        let todo_ref = tx.make_ref(v1::Todo::KIND, &id, 1);
        tx.put(v1::Todo {
            r#ref: Some(todo_ref.clone()),
            agent_id: agent_id.to_owned(),
            ordinal: *ordinal,
            title: scrub.title(&todo.title),
            state: Some(todo.state as i32),
            reason: todo.reason.as_deref().map(|text| scrub.text(text)),
            unblock_when: todo.unblock_when.as_deref().map(|text| scrub.text(text)),
        });
        created.push(todo_ref);
    }
}

/// A finished node opts out of pull requests, so it can never land; no node carries a verdict.
fn put_node(
    tx: &mut Tx,
    at: &Placed,
    title: String,
    kind: v1::PlanNodeKind,
    done: bool,
    owner: Option<&str>,
    created: &mut Vec<v1::Ref>,
) -> String {
    let id = tx.next_id("node");
    let meta = initial_node_meta(&at.mission_id, done);
    tx.internal().nodes.insert(id.clone(), meta);
    tx.put(v1::PlanNode {
        id: id.clone(),
        revision: 1,
        kind: Some(kind as i32),
        owner: owner.unwrap_or_default().to_owned(),
        gate_ref: Some(tx.make_ref("lane_blockers", &id, 0)),
        title: Some(title),
        requires_pr: done.then_some(false),
        ..Default::default()
    });
    created.push(tx.make_ref(v1::PlanNode::KIND, &id, 1));
    id
}

fn put_pr(
    tx: &mut Tx,
    pr: &LoadedPr,
    lane_id: &str,
    scrub: &mut Scrubber,
    created: &mut Vec<v1::Ref>,
) {
    let id = format!("pr-{}-{}", pr.repo_id, pr.number);
    let pr_ref = tx.make_ref(v1::PullRequest::KIND, &id, 1);
    let queue_state = if pr.merged {
        v1::MergeQueueState::Merged
    } else {
        v1::MergeQueueState::NotQueued
    };
    tx.put(v1::PullRequest {
        r#ref: Some(pr_ref.clone()),
        forge_key: pr.forge_key.clone(),
        repo_id: pr.repo_id.clone(),
        number: pr.number,
        lane_id: lane_id.to_owned(),
        base: scrub.text(&pr.base),
        branch: scrub.text(&pr.branch),
        queue_state: Some(queue_state as i32),
        gate_ref: Some(tx.make_ref("lane_blockers", lane_id, 0)),
        watched: false,
        ..Default::default()
    });
    created.push(pr_ref);
}
