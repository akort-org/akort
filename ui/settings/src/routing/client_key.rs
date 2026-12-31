//! Keys pasted for a CLIProxy account. They wait here, in memory only, until the host has them or the page is left.

use akort_ui_session::session::AccountKey;
use gpui::{Global, Subscription};

use super::provider::named;
use super::*;
use akort_ui_kit::components::Tone;
use v1::AccountSecretKind as Kind;

pub(super) const KINDS: [Kind; 2] = [Kind::Management, Kind::Client];
const NOTHING_COPIED: &str = "The clipboard holds no text. Copy the key first, then paste it here.";

/// The account a key was pasted for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum KeyOwner {
    /// The one Add account would add for this provider.
    New { provider: String },
    /// The one with this sign-in source.
    Existing { source_id: String },
}

impl KeyOwner {
    pub(super) fn new_account(provider: &str) -> Self {
        Self::New {
            provider: provider.to_owned(),
        }
    }

    pub(super) fn existing(source_id: &str) -> Self {
        Self::Existing {
            source_id: source_id.to_owned(),
        }
    }

    /// Start of the ids of what the page shows for one of its keys.
    pub(super) fn slot(&self, kind: Kind) -> String {
        let kind = match kind {
            Kind::Management => "management",
            Kind::Client => "client",
        };
        match self {
            Self::New { .. } => format!("add-proxy-{kind}-key"),
            Self::Existing { source_id } => format!("account-{kind}-key-{source_id}"),
        }
    }
}

struct Pasted {
    session: EntityId,
    page: SettingsPage,
    owner: KeyOwner,
    kind: Kind,
    key: AccountKey,
}

/// A key of an account that is not added yet, which the host already holds.
struct Stored {
    session: EntityId,
    page: SettingsPage,
    owner: KeyOwner,
    source_id: String,
    kind: Kind,
    secret_ref: String,
}

#[derive(Default)]
struct KeyDesk {
    pasted: Vec<Pasted>,
    stored: Vec<Stored>,
    watched: Vec<(EntityId, [Subscription; 2])>,
}

impl Global for KeyDesk {}

pub(super) fn open_page(session: &DesktopSession) -> Option<SettingsPage> {
    session.settings_open.then(|| session.settings_page.clone())
}

/// Wipes the keys of pages the user has left, by Cancel, by closing Settings or by going elsewhere.
fn drop_left(session: &DesktopSession, cx: &mut Context<DesktopSession>) {
    let (own, here) = (cx.entity_id(), open_page(session));
    let desk = cx.default_global::<KeyDesk>();
    desk.pasted
        .retain(|one| one.session != own || here.as_ref() == Some(&one.page));
    desk.stored
        .retain(|one| one.session != own || here.as_ref() == Some(&one.page));
}

/// Follows the session, so that nothing here outlives the page it was made on.
pub(super) fn watch(cx: &mut Context<DesktopSession>) {
    let own = cx.entity_id();
    let is_watched = |desk: &KeyDesk| desk.watched.iter().any(|(id, _)| *id == own);
    if cx.try_global::<KeyDesk>().is_some_and(is_watched) {
        return;
    }
    let events = [
        cx.observe_self(|session, cx| {
            drop_left(session, cx);
            key_repair::drop_left_notes(session, cx);
        }),
        cx.on_release(move |_, cx| {
            let desk = cx.default_global::<KeyDesk>();
            desk.pasted.retain(|one| one.session != own);
            desk.stored.retain(|one| one.session != own);
            desk.watched.retain(|(id, _)| *id != own);
        }),
    ];
    cx.default_global::<KeyDesk>().watched.push((own, events));
}

/// Takes the key from the clipboard; it replaces an earlier one of its kind and is not sent.
pub(super) fn paste(
    session: &DesktopSession,
    owner: &KeyOwner,
    kind: Kind,
    cx: &mut Context<DesktopSession>,
) -> Result<(), &'static str> {
    let page = open_page(session).ok_or(NOTHING_COPIED)?;
    let copied = cx.read_from_clipboard();
    let key = copied
        .and_then(AccountKey::from_clipboard)
        .ok_or(NOTHING_COPIED)?;
    watch(cx);
    let own = cx.entity_id();
    let desk = cx.default_global::<KeyDesk>();
    desk.pasted
        .retain(|one| one.session != own || one.owner != *owner || one.kind != kind);
    desk.stored
        .retain(|one| one.session != own || one.owner != *owner || one.kind != kind);
    desk.pasted.push(Pasted {
        session: own,
        page,
        owner: owner.clone(),
        kind,
        key,
    });
    Ok(())
}

fn pasted<'a>(own: EntityId, owner: &KeyOwner, kind: Kind, cx: &'a App) -> Option<&'a AccountKey> {
    let mut keys = cx.try_global::<KeyDesk>()?.pasted.iter();
    keys.find(|one| one.session == own && one.owner == *owner && one.kind == kind)
        .map(|one| &one.key)
}

pub(super) fn is_pasted(own: EntityId, owner: &KeyOwner, kind: Kind, cx: &App) -> bool {
    pasted(own, owner, kind, cx).is_some()
}

/// A buffer for one request. The pasted key stays until the host has it, so a failed request can be repeated.
pub(super) fn to_send(
    session: &DesktopSession,
    owner: &KeyOwner,
    kind: Kind,
    cx: &mut Context<DesktopSession>,
) -> Option<AccountKey> {
    drop_left(session, cx);
    pasted(cx.entity_id(), owner, kind, cx).map(AccountKey::duplicate)
}

/// Whether both keys are here and are the same one; the host refuses that too.
pub(super) fn are_same(own: EntityId, owner: &KeyOwner, cx: &App) -> bool {
    let [management, client] = KINDS.map(|kind| pasted(own, owner, kind, cx));
    management
        .zip(client)
        .is_some_and(|(management, client)| management.same_as(client))
}

/// The host holds the key now: its buffer goes, and the reference stays with the page.
pub(super) fn note_stored(
    session: &DesktopSession,
    owner: &KeyOwner,
    source_id: &str,
    kind: Kind,
    secret_ref: String,
    cx: &mut Context<DesktopSession>,
) {
    drop_left(session, cx);
    let own = cx.entity_id();
    let desk = cx.default_global::<KeyDesk>();
    let at = desk
        .pasted
        .iter()
        .position(|one| one.session == own && one.owner == *owner && one.kind == kind);
    // Without its key the page was left meanwhile, and what it held is forgotten.
    let Some(at) = at else {
        return;
    };
    let page = desk.pasted.remove(at).page;
    desk.stored.push(Stored {
        session: own,
        page,
        owner: owner.clone(),
        source_id: source_id.to_owned(),
        kind,
        secret_ref,
    });
}

/// The reference of a key the host already holds for the new account `source_id`.
pub(super) fn stored_ref(
    own: EntityId,
    owner: &KeyOwner,
    source_id: &str,
    kind: Kind,
    cx: &App,
) -> Option<String> {
    let mut stored = cx.try_global::<KeyDesk>()?.stored.iter();
    let found = stored.find(|one| {
        one.session == own && one.owner == *owner && one.source_id == source_id && one.kind == kind
    });
    found.map(|one| one.secret_ref.clone())
}

/// Wipes the keys of one account.
pub(super) fn forget(owner: &KeyOwner, cx: &mut Context<DesktopSession>) {
    let own = cx.entity_id();
    let desk = cx.default_global::<KeyDesk>();
    desk.pasted
        .retain(|one| one.session != own || one.owner != *owner);
    desk.stored
        .retain(|one| one.session != own || one.owner != *owner);
}

/// What one key is for, whether it is there, and the button that takes it from the clipboard. The key itself is never shown.
pub(super) struct KeySlot {
    pub(super) id: String,
    pub(super) title: &'static str,
    pub(super) detail: &'static str,
    pub(super) is_ready: bool,
    /// Nothing can be pasted while a request runs.
    pub(super) is_busy: bool,
}

pub(super) const fn detail(kind: Kind) -> &'static str {
    match kind {
        Kind::Management => "Only Akort uses this, to read usage.",
        Kind::Client => "Agents use this to send requests.",
    }
}

impl KeySlot {
    pub(super) fn render(
        self,
        bump: f32,
        cx: &mut Context<DesktopSession>,
        on_paste: impl Fn(&mut DesktopSession, &mut Context<DesktopSession>) + 'static,
    ) -> Div {
        let (ready_id, paste_id) = (format!("{}-ready", self.id), format!("{}-paste", self.id));
        let ready = self.is_ready.then(|| {
            components::state_pill("Key ready", Tone::Positive.fg(), Tone::Positive.fill())
                .flex_none()
                .debug_selector(move || ready_id)
        });
        let label = match self.is_ready {
            true => "Paste another key",
            false => "Paste key",
        };
        let button = named(paste_id, |id| match self.is_busy {
            true => components::disabled_cta(id, label, "Wait until the host has answered."),
            false => components::secondary_button(id, label)
                .on_click(cx.listener(move |s, _: &ClickEvent, _, cx| on_paste(s, cx))),
        });
        let selector = self.id;
        row()
            .debug_selector(move || selector)
            .w_full()
            .flex_wrap()
            .gap(px(12.0))
            .child(title_block(self.title, Some(self.detail.into()), bump).min_w(px(200.0)))
            .children(ready)
            .child(button.flex_none())
    }
}
