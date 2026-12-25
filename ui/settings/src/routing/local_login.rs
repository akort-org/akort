//! Launching a provider's own sign-in on the host and tracking how it went.

use super::*;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LocalLoginUiState {
    #[default]
    Idle,
    Launching {
        request_seq: u64,
        target_label: String,
    },
    Launched {
        target_label: String,
        session_id: String,
    },
    Failed {
        target_label: String,
        message: String,
    },
    /// The user dismissed a new sign-in to an account before it ended.
    RenewalDismissed { target_label: String },
}

#[derive(Debug, Clone, Default)]
pub(super) struct LocalLoginEntry {
    req_seq: u64,
    state: LocalLoginUiState,
}

pub fn clear_local_login_state(session_id: EntityId) {
    let mut st = ui_state().lock();
    let entry = st.local_login_states.entry(session_id).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = LocalLoginUiState::Idle;
}

pub fn local_login_state(session_id: EntityId) -> LocalLoginUiState {
    ui_state()
        .lock()
        .local_login_states
        .get(&session_id)
        .map(|entry| entry.state.clone())
        .unwrap_or_default()
}

pub(super) fn note_dismissed_renewal(target_label: String, session_id: EntityId) {
    let mut st = ui_state().lock();
    let entry = st.local_login_states.entry(session_id).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = LocalLoginUiState::RenewalDismissed { target_label };
}

pub(super) fn fail_local_login(
    target_label: String,
    message: String,
    cx: &mut Context<DesktopSession>,
) {
    let mut st = ui_state().lock();
    let entry = st.local_login_states.entry(cx.entity_id()).or_default();
    entry.req_seq = entry.req_seq.wrapping_add(1);
    entry.state = LocalLoginUiState::Failed {
        target_label,
        message,
    };
    cx.notify();
}

/// A provider whose sign-in takes a pasted code shows how it stands by itself; the others only tell that it opened.
pub fn trigger_local_account_login(
    session: &mut DesktopSession,
    source_id: &str,
    provider_key: &str,
    login_profile: Option<String>,
    callback_uri: Option<String>,
    cx: &mut Context<DesktopSession>,
) {
    let session_id = cx.entity_id();
    let trimmed_source = source_id.trim().to_owned();
    let normalized_provider = match provider_key.trim() {
        "" => account_setup::provider_of(&session.snapshot, &trimmed_source),
        given => Some(given),
    };
    let normalized_provider = normalized_provider.map(normalize_account_harness);
    let Some(normalized_provider) = normalized_provider else {
        let message = match trimmed_source.as_str() {
            "" => "No account was chosen.".to_owned(),
            source => format!("This machine has no account {source} any more."),
        };
        fail_local_login(trimmed_source, message, cx);
        return;
    };
    let target_label = if !trimmed_source.is_empty() {
        trimmed_source.clone()
    } else {
        normalized_provider.clone()
    };
    if let Err(message) =
        account_setup::check_login(&session.snapshot, &trimmed_source, &normalized_provider)
    {
        fail_local_login(target_label, message, cx);
        return;
    }
    if !trimmed_source.is_empty()
        && session.start_renewal(&normalized_provider, &trimmed_source, cx)
    {
        clear_local_login_state(session_id);
        return;
    }
    let seq = {
        let mut st = ui_state().lock();
        let entry = st.local_login_states.entry(session_id).or_default();
        entry.req_seq = entry.req_seq.wrapping_add(1);
        let seq = entry.req_seq;
        entry.state = LocalLoginUiState::Launching {
            request_seq: seq,
            target_label: target_label.clone(),
        };
        seq
    };
    let rpc = session.store.launch_local_account_login(
        &trimmed_source,
        &normalized_provider,
        login_profile,
        callback_uri,
    );
    let handle = session.rt.spawn(rpc);
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        this.update(cx, |session, cx| {
            let is_current = ui_state()
                .lock()
                .local_login_states
                .get(&session_id)
                .is_some_and(|entry| entry.req_seq == seq);
            if !is_current {
                return;
            }
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("launch local account login", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        let login_session_id = receipt
                            .result
                            .as_ref()
                            .map(|r| r.id.clone())
                            .unwrap_or_default();
                        ui_state()
                            .lock()
                            .local_login_states
                            .entry(session_id)
                            .or_default()
                            .state = LocalLoginUiState::Launched {
                            target_label,
                            session_id: login_session_id,
                        };
                        session.refresh_account_sources(cx);
                    }
                    ReceiptOutcome::Rejected(message) | ReceiptOutcome::Failed(message) => {
                        ui_state()
                            .lock()
                            .local_login_states
                            .entry(session_id)
                            .or_default()
                            .state = LocalLoginUiState::Failed {
                            target_label,
                            message,
                        };
                    }
                },
                Ok(Err(error)) => {
                    ui_state()
                        .lock()
                        .local_login_states
                        .entry(session_id)
                        .or_default()
                        .state = LocalLoginUiState::Failed {
                        target_label,
                        message: format!("launch local account login: {error}"),
                    };
                }
                Err(join) => {
                    ui_state()
                        .lock()
                        .local_login_states
                        .entry(session_id)
                        .or_default()
                        .state = LocalLoginUiState::Failed {
                        target_label,
                        message: format!("launch local account login: {join}"),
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
