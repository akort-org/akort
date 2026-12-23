//! Live file owners by lane and grant, and the live worktrees.

use std::collections::BTreeMap;

use super::super::leases::held_for;
use super::super::live::{self, Ownership};
use super::actions::{self, Grant};
use super::*;
use crate::views::plan::labels::plan_node_title;
use crate::views::plan::locks::WorktreeRow;

pub(super) fn render_owned(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let view = live::watch::<Ownership>(session, cx);
    let owned = match live::ready(&view, cx) {
        Ok(owned) => owned,
        Err(instead) => return instead,
    };
    let mut body = page_body().children(live::notices(&view, bump, cx));
    if live::Feed::is_empty(&*owned) {
        body = body.child(components::empty_state(
            "shield-check",
            "No files owned yet",
            "No agent in this thread holds files or a worktree.",
        ));
    } else {
        let mut files = card().child(section_header("File owners", bump));
        if owned.locks.rows.is_empty() {
            files = files.child(note("No agent in this thread holds files.", bump));
        } else if owned.locks.cut.is_some() {
            files = files.child(note(
                "Files can't be released here while this list is incomplete: releasing frees every file of a grant, and some may not be shown.",
                bump,
            ));
        }
        let mut lanes: BTreeMap<&str, Vec<&v1::FileLock>> = BTreeMap::new();
        for lock in &owned.locks.rows {
            lanes.entry(&lock.holder_lane_id).or_default().push(lock);
        }
        for (lane_id, locks) in lanes {
            files = files.child(components::hairline_h()).child(lane_files(
                session, lane_id, &locks, &owned, &view, bump, cx,
            ));
        }
        body = body.child(files);
        if !owned.unresolved.is_empty() {
            let mut list = card()
                .child(section_header("Files with an unresolved owner", bump))
                .child(note(
                    "The holder isn't in any loaded thread, so these may belong to another one. They can't be released from here.",
                    bump,
                ));
            for lock in &owned.unresolved {
                list = list.child(components::hairline_h()).child(lock_row(
                    session,
                    lock,
                    badge("Unresolved", components::Tone::Warn, bump),
                    bump,
                ));
            }
            body = body.child(list);
        }
        if !owned.worktrees.is_empty() {
            body = body.child(worktree_card("Worktrees", &owned.worktrees, bump));
        }
        if !owned.unplaced_worktrees.is_empty() {
            body = body.child(worktree_card(
                "Worktrees of an unresolved thread",
                &owned.unplaced_worktrees,
                bump,
            ));
        }
    }
    page("details-ownership-scroll")
        .child(body)
        .into_any_element()
}

fn note(text: impl Into<SharedString>, bump: f32) -> gpui::Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, text)
}

/// The holding node's title, or the agent's when an agent holds it directly, else the raw id.
fn holder_name(session: &DesktopSession, holder_id: &str) -> String {
    if let Some(node) = session.snapshot.plan_nodes.get(holder_id) {
        return plan_node_title(node);
    }
    session
        .agent(holder_id)
        .map(|agent| agent.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or(if holder_id.is_empty() {
            "No holder recorded"
        } else {
            holder_id
        })
        .to_owned()
}

fn lane_files(
    session: &DesktopSession,
    lane_id: &str,
    locks: &[&v1::FileLock],
    owned: &Ownership,
    view: &live::View<Ownership>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let holder = holder_name(session, lane_id);
    let busy = view.busy.as_deref();
    let mut grants: BTreeMap<&str, Vec<&v1::FileLock>> = BTreeMap::new();
    for lock in locks {
        let id = lock
            .grant_ref
            .as_ref()
            .map_or("", |grant| grant.id.as_str());
        grants.entry(id).or_default().push(lock);
    }
    let mut lane = div().flex().flex_col().gap(px(12.0));
    for locks in grants.values() {
        for lock in locks {
            let contested = owned
                .conflicts
                .iter()
                .any(|c| c.repo_id == lock.repo_id && c.path == lock.canonical_path);
            let status = if contested {
                badge("Conflict", components::Tone::Danger, bump)
            } else {
                badge("Owned", components::Tone::Neutral, bump)
            };
            lane = lane.child(lock_row(session, lock, status, bump));
        }
        let version = owned
            .lane_version(lane_id)
            .filter(|_| owned.locks.cut.is_none());
        if let Some(grant) = version.and_then(|version| Grant::of(locks, version)) {
            lane = lane.child(actions::release(&grant, &holder, busy, bump, cx));
        }
    }
    let rejected = view.action_error.is_some();
    lane.children(actions::add_file(
        session, lane_id, locks, &holder, busy, rejected, bump, cx,
    ))
}

fn lock_row(
    session: &DesktopSession,
    lock: &v1::FileLock,
    status: gpui::Div,
    bump: f32,
) -> gpui::Div {
    let small = theme::size::CHROME_SMALL + bump;
    let grant = lock.grant_ref.as_ref().filter(|grant| !grant.id.is_empty());
    let facts = [
        if lock.repo_id.is_empty() {
            "repo not recorded".to_owned()
        } else {
            lock.repo_id.clone()
        },
        format!("ownership v{}", lock.ownership_version),
        held_for(
            lock.acquired_at.as_ref().map(|at| at.seconds),
            chrono::Utc::now().timestamp(),
        ),
        grant.map_or("no grant recorded".to_owned(), |g| {
            format!("grant {}", g.id)
        }),
    ];
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(status_row(
            components::mono(small, theme::INK, lock.canonical_path.clone()),
            &holder_name(session, &lock.holder_lane_id),
            "",
            status,
            bump,
        ))
        .child(components::text(small, theme::TERTIARY, facts.join(" · ")))
}

fn worktree_card(title: &'static str, rows: &[WorktreeRow], bump: f32) -> gpui::Div {
    let small = theme::size::CHROME_SMALL + bump;
    let mut list = card().child(section_header(title, bump));
    for row in rows {
        list = list.child(components::hairline_h()).child(status_row(
            components::mono(small, theme::INK, row.branch.clone()),
            &row.owner,
            &row.repo,
            components::text(small, theme::TERTIARY, row.status.clone()),
            bump,
        ));
    }
    list
}
