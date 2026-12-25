//! Sending a new account source and tracking the host's answer.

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

pub fn submit_add_account_source(
    session: &mut DesktopSession,
    draft: AddSourceDraft,
    next_priority: u32,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let source = account_setup::account_provider(&session.snapshot, &draft.harness_key)
        .and_then(|_| build_new_account_source(&draft, next_priority));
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
                            ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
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
