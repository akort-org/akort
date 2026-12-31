//! A CLIProxy account that lacks a key or whose key is rejected: paste, store, read the account again, reconnect.

use gpui::Global;

use super::accounts_model::rejection;
use super::client_key::{KeyOwner, KeySlot, open_page};
use super::pools::PoolAccount;
use super::provider::named;
use super::*;
use akort_ui_kit::components::Tone;
use v1::AccountSecretKind as Kind;

const CLIENT_STORED: &str = "The client API key is stored.";
const MANAGEMENT_STORED: &str = "The management key is stored.";
const SAME_AS_BEFORE: &str = "This is the key Akort already uses.";
const NOT_READ: &str = "The key is stored. Reload to see it.";

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// The page asks for a key.
    Asking,
    Storing,
    /// Not stored, for this reason; the old key still works.
    Refused(String),
    Reading,
    /// Stored, but the row on screen is older than that.
    Unread,
    Done(&'static str),
    Reconnecting,
    NotReconnected(String),
}

impl Phase {
    /// A request runs or must be repeated, so the page may be left without losing track of it.
    fn outlives_page(&self) -> bool {
        matches!(
            self,
            Self::Storing | Self::Reading | Self::Unread | Self::Reconnecting
        )
    }
}

#[derive(Clone)]
struct Repair {
    session: EntityId,
    page: Option<SettingsPage>,
    source_id: String,
    kind: Kind,
    /// Generation of the row the key was stored from.
    generation: u64,
    phase: Phase,
}

/// At most one per account and session.
#[derive(Default)]
struct Repairs(Vec<Repair>);

impl Global for Repairs {}

fn repair_of<'a>(own: EntityId, source_id: &str, cx: &'a App) -> Option<&'a Repair> {
    let mut repairs = cx.try_global::<Repairs>()?.0.iter();
    repairs.find(|one| one.session == own && one.source_id == source_id)
}

fn end(source_id: &str, cx: &mut Context<DesktopSession>) {
    let own = cx.entity_id();
    let repairs = &mut cx.default_global::<Repairs>().0;
    repairs.retain(|one| one.session != own || one.source_id != source_id);
}

fn start(
    session: &DesktopSession,
    source: &v1::AccountSource,
    kind: Kind,
    phase: Phase,
    cx: &mut Context<DesktopSession>,
) {
    let source_id = source_id(source).to_owned();
    client_key::watch(cx);
    end(&source_id, cx);
    let repair = Repair {
        session: cx.entity_id(),
        page: open_page(session),
        source_id,
        kind,
        generation: source.generation,
        phase,
    };
    cx.default_global::<Repairs>().0.push(repair);
    cx.notify();
}

fn move_to(source_id: &str, phase: Phase, cx: &mut Context<DesktopSession>) {
    let own = cx.entity_id();
    let mut repairs = cx.default_global::<Repairs>().0.iter_mut();
    if let Some(repair) = repairs.find(|one| one.session == own && one.source_id == source_id) {
        repair.phase = phase;
    }
    cx.notify();
}

/// Forgets what was only said on a page the user has left.
pub(super) fn drop_left_notes(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let (own, here) = (cx.entity_id(), open_page(session));
    let is_shown = |one: &Repair| here.is_some() && one.page == here;
    let repairs = &mut cx.default_global::<Repairs>().0;
    repairs.retain(|one| one.session != own || one.phase.outlives_page() || is_shown(one));
}

fn source_id(source: &v1::AccountSource) -> &str {
    source.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

/// Why nothing may be changed on the account now: its row on screen may be older than what the host has.
pub(super) fn lock_reason(
    own: EntityId,
    source: &v1::AccountSource,
    cx: &App,
) -> Option<&'static str> {
    let repair = repair_of(own, source_id(source), cx)?;
    match repair.phase {
        Phase::Storing => Some("Its key is being stored."),
        Phase::Reading => Some("The account is being read again."),
        Phase::Unread if repair.generation == source.generation => {
            Some("Reload the account first.")
        }
        _ => None,
    }
}

fn current(session: &DesktopSession, source_id: &str) -> Option<v1::AccountSource> {
    session.snapshot.account_sources.get(source_id).cloned()
}

fn ask(session: &DesktopSession, source_id: &str, kind: Kind, cx: &mut Context<DesktopSession>) {
    client_key::forget(&KeyOwner::existing(source_id), cx);
    if let Some(source) = current(session, source_id) {
        start(session, &source, kind, Phase::Asking, cx);
    }
}

fn paste(session: &DesktopSession, source_id: &str, kind: Kind, cx: &mut Context<DesktopSession>) {
    let Some(source) = current(session, source_id) else {
        return;
    };
    let phase = match client_key::paste(session, &KeyOwner::existing(source_id), kind, cx) {
        Ok(()) => Phase::Asking,
        Err(reason) => Phase::Refused(reason.to_owned()),
    };
    start(session, &source, kind, phase, cx);
}

fn cancel(source_id: &str, cx: &mut Context<DesktopSession>) {
    client_key::forget(&KeyOwner::existing(source_id), cx);
    end(source_id, cx);
    cx.notify();
}

/// Stores the pasted key. For a client key the host also switches the account to it, so only a read follows.
fn save(
    session: &mut DesktopSession,
    source_id: &str,
    kind: Kind,
    cx: &mut Context<DesktopSession>,
) {
    let owner = KeyOwner::existing(source_id);
    let Some(source) = current(session, source_id) else {
        return;
    };
    if lock_reason(cx.entity_id(), &source, cx).is_some() {
        return;
    }
    let Some(key) = client_key::to_send(session, &owner, kind, cx) else {
        return;
    };
    start(session, &source, kind, Phase::Storing, cx);
    let id = source_id.to_owned();
    session.store_account_key(
        &source.harness_key,
        source_id,
        kind,
        key,
        cx,
        move |session, stored, cx| match stored {
            Ok(_) => {
                client_key::forget(&owner, cx);
                read_again(session, &id, cx);
            }
            Err(reason) => move_to(&id, Phase::Refused(reason), cx),
        },
    );
}

fn read_again(session: &mut DesktopSession, source_id: &str, cx: &mut Context<DesktopSession>) {
    move_to(source_id, Phase::Reading, cx);
    let id = source_id.to_owned();
    session.reload_account_sources(cx, move |session, read, cx| {
        let Some(source) = current(session, &id) else {
            end(&id, cx);
            return;
        };
        let Some(repair) = repair_of(cx.entity_id(), &id, cx) else {
            return;
        };
        let phase = match (read, repair.kind) {
            (Err(_), _) => Phase::Unread,
            (Ok(()), Kind::Management) => Phase::Done(MANAGEMENT_STORED),
            // The host switches the account only to a key it does not use yet.
            (Ok(()), Kind::Client) if repair.generation == source.generation => {
                Phase::Done(SAME_AS_BEFORE)
            }
            (Ok(()), Kind::Client) => Phase::Done(CLIENT_STORED),
        };
        move_to(&id, phase, cx);
    });
}

fn reconnect(session: &mut DesktopSession, source_id: &str, cx: &mut Context<DesktopSession>) {
    let account = session.snapshot.accounts.get(source_id);
    let harness = account.map(|account| account.harness_key.clone());
    let (Some(source), Some(harness)) = (current(session, source_id), harness) else {
        return;
    };
    start(session, &source, Kind::Client, Phase::Reconnecting, cx);
    let id = source_id.to_owned();
    session.reconnect_rejected_account(&harness, source_id, cx, move |_, answer, cx| {
        match answer {
            Ok(()) => end(&id, cx),
            Err(reason) => move_to(&id, Phase::NotReconnected(reason), cx),
        }
        cx.notify();
    });
}

fn replace_button(
    id: String,
    label: &'static str,
    source_id: &str,
    kind: Kind,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let source_id = source_id.to_owned();
    named(id, |id| components::secondary_button(id, label))
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| ask(s, &source_id, kind, cx)))
}

fn note(id: &str, tone: Tone, text: String, bump: f32) -> Div {
    let selector = format!("account-key-note-{id}:{text}");
    notice(tone, text, bump).debug_selector(move || selector)
}

/// The proxy source of the account whose keys the host stores.
fn keyed_source<'a>(data: &'a PoolAccount<'_>) -> Option<&'a v1::AccountSource> {
    data.source().filter(|source| {
        add_source_draft::holds_two_keys(account_source_kind(source), &source.harness_key)
    })
}

/// The buttons among the account's actions that replace either key.
pub(super) fn render_replace(
    data: &PoolAccount<'_>,
    cx: &mut Context<DesktopSession>,
) -> Vec<gpui::Stateful<Div>> {
    let own = cx.entity_id();
    let Some(source) = keyed_source(data).filter(|one| lock_reason(own, one, cx).is_none()) else {
        return Vec::new();
    };
    let id = source_id(source);
    [
        (Kind::Client, "client", "Replace client API key"),
        (Kind::Management, "management", "Replace management key"),
    ]
    .into_iter()
    .map(|(kind, name, label)| {
        replace_button(format!("account-replace-{name}-{id}"), label, id, kind, cx)
    })
    .collect()
}

fn render_editor(
    source: &v1::AccountSource,
    kind: Kind,
    can_cancel: bool,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let id = source_id(source).to_owned();
    let owner = KeyOwner::existing(&id);
    let is_ready = client_key::is_pasted(cx.entity_id(), &owner, kind, cx);
    let title = match kind {
        Kind::Client if source.client_key_ref.is_none() => "Client API key missing",
        Kind::Client => "New client API key",
        Kind::Management => "New management key",
    };
    let slot = KeySlot {
        id: owner.slot(kind),
        title,
        detail: client_key::detail(kind),
        is_ready,
        is_busy: false,
    };
    let pasted_for = id.clone();
    let slot = slot.render(bump, cx, move |s, cx| paste(s, &pasted_for, kind, cx));
    let buttons = (is_ready || can_cancel).then(|| {
        let saved_for = id.clone();
        let save = is_ready.then(|| {
            named(format!("account-key-save-{id}"), |id| {
                components::primary_button(id, "Save")
            })
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| save(s, &saved_for, kind, cx)))
        });
        let cancelled = id.clone();
        let cancel = named(format!("account-key-cancel-{id}"), |id| {
            components::ghost_button(id, "Cancel")
        })
        .on_click(cx.listener(move |_, _: &ClickEvent, _, cx| cancel(&cancelled, cx)));
        row().gap(px(8.0)).children(save).child(cancel)
    });
    col().gap(px(8.0)).child(slot).children(buttons)
}

fn render_sign_in(
    source: &v1::AccountSource,
    cx: &mut Context<DesktopSession>,
) -> gpui::Stateful<Div> {
    let (id, provider) = (source_id(source).to_owned(), source.harness_key.clone());
    named(format!("account-sign-in-{id}"), |id| {
        components::secondary_button(id, "Sign in")
    })
    .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| {
        trigger_local_account_login(s, &id, &provider, None, None, cx);
    }))
}

/// What a rejected account can be brought back with: only actions that can clear the mark.
fn render_ways_back(
    source: &v1::AccountSource,
    is_keyed: bool,
    cx: &mut Context<DesktopSession>,
) -> Div {
    let actions = row().flex_wrap().gap(px(8.0));
    if !is_keyed {
        let signs_in = account_source_kind(source) == v1::AccountSourceKind::Local;
        return actions.children(signs_in.then(|| render_sign_in(source, cx)));
    }
    let id = source_id(source).to_owned();
    // The host looks at the key only while the account is on.
    let again = source.enabled.then(|| {
        let id = id.clone();
        named(format!("account-reconnect-{id}"), |id| {
            components::secondary_button(id, "Reconnect")
        })
        .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| reconnect(s, &id, cx)))
    });
    let replace = format!("account-replace-key-{id}");
    actions.children(again).child(replace_button(
        replace,
        "Replace key",
        &id,
        Kind::Client,
        cx,
    ))
}

/// The part of an account's row about its keys and its rejected login; `None` when nothing is wrong or under way.
pub(super) fn render(
    data: &PoolAccount<'_>,
    bump: f32,
    cx: &mut Context<DesktopSession>,
) -> Option<Div> {
    let source = data.source()?;
    let id = source_id(source);
    let rejected = data.account.and_then(rejection);
    let keyed = keyed_source(data);
    let own = cx.entity_id();
    let repair = repair_of(own, id, cx).filter(|_| keyed.is_some()).cloned();
    let (kind, phase) = match repair {
        // The account was read by something else since.
        Some(one) if one.phase == Phase::Unread && one.generation != source.generation => {
            (one.kind, None)
        }
        Some(one) => (one.kind, Some(one.phase)),
        None => (Kind::Client, None),
    };
    let is_missing = keyed.is_some_and(|source| source.client_key_ref.is_none());
    if rejected.is_none() && phase.is_none() && !is_missing {
        return None;
    }

    let mark = rejected.map(|text| {
        let selector = format!("account-rejected-{id}:{text}");
        notice(Tone::Warn, text.to_owned(), bump).debug_selector(move || selector)
    });
    let is_busy = phase.as_ref().is_some_and(Phase::outlives_page);
    let said = match &phase {
        None | Some(Phase::Asking) => None,
        Some(Phase::Storing) => Some((Tone::Info, "Storing the key…".to_owned())),
        Some(Phase::Reading) => Some((Tone::Info, "Reading the account again…".to_owned())),
        Some(Phase::Reconnecting) => Some((Tone::Info, "Asking the proxy…".to_owned())),
        Some(Phase::Unread) => Some((Tone::Warn, NOT_READ.to_owned())),
        Some(Phase::Refused(reason)) => Some((Tone::Danger, reason.clone())),
        Some(Phase::Done(text)) => Some((Tone::Info, (*text).to_owned())),
        // The mark can go by itself afterwards, and then this is no longer true.
        Some(Phase::NotReconnected(reason)) => rejected.map(|_| (Tone::Warn, reason.clone())),
    };
    let said = said.map(|(tone, text)| {
        let reload = (phase == Some(Phase::Unread)).then(|| {
            let of = id.to_owned();
            named(format!("account-key-reload-{id}"), |id| {
                components::secondary_button(id, "Reload")
            })
            .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| read_again(s, &of, cx)))
        });
        note(id, tone, text, bump).children(reload)
    });
    let asked = matches!(phase, Some(Phase::Asking | Phase::Refused(_)));
    let editor = match (asked, is_missing && !is_busy) {
        (true, _) => Some((kind, !is_missing || kind == Kind::Management)),
        (false, true) => Some((Kind::Client, false)),
        (false, false) => None,
    };
    let ways_back = (rejected.is_some() && editor.is_none() && !is_busy)
        .then(|| render_ways_back(source, keyed.is_some(), cx));
    let editor = editor.map(|(kind, can_cancel)| render_editor(source, kind, can_cancel, bump, cx));
    let selector = format!("account-repair-{id}");
    Some(
        col()
            .debug_selector(move || selector)
            .gap(px(8.0))
            .px(px(16.0))
            .pb(px(12.0))
            .children(mark)
            .children(said)
            .children(editor)
            .children(ways_back),
    )
}
