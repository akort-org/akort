//! The mission's live stages in order, each with its checks as the host recorded them.

use std::collections::BTreeMap;

use super::super::live::{self, Stages};
use super::super::watcher::at_utc;
use super::*;
use crate::views::plan::labels::plan_node_title;

const MAX_INDENT: usize = 4;

pub(super) fn render_listed(
    session: &DesktopSession,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let view = live::watch::<Stages>(session, cx);
    let listed = match live::ready(&view, cx) {
        Ok(listed) => listed,
        Err(instead) => return vec![instead],
    };
    let mut parts = live::notices(&view, bump, cx);
    if listed.stages.rows.is_empty() {
        parts.push(
            components::empty_state(
                "list-checks",
                "No stages yet",
                "No agent or plan node in this thread has stages.",
            )
            .into_any_element(),
        );
    } else {
        let mut list = card().child(section_header("Stages and checks", bump));
        for placed in in_order(&listed.stages.rows) {
            list = list
                .child(components::hairline_h())
                .child(stage_block(session, &placed, &listed, &view, bump, cx));
        }
        parts.push(list.into_any_element());
    }
    if listed.unplaced > 0 {
        let text = match listed.unplaced {
            1 => "1 stage on this host has an owner that isn't in any loaded thread, so it may belong to this one.".to_owned(),
            n => format!("{n} stages on this host have an owner that isn't in any loaded thread, so some may belong to this one."),
        };
        parts.push(
            card()
                .child(section_header("Stages of an unresolved thread", bump))
                .child(note(text, bump))
                .into_any_element(),
        );
    }
    parts
}

fn note(text: impl Into<SharedString>, bump: f32) -> gpui::Div {
    components::text(theme::size::CHROME_SMALL + bump, theme::MUTED, text)
}

fn ref_id(r: &Option<v1::Ref>) -> &str {
    r.as_ref().map_or("", |r| r.id.as_str())
}

struct Placed<'a> {
    stage: &'a v1::Stage,
    depth: usize,
    /// The named parent when it isn't among the listed stages.
    missing_parent: Option<&'a str>,
}

/// By ordinal with children under their parent. Every stage appears exactly once, also in a parent cycle.
fn in_order(stages: &[v1::Stage]) -> Vec<Placed<'_>> {
    let mut order: Vec<usize> = (0..stages.len()).collect();
    order.sort_by_key(|&i| (stages[i].ordinal, ref_id(&stages[i].r#ref)));
    let by_id: BTreeMap<&str, usize> = order
        .iter()
        .map(|&i| (ref_id(&stages[i].r#ref), i))
        .filter(|(id, _)| !id.is_empty())
        .collect();
    let mut children: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    let mut roots = Vec::new();
    for &i in &order {
        match by_id.get(ref_id(&stages[i].parent_stage)) {
            Some(&parent) => children.entry(parent).or_default().push(i),
            None => roots.push(i),
        }
    }
    let mut seen = vec![false; stages.len()];
    let mut placed = Vec::with_capacity(stages.len());
    for start in roots.into_iter().chain(order) {
        let mut stack = vec![(start, 0)];
        while let Some((i, depth)) = stack.pop() {
            if std::mem::replace(&mut seen[i], true) {
                continue;
            }
            let parent = ref_id(&stages[i].parent_stage);
            placed.push(Placed {
                stage: &stages[i],
                depth,
                missing_parent: (!parent.is_empty() && !by_id.contains_key(parent))
                    .then_some(parent),
            });
            let under = children.get(&i).into_iter().flatten().rev();
            stack.extend(under.map(|&child| (child, depth + 1)));
        }
    }
    placed
}

/// The agent's title, else the raw id.
fn agent_name(session: &DesktopSession, id: &str) -> String {
    session
        .agent(id)
        .map(|agent| agent.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or(id)
        .to_owned()
}

fn owner_name(session: &DesktopSession, stage: &v1::Stage) -> String {
    let id = ref_id(&stage.owner);
    if let Some(node) = session.snapshot.plan_nodes.get(id) {
        return plan_node_title(node);
    }
    if let Some(mission) = session.snapshot.missions.get(id) {
        let title = mission.title.trim();
        return if title.is_empty() { id } else { title }.to_owned();
    }
    agent_name(session, id)
}

fn stage_block(
    session: &DesktopSession,
    placed: &Placed<'_>,
    listed: &Stages,
    view: &live::View<Stages>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let stage = placed.stage;
    let count = format!("{} of {} required", stage.satisfied, stage.required);
    let tone = if stage.required > 0 && stage.satisfied >= stage.required {
        components::Tone::Positive
    } else {
        components::Tone::Neutral
    };
    let block = div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .pl(px(20.0 * placed.depth.min(MAX_INDENT) as f32))
        .child(status_row(
            components::title(theme::size::CHROME + bump, stage.name.clone()),
            &owner_name(session, stage),
            "",
            badge(count, tone, bump),
            bump,
        ))
        .children(placed.missing_parent.map(|id| {
            note(
                format!("Part of stage {id}, which isn't in this list."),
                bump,
            )
        }));
    match listed.checks.get(ref_id(&stage.r#ref)) {
        None => block.child(note("The checks of this stage were not read.", bump)),
        Some(checks) => block.children(check_rows(
            session,
            &checks.rows,
            checks.cut,
            view,
            bump,
            cx,
        )),
    }
}

fn check_rows(
    session: &DesktopSession,
    checks: &[v1::StageCheck],
    cut: Option<usize>,
    view: &live::View<Stages>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<gpui::Div> {
    let mut sorted: Vec<&v1::StageCheck> = checks.iter().collect();
    sorted.sort_by_key(|check| (check.ordinal, ref_id(&check.r#ref)));
    let mut rows: Vec<gpui::Div> = sorted
        .into_iter()
        .map(|check| check_row(session, check, view, bump, cx))
        .collect();
    match cut {
        Some(read) => rows.push(note(
            format!("Only the first {read} checks of this stage were read."),
            bump,
        )),
        None if rows.is_empty() => rows.push(note("This stage has no checks.", bump)),
        None => {}
    }
    rows
}

fn check_row(
    session: &DesktopSession,
    check: &v1::StageCheck,
    view: &live::View<Stages>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> gpui::Div {
    let small = theme::size::CHROME_SMALL + bump;
    let (icon, color, status, tone) = if check.waiver.is_some() {
        ("circle-dot", theme::MUTED, "Waived", components::Tone::Warn)
    } else if check.satisfied {
        (
            "circle-check",
            AgentState::Running.color(),
            "Met",
            components::Tone::Positive,
        )
    } else {
        ("circle", theme::TERTIARY, "Open", components::Tone::Neutral)
    };
    let row = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.0))
        .child(components::icon(icon, 13.0, color))
        .child(
            components::text(theme::size::CHROME + bump, theme::BODY, check.name.clone())
                .flex_1()
                .min_w_0()
                .truncate(),
        )
        .child(badge(status, tone, bump).flex_none());
    div()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .child(row)
        .child(components::text(
            small,
            theme::TERTIARY,
            check_facts(session, check),
        ))
        .children(waive::waive(check, view, bump, cx))
}

fn check_facts(session: &DesktopSession, check: &v1::StageCheck) -> String {
    let need = if check.required {
        "required"
    } else {
        "optional"
    };
    let mut facts = vec![need.to_owned()];
    if !check.expected_kind.is_empty() {
        facts.push(format!("expects {}", check.expected_kind));
    }
    if let Some(evidence) = check.evidence_ref.as_ref().filter(|r| !r.id.is_empty()) {
        facts.push(format!("evidence {} {}", evidence.kind, evidence.id));
    } else if check.satisfied && check.waiver.is_none() {
        facts.push("no evidence recorded".to_owned());
    }
    if let Some(waiver) = &check.waiver {
        let who = agent_name(session, &waiver.actor_id);
        let when = waiver
            .waived_at
            .as_ref()
            .map_or("at an unknown time".to_owned(), |at| at_utc(at.seconds));
        facts.push(format!("waived by {who}, {when}: {}", waiver.reason));
    } else if let Some(by) = check.verified_by.as_deref().filter(|by| !by.is_empty()) {
        facts.push(format!("recorded by {}", agent_name(session, by)));
    }
    facts.join(" · ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage(id: &str, parent: &str, ordinal: u64) -> v1::Stage {
        let reference = |id: &str| {
            (!id.is_empty()).then(|| v1::Ref {
                id: id.to_owned(),
                ..Default::default()
            })
        };
        v1::Stage {
            r#ref: reference(id),
            parent_stage: reference(parent),
            ordinal,
            ..Default::default()
        }
    }

    #[test]
    fn stages_nest_by_ordinal_and_none_is_lost() {
        let stages = [
            stage("b", "", 2),
            stage("a2", "a", 2),
            stage("a", "", 1),
            stage("a1", "a", 1),
            stage("orphan", "gone", 3),
            stage("loop1", "loop2", 4),
            stage("loop2", "loop1", 5),
            stage("", "", 6),
        ];
        let placed: Vec<_> = in_order(&stages)
            .iter()
            .map(|p| (ref_id(&p.stage.r#ref), p.depth, p.missing_parent))
            .collect();
        assert_eq!(
            placed,
            [
                ("a", 0, None),
                ("a1", 1, None),
                ("a2", 1, None),
                ("b", 0, None),
                ("orphan", 0, Some("gone")),
                ("", 0, None),
                ("loop1", 0, None),
                ("loop2", 1, None),
            ]
        );
    }
}
