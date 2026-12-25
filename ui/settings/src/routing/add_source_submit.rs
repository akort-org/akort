//! Sending a new account source and tracking the host's answer.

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

pub fn submit_add_account_source(
    session: &mut DesktopSession,
    draft: AddSourceDraft,
    next_priority: u32,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let source = account_setup::account_provider(&session.snapshot, &draft.harness_key).and_then(
        |provider| {
            let source = build_new_account_source(&draft, next_priority)?;
            add_source_draft::ensure_usable_endpoint(provider, source)
        },
    );
    match source {
        Ok(source) => {
            let source_id = source
                .r#ref
                .as_ref()
                .map(|r| r.id.clone())
                .unwrap_or_else(|| draft.source_id.trim().to_owned());
            let harness_key = source.harness_key.clone();
            let kind = account_source_kind(&source);
            let seq = {
                let mut st = ui_state().lock();
                let entry = st.add_source_submissions.entry(session_id).or_default();
                entry.req_seq = entry.req_seq.wrapping_add(1);
                let seq = entry.req_seq;
                entry.state = AddSourceSubmissionState::Pending {
                    request_seq: seq,
                    source_id: source_id.clone(),
                };
                seq
            };
            let rpc = session.store.add_account_source(source);
            let handle = session.rt.spawn(rpc);
            cx.spawn(async move |this, cx| {
                let outcome = handle.await;
                this.update(cx, |session, cx| {
                    let is_current = ui_state()
                        .lock()
                        .add_source_submissions
                        .get(&session_id)
                        .is_some_and(|entry| entry.req_seq == seq);
                    if !is_current {
                        return;
                    }
                    match outcome {
                        Ok(Ok(receipt)) => match classify_receipt("add account source", &receipt) {
                            ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                                {
                                    let mut st = ui_state().lock();
                                    let entry =
                                        st.add_source_submissions.entry(session_id).or_default();
                                    entry.state = AddSourceSubmissionState::Succeeded {
                                        source_id: source_id.clone(),
                                        harness_key,
                                        kind,
                                        message: format!("{} is added.", draft.label.trim()),
                                    };
                                }
                                add_source::clear_sent_draft(&draft, &session.snapshot, cx);
                                session.refresh_account_sources(cx);
                            }
                            ReceiptOutcome::Rejected(_) | ReceiptOutcome::Failed(_) => {
                                let message = refusal_text(
                                    &session.snapshot,
                                    &harness_key,
                                    kind,
                                    &source_id,
                                    &receipt,
                                );
                                ui_state()
                                    .lock()
                                    .add_source_submissions
                                    .entry(session_id)
                                    .or_default()
                                    .state = AddSourceSubmissionState::Failed { message };
                            }
                        },
                        Ok(Err(error)) => {
                            ui_state()
                                .lock()
                                .add_source_submissions
                                .entry(session_id)
                                .or_default()
                                .state = AddSourceSubmissionState::Failed {
                                message: format!("add account source: {error}"),
                            };
                        }
                        Err(join) => {
                            ui_state()
                                .lock()
                                .add_source_submissions
                                .entry(session_id)
                                .or_default()
                                .state = AddSourceSubmissionState::Failed {
                                message: format!("add account source: {join}"),
                            };
                        }
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
            cx.notify();
        }
        Err(message) => fail_add_source(message, cx),
    }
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
