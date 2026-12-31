//! The steps of the open mission that have or need a design, and the strip that switches between them.

use std::collections::BTreeSet;

use akort_client::StoreSnapshot;

use super::akdesign::AkDesignSource;
use super::thread_designs::Listed;
use super::*;
use akort_ui_session::design_gates::{GateList, GateLoad};
use akort_ui_session::session::design_node_mission_id;

/// Two rows of chips and a bit of the third, so that it shows there is more.
const STRIP_MAX_H: f32 = 72.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Step {
    pub node_id: String,
    pub title: String,
    pub is_blocked: bool,
}

pub(super) fn title_of(snapshot: &StoreSnapshot, node_id: &str) -> String {
    let node = snapshot.plan_nodes.get(node_id);
    node.and_then(|node| node.title.clone())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| node_id.to_owned())
}

/// The form of the step that the owner's decisions are about; `None` while the step is not loaded.
pub(super) fn structural_revision(snapshot: &StoreSnapshot, node_id: &str) -> Option<u64> {
    let node = snapshot.plan_nodes.get(node_id)?;
    Some(node.structural_revision)
}

pub(super) fn mission_of(snapshot: &StoreSnapshot, node_id: &str) -> Option<String> {
    match snapshot.design_gate_needs.get(node_id) {
        Some(need) => Some(need.mission_id.clone()),
        None => design_node_mission_id(snapshot, node_id, ""),
    }
}

/// Whether the owner may keep looking at a step that they opened themselves.
pub(super) fn is_open_to(snapshot: &StoreSnapshot, node_id: &str, mission_id: &str) -> bool {
    match mission_of(snapshot, node_id) {
        Some(mission) => mission == mission_id,
        None => snapshot.plan_nodes.contains_key(node_id),
    }
}

/// A gate that was only asked for says nothing; one with a design or a decision does.
fn says_something(gate: &v1::DesignGate) -> bool {
    let artifact = gate.artifact.as_ref();
    artifact.is_some_and(|artifact| artifact.source.is_some())
        || gate.state() != v1::DesignGateState::Pending
}

/// Every step of the mission with something to show: the blocked ones in plan order, then the others.
pub(super) fn steps(snapshot: &StoreSnapshot, mission_id: &str) -> Vec<Step> {
    if mission_id.is_empty() {
        return Vec::new();
    }
    let mut steps: Vec<Step> = design_gates::blocked(snapshot, mission_id)
        .into_iter()
        .map(|step| Step {
            node_id: step.node_id,
            title: step.title,
            is_blocked: true,
        })
        .collect();
    let mut known: BTreeSet<String> = steps.iter().map(|step| step.node_id.clone()).collect();
    let listed = snapshot.design_gate_needs.keys();
    let decided = snapshot
        .design_gates
        .iter()
        .filter(|(_, gate)| says_something(gate))
        .map(|(node_id, _)| node_id);
    let attached = snapshot
        .design_artifacts
        .values()
        .map(|artifact| &artifact.node_id);
    for node_id in listed.chain(decided).chain(attached) {
        if node_id.is_empty() || known.contains(node_id) {
            continue;
        }
        if mission_of(snapshot, node_id).as_deref() == Some(mission_id) {
            known.insert(node_id.clone());
            steps.push(Step {
                node_id: node_id.clone(),
                title: title_of(snapshot, node_id),
                is_blocked: false,
            });
        }
    }
    steps
}

/// What the strip marks as the one on screen.
#[derive(Clone, Copy)]
pub(super) enum Current<'a> {
    Step(&'a str),
    Preview(&'a AkDesignSource),
    Nothing,
}

impl Current<'_> {
    fn is_step(self, node_id: &str) -> bool {
        matches!(self, Self::Step(shown) if shown == node_id)
    }

    fn is_design(self, source: &AkDesignSource) -> bool {
        use AkDesignSource::WorkspaceFile;
        let Self::Preview(shown) = self else {
            return false;
        };
        match (shown, source) {
            // A link in the chat names the project, and the list here leaves it to the mission.
            (
                WorkspaceFile { rel_path, .. },
                WorkspaceFile {
                    rel_path: listed, ..
                },
            ) => rel_path == listed,
            _ => shown == source,
        }
    }
}

pub(super) fn retry_list_button(cx: &mut Context<DesktopSession>) -> gpui::Stateful<gpui::Div> {
    components::secondary_button("design-list-retry", "Retry")
        .debug_selector(|| "design-list-retry".to_owned())
        .on_click(cx.listener(|session, _: &ClickEvent, _, cx| {
            let mission_id = session.active_mission_id.clone();
            design_gates::reload(&mission_id, cx);
        }))
}

pub(super) fn step_chip(
    id: String,
    step: &Step,
    is_current: bool,
    on_pick: impl Fn(&str, &mut Context<DesktopSession>) + 'static,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let node_id = step.node_id.clone();
    let mark = step
        .is_blocked
        .then(|| components::icon("clock", 11.0, AgentState::NeedsYou.color()));
    components::pill_chip(step.title.clone(), is_current)
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .gap(px(4.0))
        .max_w(px(280.0))
        .overflow_hidden()
        .cursor_pointer()
        .children(mark)
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| on_pick(&node_id, cx)))
}

fn design_chip(
    index: usize,
    source: &Arc<AkDesignSource>,
    is_current: bool,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<gpui::Div> {
    let id = format!("design-thread-{index}");
    let opened = Arc::clone(source);
    components::pill_chip(source.display_title(), is_current)
        .id(SharedString::from(id.clone()))
        .debug_selector(move || id)
        .max_w(px(280.0))
        .overflow_hidden()
        .cursor_pointer()
        .on_click(cx.listener(move |session, _: &ClickEvent, _, cx| {
            open_akdesign_source(session, (*opened).clone(), cx);
        }))
}

/// What is wrong with the list, and whether it is worth a strip of its own.
fn notice(list: &GateList) -> Option<(String, bool)> {
    match &list.load {
        GateLoad::Failed(reason) => Some((format!("The steps may be out of date: {reason}"), true)),
        GateLoad::Loading => Some(("Looking for designs".to_owned(), false)),
        GateLoad::Loaded if list.cut => Some((
            "This plan has more steps than Akort can list here".to_owned(),
            true,
        )),
        GateLoad::Loaded => list.stale.then(|| ("Updating".to_owned(), false)),
    }
}

/// `None` when there is nothing else to switch to and nothing wrong with the list.
pub(super) fn render_switcher(
    list: &GateList,
    steps: &[Step],
    thread: &Listed,
    current: Current<'_>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<AnyElement> {
    let has_others = steps.iter().any(|step| !current.is_step(&step.node_id))
        || thread
            .designs
            .iter()
            .any(|design| !current.is_design(design));
    let notice = notice(list).filter(|(_, is_problem)| has_others || *is_problem);
    if !has_others && notice.is_none() {
        return None;
    }
    let mut chips: Vec<AnyElement> = Vec::new();
    for step in steps {
        let id = format!("design-node-{}", step.node_id);
        let pick = |node_id: &str, cx: &mut Context<DesktopSession>| {
            select_node(Some(node_id.to_owned()), cx);
        };
        let chip = step_chip(id, step, current.is_step(&step.node_id), pick, cx);
        chips.push(chip.into_any_element());
    }
    if !thread.designs.is_empty() {
        chips.push(quiet("In this thread", bump).into_any_element());
    }
    for (index, design) in thread.designs.iter().enumerate() {
        let chip = design_chip(index, design, current.is_design(design), cx);
        chips.push(chip.into_any_element());
    }
    if thread.left_out > 0 {
        let more = format!("{} older not listed", thread.left_out);
        chips.push(quiet(more, bump).into_any_element());
    }
    let is_failed = matches!(list.load, GateLoad::Failed(_));
    let retry = is_failed.then(|| retry_list_button(cx));
    let problem = match notice {
        Some((text, true)) => {
            let text = quiet(text, bump).flex_1().min_w_0().truncate();
            Some(row(8.0).child(text).children(retry))
        }
        // Among the chips, so that a refresh does not move the design.
        Some((text, false)) => {
            chips.push(quiet(text, bump).into_any_element());
            None
        }
        None => None,
    };
    let strip = (!chips.is_empty()).then(|| {
        row(6.0)
            .id("design-steps")
            .debug_selector(|| "design-steps".to_owned())
            .flex_wrap()
            .max_h(px(STRIP_MAX_H))
            .overflow_y_scroll()
            .children(chips)
    });
    Some(
        col(6.0)
            .flex_none()
            .px(px(16.0))
            .py(px(8.0))
            .border_b_1()
            .border_color(theme::HAIRLINE)
            .children(strip)
            .children(problem)
            .into_any_element(),
    )
}

/// The whole pane when no step and no preview is open.
pub(super) fn render_nothing_open(
    list: &GateList,
    has_designs: bool,
    cx: &mut Context<DesktopSession>,
) -> AnyElement {
    let (icon, heading, body) = match &list.load {
        _ if has_designs => (
            "drafting-compass",
            "Pick a design",
            "The designs of this thread are listed above.".to_owned(),
        ),
        GateLoad::Failed(reason) => (
            "triangle-alert",
            "The designs could not be listed",
            reason.clone(),
        ),
        GateLoad::Loading => (
            "drafting-compass",
            "Looking for designs",
            "Checking which steps need one.".to_owned(),
        ),
        GateLoad::Loaded => (
            "drafting-compass",
            "No step needs a design",
            "A step that changes UI files shows up here, and so does any design that is attached to a step or linked in this thread."
                .to_owned(),
        ),
    };
    let is_failed = !has_designs && matches!(list.load, GateLoad::Failed(_));
    let retry = is_failed.then(|| div().pt(px(8.0)).child(retry_list_button(cx)));
    components::empty_state(icon, heading, body)
        .debug_selector(|| "design-nothing-open".to_owned())
        .children(retry)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use akort_client::DesignGateNeed;

    use super::*;

    fn need(mission_id: &str, block: Option<v1::DesignGateBlock>) -> DesignGateNeed {
        DesignGateNeed {
            mission_id: mission_id.to_owned(),
            required: true,
            block,
            unverified: false,
            ui_scopes: Vec::new(),
            step_changed: false,
        }
    }

    #[test]
    fn all_steps_of_one_mission_are_listed_with_the_blocked_ones_first() {
        let blocked = Some(v1::DesignGateBlock::NoDesign);
        let mut needs = std::collections::BTreeMap::new();
        for n in 0..12 {
            let block = blocked.filter(|_| n >= 3);
            needs.insert(format!("a-{n:02}"), need("a", block));
        }
        needs.insert("b-0".to_owned(), need("b", blocked));
        let asked_only = v1::DesignGate {
            target: Some(v1::Target {
                mission_id: Some("a".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let skipped = v1::DesignGate {
            state: Some(v1::DesignGateState::Waived as i32),
            ..asked_only.clone()
        };
        let gates = [("asked", asked_only), ("skipped", skipped)];
        let snapshot = StoreSnapshot {
            design_gate_needs: Arc::new(needs),
            design_gates: Arc::new(gates.map(|(id, gate)| (id.to_owned(), gate)).into()),
            ..Default::default()
        };
        let listed = steps(&snapshot, "a");
        assert_eq!(listed.len(), 13);
        assert!(listed[..9].iter().all(|step| step.is_blocked));
        assert!(listed[9..].iter().all(|step| !step.is_blocked));
        assert_eq!(listed[0].node_id, "a-03");
        assert_eq!(listed[12].node_id, "skipped");
        assert_eq!(steps(&snapshot, "b").len(), 1);
        assert_eq!(steps(&snapshot, ""), []);
    }
}
