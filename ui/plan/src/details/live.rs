//! Live rows for the Details tabs. A tab calls `watch` while it renders; only then may its lists be fetched.

use std::collections::HashMap;
use std::sync::Arc;

use akort_client::{Command, Rpc};
use gpui::{
    AnyElement, ClickEvent, Context, EntityId, Global, InteractiveElement, IntoElement,
    ParentElement, StatefulInteractiveElement,
};

mod feeds;

pub(super) use akort_ui_session::live_slot::Load;
pub(super) use feeds::{Contracts, Leases, Ownership, Source, Stages, Watchers};

use akort_ui_kit::components::{self, Tone};
use akort_ui_kit::form::notice;
use akort_ui_session::live_slot::{Due, Slot};
use akort_ui_session::session::{
    DesktopSession, ErrorOwner, Failure, ReceiptOutcome, classify_receipt,
};

/// One tab's data: what to fetch and where it is kept.
pub(super) trait Feed: Sized + Send + Sync + 'static {
    /// Plural name used in loading and error text.
    const NOUN: &'static str;
    fn slot(feeds: &mut Feeds) -> &mut Slot<Self>;
    fn load(source: Source) -> Rpc<Self>;
    fn is_empty(&self) -> bool;
    /// Tells the user that a cap cut the rows short.
    fn cut_note(&self) -> Option<String>;
}

#[derive(Default)]
pub(super) struct Feeds {
    leases: Slot<Leases>,
    contracts: Slot<Contracts>,
    ownership: Slot<Ownership>,
    stages: Slot<Stages>,
    watchers: Slot<Watchers>,
}

/// Feeds per session entity, dropped with it.
#[derive(Default)]
struct LiveState(HashMap<EntityId, Feeds>);

impl Global for LiveState {}

/// What a tab renders this frame.
pub(super) struct View<T> {
    pub(super) load: Load,
    /// The last loaded rows; kept through a failed refresh.
    pub(super) rows: Option<Arc<T>>,
    /// Key of the action in flight; disable the tab's actions while it is set.
    pub(super) busy: Option<String>,
    pub(super) action_error: Option<String>,
}

fn slot<'a, F: Feed>(cx: &'a mut Context<DesktopSession>) -> &'a mut Slot<F> {
    let id = cx.entity_id();
    if !cx.default_global::<LiveState>().0.contains_key(&id) {
        cx.on_release(move |_, cx| {
            cx.default_global::<LiveState>().0.remove(&id);
        })
        .detach();
    }
    F::slot(cx.default_global::<LiveState>().0.entry(id).or_default())
}

/// The tab's current rows; starts a fetch when one is due. Call it once per render of the visible tab.
pub(super) fn watch<F: Feed>(
    session: &DesktopSession,
    cx: &mut Context<DesktopSession>,
) -> View<F> {
    let now = cx.background_executor().now();
    let revision = session.snapshot.revision;
    let slot = slot::<F>(cx);
    slot.show(&session.active_mission_id);
    match slot.due(revision, now) {
        Due::Fetch => {
            let ticket = slot.begin(revision);
            let task = session.rt.spawn(F::load(Source {
                client: session.store.client(),
                snapshot: session.snapshot.clone(),
                mission_id: session.active_mission_id.clone(),
            }));
            slot.running(task.abort_handle());
            cx.spawn(async move |this, cx| {
                let result = match task.await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                this.update(cx, |_, cx| {
                    let failure = result.as_ref().err().cloned();
                    let now = cx.background_executor().now();
                    if self::slot::<F>(cx).settle(ticket, result, now) {
                        if let Some(reason) = failure {
                            tracing::warn!(%reason, list = F::NOUN, "details fetch failed");
                        }
                        cx.notify();
                    }
                })
                .ok();
            })
            .detach();
        }
        Due::After(wait) if !slot.waking => {
            slot.waking = true;
            let timer = cx.background_executor().timer(wait);
            cx.spawn(async move |this, cx| {
                timer.await;
                this.update(cx, |_, cx| {
                    self::slot::<F>(cx).waking = false;
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        Due::After(_) | Due::Nothing => {}
    }
    let slot = self::slot::<F>(cx);
    View {
        load: slot.load.clone(),
        rows: slot.rows.clone(),
        busy: slot.busy.clone(),
        action_error: slot.action_error.clone(),
    }
}

/// Records a form or precondition error on the tab without logging a failure or showing a toast.
pub(super) fn set_action_error<F: Feed>(
    message: impl Into<String>,
    cx: &mut Context<DesktopSession>,
) {
    slot::<F>(cx).action_error = Some(message.into());
    cx.notify();
}

/// Submits `command` through the store, then refetches the tab, also after a rejection. One action per tab at a time.
pub(super) fn act<F: Feed>(
    session: &DesktopSession,
    key: impl Into<String>,
    label: &'static str,
    command: Command,
    cx: &mut Context<DesktopSession>,
) {
    let slot = slot::<F>(cx);
    if slot.busy.is_some() {
        return;
    }
    let key = key.into();
    slot.busy = Some(key.clone());
    slot.action_error = None;
    let mission_id = slot.mission_id.clone();
    let owner = ErrorOwner::DetailsAction {
        mission_id: mission_id.clone(),
        tab: F::NOUN,
        key,
    };
    let task = session.rt.spawn(session.store.submit(command));
    cx.notify();
    cx.spawn(async move |this, cx| {
        let error = match task.await {
            Ok(Ok(receipt)) => match classify_receipt(label, &receipt) {
                ReceiptOutcome::Accepted | ReceiptOutcome::Completed => None,
                ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                    Some(message)
                }
            },
            Ok(Err(error)) => Some(format!("{label}: {error}")),
            Err(error) => Some(format!("{label}: {error}")),
        };
        this.update(cx, |session, cx| {
            if let Some(reason) = &error {
                tracing::warn!(%reason, action = label, "details action failed");
                session.report_failure(Failure::shown(reason.clone()).with_owner(owner), cx);
            } else {
                session.clear_error_of(&owner);
            }
            let slot = self::slot::<F>(cx);
            slot.busy = None;
            if slot.mission_id == mission_id {
                slot.action_error = error;
            }
            slot.force();
            cx.notify();
        })
        .ok();
    })
    .detach();
}

fn retry_button<F: Feed>(cx: &mut Context<DesktopSession>) -> impl IntoElement + use<F> {
    components::secondary_button("details-live-retry", "Retry")
        .debug_selector(|| "details-live-retry".to_owned())
        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
            slot::<F>(cx).force();
            cx.notify();
        }))
}

/// The loaded rows, or the full-tab element to show instead. An empty `Ok` really means there are none,
/// unless `notices` says the list was cut.
pub(super) fn ready<F: Feed>(
    view: &View<F>,
    cx: &mut Context<DesktopSession>,
) -> Result<Arc<F>, AnyElement> {
    let noun = F::NOUN;
    match (&view.load, &view.rows) {
        (Load::Failed(message), rows) if rows.as_ref().is_none_or(|rows| rows.is_empty()) => Err(
            components::empty_state("circle-x", format!("Couldn't load {noun}"), message.clone())
                .child(retry_button::<F>(cx))
                .into_any_element(),
        ),
        (_, Some(rows)) => Ok(rows.clone()),
        (_, None) => Err(components::empty_state(
            "refresh-cw",
            format!("Loading {noun}…"),
            "Asking this host for the current list.",
        )
        .into_any_element()),
    }
}

/// Strips to put above the rows: a failed refresh with Retry, a rejected action, a cut list.
pub(super) fn notices<F: Feed>(
    view: &View<F>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Vec<AnyElement> {
    let mut strips = Vec::new();
    if let Load::Failed(message) = &view.load {
        let text = format!(
            "Couldn't refresh {}: {message}. Showing the last loaded list.",
            F::NOUN
        );
        strips.push(
            notice(Tone::Danger, text, bump)
                .child(retry_button::<F>(cx))
                .into_any_element(),
        );
    }
    if let Some(message) = &view.action_error {
        strips.push(notice(Tone::Danger, message.clone(), bump).into_any_element());
    }
    if let Some(note) = view.rows.as_ref().and_then(|rows| rows.cut_note()) {
        strips.push(notice(Tone::Warn, note, bump).into_any_element());
    }
    strips
}
