//! The two keys of a new CLIProxy account: both are stored first, then the account is added with their references.

use super::add_source::{Way, drop_settled_outcome, with_form};
use super::add_source_draft::check_before_keys;
use super::add_source_submit::{begin, build_source, is_current, send_source};
use super::client_key::{KINDS, KeyOwner, KeySlot};
use super::*;
use v1::AccountSecretKind as Kind;

const SAME_KEY: &str = "The client API key must differ from the management key.";

const fn title(kind: Kind) -> &'static str {
    match kind {
        Kind::Management => "Management key",
        Kind::Client => "Client API key",
    }
}

const fn missing_text(kind: Kind) -> &'static str {
    match kind {
        Kind::Management => "Paste the management key first.",
        Kind::Client => "Paste the client API key first.",
    }
}

fn is_ready(own: EntityId, owner: &KeyOwner, source_id: &str, kind: Kind, cx: &App) -> bool {
    client_key::is_pasted(own, owner, kind, cx)
        || client_key::stored_ref(own, owner, source_id, kind, cx).is_some()
}

fn paste(session: &DesktopSession, owner: &KeyOwner, kind: Kind, cx: &mut Context<DesktopSession>) {
    let own = cx.entity_id();
    with_form(own, |form| form.sent = Some(Way::Proxy));
    match client_key::paste(session, owner, kind, cx) {
        Ok(()) => drop_settled_outcome(own),
        Err(reason) => fail_add_source(reason.to_owned(), cx),
    }
    cx.notify();
}

/// The rows that take both keys for the account the form would add.
pub(super) fn render_fields(provider: &str, bump: f32, cx: &mut Context<DesktopSession>) -> Div {
    let own = cx.entity_id();
    let owner = KeyOwner::new_account(provider);
    let named = with_form(own, |form| form.named());
    let source_id = named.map(|named| named.account_id).unwrap_or_default();
    let is_busy = matches!(
        add_source_submission_state(own),
        AddSourceSubmissionState::Pending { .. }
    );
    let slots = KINDS.map(|kind| {
        let slot = KeySlot {
            id: owner.slot(kind),
            title: title(kind),
            detail: client_key::detail(kind),
            is_ready: is_ready(own, &owner, &source_id, kind, cx),
            is_busy,
        };
        let owner = owner.clone();
        slot.render(bump, cx, move |s, cx| paste(s, &owner, kind, cx))
    });
    col().w_full().gap(px(12.0)).children(slots)
}

/// One Save: what it adds, and the submission it belongs to.
struct Saving {
    seq: u64,
    owner: KeyOwner,
    draft: AddSourceDraft,
    next_priority: u32,
}

/// Stores the keys the host does not hold yet, then adds the account. Repeating it sends only what is missing.
pub(super) fn save(
    session: &mut DesktopSession,
    draft: AddSourceDraft,
    next_priority: u32,
    cx: &mut Context<DesktopSession>,
) {
    let own = cx.entity_id();
    let owner = KeyOwner::new_account(&draft.harness_key);
    let missing = KINDS
        .into_iter()
        .find(|kind| !is_ready(own, &owner, &draft.source_id, *kind, cx));
    let refusal = check_before_keys(&draft)
        .err()
        .or_else(|| missing.map(|kind| missing_text(kind).to_owned()))
        .or_else(|| client_key::are_same(own, &owner, cx).then(|| SAME_KEY.to_owned()));
    if let Some(reason) = refusal {
        fail_add_source(reason, cx);
        return;
    }
    let seq = begin(own, &draft.source_id);
    let saving = Saving {
        seq,
        owner,
        draft,
        next_priority,
    };
    save_next(session, saving, cx);
    cx.notify();
}

fn save_next(session: &mut DesktopSession, saving: Saving, cx: &mut Context<DesktopSession>) {
    let own = cx.entity_id();
    let source_id = saving.draft.source_id.clone();
    let [management, client] =
        KINDS.map(|kind| client_key::stored_ref(own, &saving.owner, &source_id, kind, cx));
    let kind = match (management, client) {
        (Some(management), Some(client)) => {
            add_account(session, saving, management, client, cx);
            return;
        }
        (None, _) => Kind::Management,
        (Some(_), None) => Kind::Client,
    };
    let Some(key) = client_key::to_send(session, &saving.owner, kind, cx) else {
        let left = "The account was not added, because its keys were cleared. Paste them again.";
        fail_add_source(left.to_owned(), cx);
        return;
    };
    let provider = saving.draft.harness_key.clone();
    let stored_for = source_id.clone();
    session.store_account_key(
        &provider,
        &source_id,
        kind,
        key,
        cx,
        move |session, stored, cx| {
            if !is_current(own, saving.seq) {
                return;
            }
            match stored {
                Ok(secret_ref) => {
                    let owner = &saving.owner;
                    client_key::note_stored(session, owner, &stored_for, kind, secret_ref, cx);
                    save_next(session, saving, cx);
                }
                Err(reason) => fail_add_source(reason, cx),
            }
        },
    );
}

fn add_account(
    session: &mut DesktopSession,
    saving: Saving,
    management: String,
    client: String,
    cx: &mut Context<DesktopSession>,
) {
    let typed = saving.draft;
    let draft = AddSourceDraft {
        secret_ref_override: management,
        client_key_ref: Some(client),
        ..typed.clone()
    };
    match build_source(&session.snapshot, &draft, saving.next_priority) {
        Ok(source) => send_source(session, source, typed, saving.seq, cx),
        Err(reason) => fail_add_source(reason, cx),
    }
}
