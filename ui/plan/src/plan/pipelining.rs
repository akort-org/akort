//! Speculative-pipelining state of the plan's nodes: when it is fetched, and the reconcile action.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use akort_client::{AkortClient, ClientError, Command};
use gpui::{Context, EntityId, Global};

mod drawer;
mod marks;
mod panel;

pub(super) use marks::{card_marks, list_badges};
pub(super) use panel::{beside_list, over_canvas};

use crate::v1;
use akort_ui_session::live_slot::{Due, Load, Slot};
use akort_ui_session::session::{
    DesktopSession, ErrorOwner, Failure, ReceiptOutcome, WindowKey, classify_receipt,
};

const PAGE_SIZE: u32 = 200;
/// Pages read per fetch; rows past them are reported through `Rows::cut`.
const MAX_PAGES: usize = 10;
const ACTION: &str = "Reconcile";

/// The mission's nodes that have pipelining state.
#[derive(Default)]
struct Rows {
    by_node: BTreeMap<String, Arc<v1::NodePipelining>>,
    /// Rows read when the page cap cut the list.
    cut: Option<usize>,
}

/// A reconcile the user asked for, until a fetch that began after its receipt has shown the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Asked {
    Sending,
    /// The host took it. Its receipt may stay ACCEPTED for good, so only the rows tell when it is over.
    Taken,
    /// Fetch `0` will show it.
    Fetching(u64),
}

/// The state of one mission.
#[derive(Default)]
struct State {
    /// Tells this state from an earlier one of the same mission, whose fetch may still answer.
    number: u64,
    slot: Slot<Rows>,
    asked: HashMap<String, Asked>,
    /// Node and message of the last reconcile that was refused.
    refused: Option<(String, String)>,
}

/// The missions whose Plan is on screen, each with its own state.
#[derive(Default)]
struct Missions {
    by_id: HashMap<String, State>,
    opened: u64,
}

impl Missions {
    /// The state of `mission_id`, dropping missions that are neither `shown` nor awaiting a receipt.
    fn open(&mut self, mission_id: &str, shown: impl Fn(&str) -> bool) -> &mut State {
        self.by_id.retain(|id, state| {
            let sending = state.asked.values().any(|asked| *asked == Asked::Sending);
            let keep = id == mission_id || shown(id) || sending;
            if !keep {
                state.slot.show("");
            }
            keep
        });
        self.by_id.entry(mission_id.to_owned()).or_insert_with(|| {
            self.opened += 1;
            let mut state = State {
                number: self.opened,
                ..State::default()
            };
            state.slot.show(mission_id);
            state
        })
    }
}

/// State per session entity, dropped with it.
#[derive(Default)]
struct Pipelining(HashMap<EntityId, Missions>);

impl Global for Pipelining {}

fn missions<'a>(cx: &'a mut Context<DesktopSession>) -> &'a mut Missions {
    let id = cx.entity_id();
    if !cx.default_global::<Pipelining>().0.contains_key(&id) {
        cx.on_release(move |_, cx| {
            cx.default_global::<Pipelining>().0.remove(&id);
        })
        .detach();
    }
    cx.default_global::<Pipelining>().0.entry(id).or_default()
}

/// `None` for a mission whose Plan is not on screen.
fn state<'a>(mission_id: &str, cx: &'a mut Context<DesktopSession>) -> Option<&'a mut State> {
    missions(cx).by_id.get_mut(mission_id)
}

impl State {
    fn begin(&mut self, revision: u64) -> u64 {
        let ticket = self.slot.begin(revision);
        for asked in self.asked.values_mut() {
            if *asked == Asked::Taken {
                *asked = Asked::Fetching(ticket);
            }
        }
        ticket
    }

    fn settled(&mut self, ticket: u64, loaded: bool) {
        self.asked.retain(|_, asked| {
            if *asked != Asked::Fetching(ticket) {
                return true;
            }
            *asked = Asked::Taken;
            !loaded
        });
    }

    fn polls(&self) -> bool {
        let running = |rows: &Arc<Rows>| rows.by_node.values().any(|row| row.reconcile_running);
        self.asked.values().any(|asked| *asked != Asked::Sending)
            || self.slot.rows.as_ref().is_some_and(running)
    }
}

/// One node's state as shown this frame.
struct NodeState {
    row: Arc<v1::NodePipelining>,
    /// A reconcile is being sent or runs on the host.
    reconciling: bool,
}

impl NodeState {
    fn needs_reconcile(&self) -> bool {
        self.row.state() == v1::ReconcileStateKind::NeedsReconcile
    }
}

/// `None` for a node without pipelining state.
fn node(mission_id: &str, node_id: &str, cx: &mut Context<DesktopSession>) -> Option<NodeState> {
    let state = state(mission_id, cx)?;
    let row = state.slot.rows.as_ref()?.by_node.get(node_id)?.clone();
    Some(NodeState {
        reconciling: row.reconcile_running || state.asked.contains_key(node_id),
        row,
    })
}

async fn load(
    client: Arc<dyn AkortClient>,
    environment_id: String,
    mission_id: String,
) -> Result<Rows, ClientError> {
    let mut rows = Rows::default();
    let mut token = String::new();
    for page in 1..=MAX_PAGES {
        let window = v1::Window {
            target: Some(v1::Target {
                environment_id: environment_id.clone(),
                mission_id: Some(mission_id.clone()),
                ..Default::default()
            }),
            page: Some(v1::PageRequest {
                page_size: PAGE_SIZE,
                page_token: token.clone(),
            }),
            ..Default::default()
        };
        let request = v1::ListNodePipeliningRequest {
            window: Some(window),
        };
        let response = client.list_node_pipelining(request).await?;
        let keyed = response
            .rows
            .into_iter()
            .map(|row| (row.node_id.clone(), Arc::new(row)));
        rows.by_node.extend(keyed);
        let Some(info) = response.page.filter(|info| info.has_more) else {
            break;
        };
        let stuck = info.next_page_token.is_empty() || info.next_page_token == token;
        if stuck || page == MAX_PAGES {
            let read = rows.by_node.len();
            tracing::warn!(read, stuck, "node pipelining list cut short");
            rows.cut = Some(read);
            break;
        }
        token = info.next_page_token;
    }
    Ok(rows)
}

/// Starts a fetch when one is due. Call it once per render of the Plan of `mission_id`.
pub(super) fn watch(session: &DesktopSession, mission_id: &str, cx: &mut Context<DesktopSession>) {
    if mission_id.is_empty() {
        return;
    }
    let now = cx.background_executor().now();
    let revision = session.snapshot.revision;
    let state = missions(cx).open(mission_id, |id| {
        id == session.active_mission_id
            || session.window_registry.contains_key(&WindowKey::plan(id))
    });
    let number = state.number;
    let mission_id = mission_id.to_owned();
    state.slot.polling = state.polls();
    match state.slot.due(revision, now) {
        Due::Fetch => {
            let ticket = state.begin(revision);
            let task = session.rt.spawn(load(
                session.store.client(),
                session.snapshot.environment_id.clone(),
                mission_id.clone(),
            ));
            state.slot.running(task.abort_handle());
            cx.spawn(async move |this, cx| {
                let result = match task.await {
                    Ok(Ok(rows)) => Ok(rows),
                    Ok(Err(error)) => Err(error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                this.update(cx, |_, cx| {
                    let now = cx.background_executor().now();
                    let Some(state) =
                        self::state(&mission_id, cx).filter(|state| state.number == number)
                    else {
                        return;
                    };
                    let failure = result.as_ref().err().cloned();
                    if !state.slot.settle(ticket, result, now) {
                        return;
                    }
                    state.settled(ticket, failure.is_none());
                    if let Some(reason) = failure {
                        tracing::warn!(%reason, "node pipelining fetch failed");
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        Due::After(wait) if !state.slot.waking => {
            state.slot.waking = true;
            let timer = cx.background_executor().timer(wait);
            cx.spawn(async move |this, cx| {
                timer.await;
                this.update(cx, |_, cx| {
                    if let Some(state) =
                        self::state(&mission_id, cx).filter(|state| state.number == number)
                    {
                        state.slot.waking = false;
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        Due::After(_) | Due::Nothing => {}
    }
}

fn reconcile_error_owner(mission_id: &str, node_id: &str) -> ErrorOwner {
    ErrorOwner::PlanReconcile {
        mission_id: mission_id.to_owned(),
        node_id: node_id.to_owned(),
    }
}

/// Asks the host to reconcile `node_id` of `mission_id`, once per run.
fn reconcile(
    session: &DesktopSession,
    mission_id: &str,
    node_id: &str,
    cx: &mut Context<DesktopSession>,
) {
    if node(mission_id, node_id, cx).is_none_or(|node| node.reconciling) {
        return;
    }
    let Some(state) = state(mission_id, cx) else {
        return;
    };
    state.asked.insert(node_id.to_owned(), Asked::Sending);
    state.refused = None;
    let owner = reconcile_error_owner(mission_id, node_id);
    // No expected revision: the command is idempotent, and any other edit of the node would refuse the click.
    let command = Command::ReconcileUpstream(v1::ReconcileUpstreamRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: session.snapshot.environment_id.clone(),
                mission_id: Some(mission_id.to_owned()),
                node_id: Some(node_id.to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        }),
    });
    let task = session.rt.spawn(session.store.submit(command));
    let (mission_id, node_id) = (mission_id.to_owned(), node_id.to_owned());
    cx.notify();
    cx.spawn(async move |this, cx| {
        let refusal = match task.await {
            Ok(Ok(receipt)) => match classify_receipt(ACTION, &receipt) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => None,
                ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                    Some(message)
                }
            },
            Ok(Err(error)) => Some(format!("{ACTION}: {error}")),
            Err(error) => Some(format!("{ACTION}: {error}")),
        };
        this.update(cx, |session, cx| {
            if let Some(reason) = &refusal {
                tracing::warn!(%reason, %node_id, "reconcile was not accepted");
                session.report_failure(Failure::shown(reason.clone()).with_owner(owner), cx);
            } else {
                session.clear_error_of(&owner);
                cx.notify();
            }
            let Some(state) = self::state(&mission_id, cx) else {
                return;
            };
            state.asked.remove(&node_id);
            match refusal {
                Some(message) => state.refused = Some((node_id, message)),
                None => {
                    state.asked.insert(node_id, Asked::Taken);
                }
            }
            state.slot.force();
        })
        .ok();
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_taken_reconcile_is_over_once_a_later_fetch_succeeds() {
        let now = std::time::Instant::now();
        let mut state = State::default();
        state.slot.show("m1");
        let early = state.begin(1);
        state.asked.insert("n".into(), Asked::Taken);
        assert!(state.slot.settle(early, Ok(Rows::default()), now));
        state.settled(early, true);
        assert_eq!(state.asked["n"], Asked::Taken);
        assert!(state.polls());

        let failed = state.begin(1);
        assert!(state.slot.settle(failed, Err("down".into()), now));
        state.settled(failed, false);
        assert_eq!(state.asked["n"], Asked::Taken);
        assert!(state.polls());

        let later = state.begin(1);
        assert!(state.slot.settle(later, Ok(Rows::default()), now));
        state.settled(later, true);
        assert!(state.asked.is_empty() && !state.polls());
    }

    #[test]
    fn missions_no_longer_shown_are_dropped_unless_a_receipt_is_due() {
        let mut missions = Missions::default();
        let first = missions.open("a", |_| false).number;
        missions.open("b", |id| id == "a");
        assert_eq!(missions.by_id.len(), 2);

        let asked = &mut missions.open("b", |id| id == "a").asked;
        asked.insert("n".into(), Asked::Sending);
        missions.open("c", |_| false);
        assert!(!missions.by_id.contains_key("a") && missions.by_id.contains_key("b"));

        missions.open("b", |_| false).asked.clear();
        assert_ne!(missions.open("a", |_| false).number, first);
        assert_eq!(missions.by_id.len(), 1);
    }
}
