//! Sends a command in three steps: shown at once, then recorded on the device, then dispatched.

use std::sync::Arc;

use super::{Inner, PendingCommand, PendingPhase, PendingPreview, State};
use crate::ClientError;
use crate::client::Rpc;
use crate::command::Command;
use crate::v1;

/// A pending row whose intent is not recorded yet; dropping it takes the row back.
pub(super) struct ShownCommand {
    inner: Arc<Inner>,
    pub(super) row: PendingCommand,
    /// Shared by all attempts of this request since the last dismissal.
    attempt: Arc<()>,
}

impl ShownCommand {
    /// Publishes `row` now, unless an earlier attempt of the same request already shows one.
    pub(super) fn publish(inner: Arc<Inner>, row: PendingCommand) -> Self {
        let id = row.client_request_id.clone();
        let mut state = inner.state.lock();
        let attempt = state.unrecorded.entry(id.clone()).or_default().clone();
        let is_shown = state.view.change_sent(&id, |shown, _| {
            shown.get_or_insert_with(|| row.clone());
        });
        if is_shown {
            inner.publish(&mut state);
        }
        drop(state);
        Self {
            inner,
            row,
            attempt,
        }
    }

    /// Whether nobody has dismissed the request since it is shown.
    pub(super) fn is_current(&self, state: &State) -> bool {
        let attempt = state.unrecorded.get(&self.row.client_request_id);
        attempt.is_some_and(|attempt| Arc::ptr_eq(attempt, &self.attempt))
    }
}

impl Drop for ShownCommand {
    fn drop(&mut self) {
        let id = &self.row.client_request_id;
        let mut state = self.inner.state.lock();
        let is_current = self.is_current(&state);
        // One count is the map's own. This one goes before the lock does, so that the last attempt sees it.
        let attempt = std::mem::take(&mut self.attempt);
        if !is_current || Arc::strong_count(&attempt) > 2 {
            return;
        }
        state.unrecorded.remove(id);
        // The row of a recorded command belongs to its owner.
        let is_saved = state.intents.get(id).is_some_and(|intent| intent.is_saved);
        if !is_saved && state.view.pending.get(id) == Some(&self.row) {
            state.view.change_sent(id, |row, _| *row = None);
            self.inner.publish(&mut state);
        }
    }
}

/// Refuses account-source commands whose secret reference fields carry raw secrets instead of `keychain:` or `vault:` refs.
fn check_secret_ref(field: &'static str, value: Option<&str>) -> Result<(), ClientError> {
    let Some(value) = value.filter(|v| !v.is_empty()) else {
        return Ok(());
    };
    if value.len() > akort_proto::MAX_SECRET_REF_BYTES {
        return Err(ClientError::InvalidArgument(format!(
            "{field} is invalid: longer than {} bytes",
            akort_proto::MAX_SECRET_REF_BYTES
        )));
    }
    let named = akort_proto::SECRET_REF_SCHEMES.iter().any(|scheme| {
        value
            .strip_prefix(scheme)
            .is_some_and(|name| !name.is_empty() && !name.chars().any(char::is_control))
    });
    if named {
        Ok(())
    } else {
        Err(ClientError::InvalidArgument(format!(
            "{field} is invalid: must be a keychain: or vault: reference"
        )))
    }
}

fn check_outbox_command(command: &Command) -> Result<(), ClientError> {
    let source = match command {
        Command::AddAccountSource(request) => request.source.as_ref(),
        Command::UpdateAccountSource(request) => request.source.as_ref(),
        _ => None,
    };
    if let Some(source) = source {
        check_secret_ref("secret_ref", source.secret_ref.as_deref())?;
        check_secret_ref("client_key_ref", source.client_key_ref.as_deref())?;
    }
    Ok(())
}

impl Inner {
    /// The pending row is visible when this returns, before the future is first polled.
    pub(super) fn submit(
        inner: Arc<Self>,
        mut command: Command,
        preview: PendingPreview,
    ) -> Rpc<v1::Receipt> {
        if let Err(error) = check_outbox_command(&command) {
            return Box::pin(async move { Err(error) });
        }
        let row = PendingCommand {
            client_request_id: command.bind(&inner.scope.environment_id, &inner.scope.device_id),
            method: command.method(),
            target: command.meta().and_then(|m| m.target.clone()),
            phase: PendingPhase::Sending,
            preview,
        };
        let shown = ShownCommand::publish(inner, row);
        Box::pin(Self::submit_shown(shown, command, None))
    }

    /// Hands `command` to its owner, with the identity of a repeatable one, and waits for the answer. Whoever stops waiting changes nothing once this was polled.
    pub(super) async fn submit_shown(
        shown: ShownCommand,
        mut command: Command,
        identity: Option<String>,
    ) -> Result<v1::Receipt, ClientError> {
        check_outbox_command(&command)?;
        let inner = shown.inner.clone();
        let id = command.bind(&inner.scope.environment_id, &inner.scope.device_id);
        debug_assert_eq!(id, shown.row.client_request_id);
        let answer = inner.hand_over(command, &shown, identity);
        answer.receipt().await
    }
}
