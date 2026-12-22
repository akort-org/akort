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

use crate::session::{DesktopSession, ReceiptOutcome, classify_receipt};
use crate::v1;
use crate::views::details::live::slot::{Due, Load, Slot};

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

#[derive(Default)]
struct State {
    slot: Slot<Rows>,
    /// The host has no such RPC.
    unsupported: bool,
    asked: HashMap<String, Asked>,
    /// Node and message of the last reconcile that was refused.
    refused: Option<(String, String)>,
}

/// State per session entity, dropped with it.
#[derive(Default)]
struct Pipelining(HashMap<EntityId, State>);

impl Global for Pipelining {}

fn state<'a>(cx: &'a mut Context<DesktopSession>) -> &'a mut State {
    let id = cx.entity_id();
    if !cx.default_global::<Pipelining>().0.contains_key(&id) {
        cx.on_release(move |_, cx| {
            cx.default_global::<Pipelining>().0.remove(&id);
        })
        .detach();
    }
    cx.default_global::<Pipelining>().0.entry(id).or_default()
}

impl State {
    fn show(&mut self, mission_id: &str) {
        if self.slot.mission_id != mission_id {
            self.slot.show(mission_id);
            self.unsupported = false;
            self.refused = None;
            self.asked.retain(|_, asked| *asked == Asked::Sending);
        }
    }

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
fn node(node_id: &str, cx: &mut Context<DesktopSession>) -> Option<NodeState> {
    let state = state(cx);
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

/// Starts a fetch when one is due. Call it once per render of the Plan tab.
pub(super) fn watch(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let now = cx.background_executor().now();
    let revision = session.snapshot.revision;
    let state = state(cx);
    state.show(&session.active_mission_id);
    if session.active_mission_id.is_empty() {
        return;
    }
    state.slot.polling = state.polls();
    match state.slot.due(revision, now) {
        Due::Fetch => {
            let ticket = state.begin(revision);
            let task = session.rt.spawn(load(
                session.store.client(),
                session.snapshot.environment_id.clone(),
                session.active_mission_id.clone(),
            ));
            state.slot.running(task.abort_handle());
            cx.spawn(async move |this, cx| {
                let (unsupported, result) = match task.await {
                    Ok(Ok(rows)) => (false, Ok(rows)),
                    Ok(Err(error)) => (
                        matches!(error, ClientError::IncompatibleProtocol(_)),
                        Err(error.to_string()),
                    ),
                    Err(error) => (false, Err(error.to_string())),
                };
                this.update(cx, |_, cx| {
                    let now = cx.background_executor().now();
                    let state = self::state(cx);
                    let failure = result.as_ref().err().cloned();
                    if !state.slot.settle(ticket, result, now) {
                        return;
                    }
                    state.unsupported = unsupported;
                    state.settled(ticket, failure.is_none());
                    if let Some(reason) = failure {
                        tracing::warn!(%reason, unsupported, "node pipelining fetch failed");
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
                    self::state(cx).slot.waking = false;
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        Due::After(_) | Due::Nothing => {}
    }
}

/// Asks the host to reconcile `node_id`, once per run.
fn reconcile(session: &DesktopSession, node_id: &str, cx: &mut Context<DesktopSession>) {
    if node(node_id, cx).is_none_or(|node| node.reconciling) {
        return;
    }
    let state = state(cx);
    state.asked.insert(node_id.to_owned(), Asked::Sending);
    state.refused = None;
    let mission_id = state.slot.mission_id.clone();
    // No expected revision: the command is idempotent, and any other edit of the node would refuse the click.
    let command = Command::ReconcileUpstream(v1::ReconcileUpstreamRequest {
        meta: Some(v1::CommandMeta {
            target: Some(v1::Target {
                environment_id: session.snapshot.environment_id.clone(),
                node_id: Some(node_id.to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        }),
    });
    let task = session.rt.spawn(session.store.submit(command));
    let node_id = node_id.to_owned();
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
                session.status_notice = None;
            }
            session.last_error = refusal.clone();
            let state = self::state(cx);
            let shown = state.slot.mission_id == mission_id;
            state.asked.remove(&node_id);
            match refusal {
                Some(message) if shown => state.refused = Some((node_id, message)),
                None if shown => {
                    state.asked.insert(node_id, Asked::Taken);
                }
                _ => {}
            }
            state.slot.force();
            cx.notify();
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
        state.show("m1");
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
}
