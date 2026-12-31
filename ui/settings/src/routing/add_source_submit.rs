//! Sending a new account source and tracking the host's answer.

use akort_client::Rpc;
use akort_ui_session::providers::provider_title;
use akort_ui_session::session::{AccountCopyFailure, AccountCopyState};

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AddSourceSubmissionState {
    #[default]
    Idle,
    Pending {
        request_seq: u64,
        source_id: String,
    },
    Succeeded {
        source_id: String,
        harness_key: String,
        kind: v1::AccountSourceKind,
        message: String,
    },
    Failed {
        message: String,
    },
}

#[derive(Debug, Clone, Default)]
pub(super) struct AddSourceSubmissionEntry {
    req_seq: u64,
    state: AddSourceSubmissionState,
}

pub fn add_source_submission_state(session_id: EntityId) -> AddSourceSubmissionState {
    ui_state()
        .lock()
        .add_source_submissions
        .get(&session_id)
        .map(|entry| entry.state.clone())
        .unwrap_or_default()
}

pub fn reset_add_source_submission_state(session_id: EntityId) {
    let mut st = ui_state().lock();
    let entry = st.add_source_submissions.entry(session_id).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = AddSourceSubmissionState::Idle;
}

pub(super) fn fail_add_source(message: String, cx: &mut Context<DesktopSession>) {
    let mut st = ui_state().lock();
    let entry = st.add_source_submissions.entry(cx.entity_id()).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = AddSourceSubmissionState::Failed { message };
    cx.notify();
}

/// Why the host did not add the account, for a rejected or failed `receipt`.
fn refusal_text(
    snapshot: &StoreSnapshot,
    provider: &str,
    kind: v1::AccountSourceKind,
    source_id: &str,
    receipt: &v1::Receipt,
) -> String {
    let is_folder = kind == v1::AccountSourceKind::Local;
    let failure =
        match AccountCopyState::of_receipt(snapshot, provider, kind, source_id.to_owned(), receipt)
        {
            AccountCopyState::AlreadyConnected { account_id } if account_id == source_id => {
                return "A sign-in for this account is still running.".to_owned();
            }
            AccountCopyState::AlreadyConnected { account_id } => {
                let source = snapshot.account_sources.get(&account_id);
                let name = source.map(|source| source.label.as_str());
                let name = name.filter(|name| !name.is_empty()).unwrap_or(&account_id);
                return format!("This login is already connected as {name}.");
            }
            AccountCopyState::Failed(failure) => failure,
            AccountCopyState::Copying | AccountCopyState::Added { .. } => {
                AccountCopyFailure::Unknown
            }
        };
    match failure {
        AccountCopyFailure::Unsupported => {
            let provider = provider_title(snapshot, provider);
            return if is_folder {
                format!("This host cannot copy a login for {provider}.")
            } else {
                format!("This host cannot add this kind of account for {provider}.")
            };
        }
        AccountCopyFailure::NoLogin if is_folder => {
            "The host did not accept this folder or name. Check them and try again."
        }
        AccountCopyFailure::NoLogin => {
            "The host did not accept these details. Check them and try again."
        }
        AccountCopyFailure::NameTaken => "Another account already uses this name or short id.",
        AccountCopyFailure::NotAllowed => "This device is not allowed to add accounts.",
        AccountCopyFailure::NoAnswer => "Akort did not get an answer in time. Try again.",
        AccountCopyFailure::Unknown => "The host could not add this account.",
    }
    .to_owned()
}

/// Why the host did not add an account that needs no login, for the answer to one.
fn keyless_refusal_text(
    snapshot: &StoreSnapshot,
    provider: &str,
    label: &str,
    receipt: &v1::Receipt,
) -> String {
    let kind = v1::AccountSourceKind::Local;
    match AccountCopyState::of_receipt(snapshot, provider, kind, String::new(), receipt) {
        AccountCopyState::AlreadyConnected { .. }
        | AccountCopyState::Failed(AccountCopyFailure::NameTaken) => {
            format!("{label} is already added.")
        }
        AccountCopyState::Failed(AccountCopyFailure::NotAllowed) => {
            "This device is not allowed to add accounts.".to_owned()
        }
        _ => format!("The host could not add {label}. Its folder may already hold a login."),
    }
}

/// Marks a submission as running; what answers it later must still be the current one.
pub(super) fn begin(session_id: EntityId, source_id: &str) -> u64 {
    let mut st = ui_state().lock();
    let entry = st.add_source_submissions.entry(session_id).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = AddSourceSubmissionState::Pending {
        request_seq: entry.req_seq,
        source_id: source_id.to_owned(),
    };
    entry.req_seq
}

pub(super) fn is_current(session_id: EntityId, seq: u64) -> bool {
    let st = ui_state().lock();
    let entry = st.add_source_submissions.get(&session_id);
    entry.is_some_and(|entry| entry.req_seq == seq)
}

pub(super) fn build_source(
    snapshot: &StoreSnapshot,
    draft: &AddSourceDraft,
    next_priority: u32,
) -> Result<v1::AccountSource, String> {
    let provider = account_setup::account_provider(snapshot, &draft.harness_key)?;
    let source = build_new_account_source(draft, next_priority)?;
    add_source_draft::ensure_usable_endpoint(provider, source)
}

/// An account on its way to the host, as the page tells of it.
struct Adding {
    seq: u64,
    source_id: String,
    harness_key: String,
    kind: v1::AccountSourceKind,
    label: String,
    /// What the form held; `None` for a keyless account, which has no form.
    typed: Option<AddSourceDraft>,
}

fn settle_added(
    session: &mut DesktopSession,
    adding: Adding,
    receipt: &v1::Receipt,
    cx: &mut Context<DesktopSession>,
) {
    let Adding {
        source_id,
        harness_key,
        kind,
        label,
        typed,
        ..
    } = adding;
    match classify_receipt("add account source", receipt) {
        ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
            if add_source_draft::holds_two_keys(kind, &harness_key) {
                client_key::forget(&client_key::KeyOwner::new_account(&harness_key), cx);
            }
            {
                let mut st = ui_state().lock();
                let entry = st.add_source_submissions.entry(cx.entity_id()).or_default();
                entry.state = AddSourceSubmissionState::Succeeded {
                    source_id,
                    harness_key,
                    kind,
                    message: format!("{label} is added."),
                };
            }
            if let Some(typed) = typed {
                add_source::clear_sent_draft(&typed, &session.snapshot, cx);
            }
            session.refresh_account_sources(cx);
        }
        ReceiptOutcome::Rejected(_) | ReceiptOutcome::Failed(_) => {
            let snapshot = &session.snapshot;
            let message = match typed {
                Some(_) => refusal_text(snapshot, &harness_key, kind, &source_id, receipt),
                None => keyless_refusal_text(snapshot, &harness_key, &label, receipt),
            };
            fail_add_source(message, cx);
        }
    }
}

fn send(
    session: &mut DesktopSession,
    rpc: Rpc<v1::Receipt>,
    adding: Adding,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            if !is_current(session_id, adding.seq) {
                return;
            }
            match outcome {
                Ok(Ok(receipt)) => settle_added(session, adding, &receipt, cx),
                Ok(Err(error)) => fail_add_source(format!("add account source: {error}"), cx),
                Err(join) => fail_add_source(format!("add account source: {join}"), cx),
            }
            cx.notify();
        })
        .ok();
    })
    .detach();
    cx.notify();
}

/// Sends `source` as the submission `seq`, made from what the form held as `typed`.
pub(super) fn send_source(
    session: &mut DesktopSession,
    source: v1::AccountSource,
    typed: AddSourceDraft,
    seq: u64,
    cx: &mut Context<DesktopSession>,
) {
    let adding = Adding {
        seq,
        source_id: typed.source_id.trim().to_owned(),
        harness_key: source.harness_key.clone(),
        kind: account_source_kind(&source),
        label: source.label.clone(),
        typed: Some(typed),
    };
    let rpc = session.store.add_account_source(source);
    send(session, rpc, adding, cx);
}

pub fn submit_add_account_source(
    session: &mut DesktopSession,
    draft: AddSourceDraft,
    next_priority: u32,
    cx: &mut Context<DesktopSession>,
) {
    match build_source(&session.snapshot, &draft, next_priority) {
        Ok(source) => {
            let seq = begin(cx.entity_id(), draft.source_id.trim());
            send_source(session, source, draft, seq, cx);
        }
        Err(message) => fail_add_source(message, cx),
    }
}

/// Adds the account `provider` offers without a login, under the host's name for it.
pub(super) fn submit_keyless(
    session: &mut DesktopSession,
    provider: &str,
    next_priority: u32,
    cx: &mut Context<DesktopSession>,
) {
    let offered = akort_ui_session::providers::descriptor(&session.snapshot, provider);
    let Some(offered) = offered.filter(|offered| !offered.keyless_label.is_empty()) else {
        fail_add_source(
            "This provider no longer offers an account without a sign-in.".to_owned(),
            cx,
        );
        return;
    };
    let (key, label) = (offered.provider_key.clone(), offered.keyless_label.clone());
    let rpc = session
        .store
        .add_keyless_account(&key, &label, next_priority);
    let adding = Adding {
        seq: begin(cx.entity_id(), ""),
        source_id: String::new(),
        harness_key: key,
        kind: v1::AccountSourceKind::Local,
        label,
        typed: None,
    };
    send(session, rpc, adding, cx);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::TestAppContext;

    use super::matrix_data::tests::{provider, snapshot};
    use super::*;
    use crate::settings::test_support::Harness;
    use v1::AccountSourceKind::{Custom, Local};

    fn refused(
        kind: v1::AccountSourceKind,
        code: Option<v1::IssueCode>,
        blocker: Option<&str>,
    ) -> String {
        let mut snapshot = snapshot(Vec::new(), vec![provider("sixth", &[])]);
        Arc::make_mut(&mut snapshot.account_sources).insert(
            "sixth-work".to_owned(),
            v1::AccountSource {
                label: "Work".to_owned(),
                ..Default::default()
            },
        );
        let receipt = v1::Receipt {
            phase: Some(v1::ReceiptPhase::Rejected as i32),
            issue: code.map(|code| v1::Issue {
                code: Some(code as i32),
                blockers: blocker.map(|id| v1::Ref {
                    kind: "account_sources".to_owned(),
                    id: id.to_owned(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            ..Default::default()
        };
        refusal_text(&snapshot, "sixth", kind, "sixth-new", &receipt)
    }

    #[test]
    fn every_provider_refusal_is_a_sentence_without_a_code() {
        use v1::IssueCode::{GateBlocked, InvalidArgument, Unsupported};
        assert_eq!(
            refused(Local, Some(Unsupported), None),
            "This host cannot copy a login for Sixth."
        );
        assert_eq!(
            refused(Local, Some(InvalidArgument), None),
            "This host cannot copy a login for Sixth.",
            "the listed provider has no import hook"
        );
        assert_eq!(
            refused(Custom, Some(Unsupported), None),
            "This host cannot add this kind of account for Sixth."
        );
        assert_eq!(
            refused(Local, Some(GateBlocked), Some("sixth-work")),
            "This login is already connected as Work."
        );
        assert_eq!(
            refused(Local, Some(GateBlocked), Some("sixth-new")),
            "A sign-in for this account is still running."
        );
        let codes = (0..=12).map(|code| v1::IssueCode::try_from(code).ok());
        for code in codes.chain([None]) {
            for kind in [Local, Custom] {
                let text = refused(kind, code, None);
                assert!(text.ends_with('.'), "{code:?}: {text}");
                assert!(!text.contains("add account source"), "{code:?}: {text}");
            }
        }
    }

    #[gpui::test]
    fn a_rejected_provider_account_ends_in_a_sentence(cx: &mut TestAppContext) {
        let mut h = Harness::open(cx, true);
        let id = h.session.entity_id();
        reset_add_source_submission_state(id);
        let draft = AddSourceDraft {
            source_id: "twice".to_owned(),
            harness_key: "codex".to_owned(),
            kind: Local,
            label: "Twice".to_owned(),
            upstream_identity: "me@example.com".to_owned(),
            base_url: String::new(),
            secret_scheme: None,
            secret_ref_override: String::new(),
            client_key_ref: None,
            home_path: "/Users/me/.akort/accounts/codex/twice".to_owned(),
        };
        for refused in [false, true] {
            h.session.update(&mut h.vcx, |s, cx| {
                submit_add_account_source(s, draft.clone(), 0, cx);
            });
            h.drive();
            match add_source_submission_state(id) {
                AddSourceSubmissionState::Succeeded { .. } => assert!(!refused),
                AddSourceSubmissionState::Failed { message } => {
                    assert!(refused, "{message}");
                    assert_eq!(
                        message,
                        "Another account already uses this name or short id."
                    );
                }
                other => panic!("no answer: {other:?}"),
            }
        }
    }
}
