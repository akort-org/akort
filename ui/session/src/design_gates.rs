//! The design gates of the missions on screen: when their lists are read again, and which steps they stop.

use std::collections::{BTreeMap, HashMap};

use akort_client::{ClientError, StoreSnapshot};
use gpui::{Context, EntityId, Global};

use crate::live_slot::{Due, Load, Slot};
use crate::session::DesktopSession;
use crate::v1;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GateLoad {
    Loading,
    Loaded,
    Failed(String),
}

/// How current the gates of one mission are; the rows are in the snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateList {
    pub load: GateLoad,
    /// More steps exist than the client keeps.
    pub cut: bool,
    /// Something changed since these rows were read, and a newer read is not in yet.
    pub stale: bool,
}

/// A step that may not start because of its design.
#[derive(Debug, Clone, PartialEq)]
pub struct BlockedStep {
    pub node_id: String,
    pub title: String,
    pub block: v1::DesignGateBlock,
    pub ui_scopes: Vec<String>,
    /// The design belongs to an earlier structural revision of the step.
    pub step_changed: bool,
}

/// The last read of a list that ended without an error.
#[derive(Debug, Clone, Copy, Default)]
struct Rows {
    /// The epoch its rows were read for; `None` before the first list is in.
    epoch: Option<u64>,
    cut: bool,
    stale: bool,
}

/// By session, then by mission; dropped with the session.
#[derive(Default)]
struct Gates(HashMap<EntityId, HashMap<String, Slot<Rows>>>);

impl Global for Gates {}

fn slot<'a>(mission_id: &str, cx: &'a mut Context<DesktopSession>) -> &'a mut Slot<Rows> {
    let id = cx.entity_id();
    if !cx.default_global::<Gates>().0.contains_key(&id) {
        cx.on_release(move |_, cx| {
            cx.default_global::<Gates>().0.remove(&id);
        })
        .detach();
    }
    let missions = cx.default_global::<Gates>().0.entry(id).or_default();
    let slot = missions.entry(mission_id.to_owned()).or_default();
    slot.show(mission_id);
    slot
}

/// Call once per frame from a surface that shows gates; fetches when one is due.
pub fn watch(
    session: &DesktopSession,
    mission_id: &str,
    cx: &mut Context<DesktopSession>,
) -> GateList {
    let epoch = session.snapshot.design_gate_epoch;
    if mission_id.is_empty() {
        return GateList {
            load: GateLoad::Loaded,
            cut: false,
            stale: false,
        };
    }
    let now = cx.background_executor().now();
    match slot(mission_id, cx).due(epoch, now) {
        Due::Fetch => fetch(session, mission_id, epoch, cx),
        Due::After(wait) if !slot(mission_id, cx).waking => {
            slot(mission_id, cx).waking = true;
            let timer = cx.background_executor().timer(wait);
            let mission_id = mission_id.to_owned();
            cx.spawn(async move |this, cx| {
                timer.await;
                this.update(cx, |_, cx| {
                    slot(&mission_id, cx).waking = false;
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        Due::After(_) | Due::Nothing => {}
    }
    shown(slot(mission_id, cx), epoch)
}

fn fetch(session: &DesktopSession, mission_id: &str, epoch: u64, cx: &mut Context<DesktopSession>) {
    let ticket = slot(mission_id, cx).begin(epoch);
    let task = session.rt.spawn(session.store.design_gates(mission_id));
    let mission_id = mission_id.to_owned();
    cx.spawn(async move |this, cx| {
        let result = match task.await {
            Ok(result) => result,
            Err(error) => Err(ClientError::Transport(error.to_string())),
        };
        this.update(cx, |_, cx| {
            let now = cx.background_executor().now();
            let slot = slot(&mission_id, cx);
            let last = slot.rows.as_deref().copied().unwrap_or_default();
            // No event announces that the host answers again or that the gates came to rest.
            let is_unfinished = match &result {
                Ok(read) => read.stale,
                Err(error) => !error.is_permanent(),
            };
            if let Err(reason) = &result {
                tracing::warn!(
                    code = "design_gates_read_failed",
                    %reason,
                    %mission_id,
                    "design gates not read; the last list stays"
                );
            }
            let rows = result.map(|read| {
                if read.stale {
                    Rows {
                        stale: true,
                        ..last
                    }
                } else {
                    Rows {
                        epoch: Some(epoch),
                        cut: read.cut,
                        stale: false,
                    }
                }
            });
            if slot.settle(ticket, rows.map_err(|error| error.to_string()), now) {
                slot.polling = is_unfinished;
                cx.notify();
            }
        })
        .ok();
    })
    .detach();
}

fn shown(slot: &Slot<Rows>, epoch: u64) -> GateList {
    let rows = slot.rows.as_deref().copied().unwrap_or_default();
    let load = match &slot.load {
        Load::Failed(reason) => GateLoad::Failed(reason.clone()),
        Load::Loaded if rows.epoch.is_some() => GateLoad::Loaded,
        Load::Loaded | Load::Loading | Load::NotLoaded => GateLoad::Loading,
    };
    GateList {
        load,
        cut: rows.cut,
        stale: rows.stale || rows.epoch.is_some_and(|read| read != epoch),
    }
}

/// Reads the list again at once, or right after the read in flight.
pub fn reload(mission_id: &str, cx: &mut Context<DesktopSession>) {
    slot(mission_id, cx).force();
    cx.notify();
}

/// Steps of the mission that may not start because of their design (`block` is set), in plan order.
pub fn blocked(snapshot: &StoreSnapshot, mission_id: &str) -> Vec<BlockedStep> {
    let needs = snapshot.design_gate_needs.iter();
    let mut steps: Vec<BlockedStep> = needs
        .filter(|(_, need)| need.mission_id == mission_id)
        .filter_map(|(node_id, need)| {
            let node = snapshot.plan_nodes.get(node_id);
            let title = node.and_then(|node| node.title.clone());
            Some(BlockedStep {
                node_id: node_id.clone(),
                title: title
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| node_id.clone()),
                block: need.block?,
                ui_scopes: need.ui_scopes.clone(),
                step_changed: need.step_changed,
            })
        })
        .collect();
    if steps.len() > 1 {
        let layers = plan_layers(snapshot);
        // Stable, so steps of one layer stay in ID order, as the plan draws them.
        steps.sort_by_key(|step| layers.get(step.node_id.as_str()).copied().unwrap_or(0));
    }
    steps
}

/// How many steps in a row come before each one at most; the steps of a cycle count as first.
fn plan_layers(snapshot: &StoreSnapshot) -> BTreeMap<&str, usize> {
    let nodes = &snapshot.plan_nodes;
    let mut next: HashMap<&str, Vec<&str>> = HashMap::new();
    let mut waits_for: HashMap<&str, usize> = HashMap::new();
    for edge in snapshot.plan_edges.values() {
        let (from, to) = (edge.prerequisite_id.as_str(), edge.dependent_id.as_str());
        if from != to && nodes.contains_key(from) && nodes.contains_key(to) {
            next.entry(from).or_default().push(to);
            *waits_for.entry(to).or_default() += 1;
        }
    }
    let ids = nodes.keys().map(String::as_str);
    let mut ready: Vec<&str> = ids.filter(|id| !waits_for.contains_key(id)).collect();
    let mut reached: HashMap<&str, usize> = HashMap::new();
    let mut layers = BTreeMap::new();
    while let Some(id) = ready.pop() {
        let layer = reached.get(id).copied().unwrap_or(0);
        layers.insert(id, layer);
        for &to in next.get(id).into_iter().flatten() {
            let at = reached.entry(to).or_default();
            *at = (*at).max(layer + 1);
            if let Some(left) = waits_for.get_mut(to) {
                *left -= 1;
                if *left == 0 {
                    ready.push(to);
                }
            }
        }
    }
    layers
}
