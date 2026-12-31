//! Sends a command in three steps: shown at once, then recorded on the device, then dispatched.

use std::sync::Arc;

use super::{Inner, PendingCommand, PendingPhase, PendingPreview};
use crate::ClientError;
use crate::client::Rpc;
use crate::command::Command;
use crate::outbox::{LocalBatch, PendingIntent};
use crate::v1;

/// A pending row whose intent is not recorded yet; dropping it takes the row back.
pub(super) struct ShownCommand {
    inner: Arc<Inner>,
    row: PendingCommand,
    is_recorded: bool,
}

impl ShownCommand {
    /// Publishes `row` now, unless an earlier attempt of the same request already shows one.
    pub(super) fn publish(inner: Arc<Inner>, row: PendingCommand) -> Self {
        {
            let mut state = inner.state.lock();
            let id = row.client_request_id.clone();
            *state.unrecorded.entry(id.clone()).or_default() += 1;
            if !state.view.pending.contains_key(&id) {
                Arc::make_mut(&mut state.view.pending).insert(id, row.clone());
                inner.publish(&mut state);
            }
        }
        Self {
            inner,
            row,
            is_recorded: false,
        }
    }

    /// Makes `command` available to resends: `State::commands` only ever holds recorded intents.
    pub(super) fn set_recorded(mut self, command: Command) {
        self.is_recorded = true;
        let id = &self.row.client_request_id;
        let mut state = self.inner.state.lock();
        state.end_recording(id);
        state.commands.insert(id.clone(), command);
        if state.view.pending.get(id) != Some(&self.row) {
            Arc::make_mut(&mut state.view.pending).insert(id.clone(), self.row.clone());
            self.inner.publish(&mut state);
        }
    }
}

impl Drop for ShownCommand {
    fn drop(&mut self) {
        if self.is_recorded {
            return;
        }
        let id = &self.row.client_request_id;
        let mut state = self.inner.state.lock();
        // An earlier attempt that is recorded, or another still being recorded, keeps the row.
        if state.end_recording(id) && !state.commands.contains_key(id) {
            Arc::make_mut(&mut state.view.pending).remove(id);
            self.inner.publish(&mut state);
        }
    }
}

impl super::State {
    /// True when no other attempt of this request is still being recorded.
    fn end_recording(&mut self, id: &str) -> bool {
        match self.unrecorded.get_mut(id) {
            Some(attempts) if *attempts > 1 => {
                *attempts -= 1;
                false
            }
            _ => {
                self.unrecorded.remove(id);
                true
            }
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

    /// Records and dispatches `command`, with the identity of a repeatable one; if it cannot be recorded it is not sent and its row goes away.
    pub(super) async fn submit_shown(
        shown: ShownCommand,
        mut command: Command,
        identity: Option<String>,
    ) -> Result<v1::Receipt, ClientError> {
        check_outbox_command(&command)?;
        let inner = shown.inner.clone();
        let id = command.bind(&inner.scope.environment_id, &inner.scope.device_id);
        debug_assert_eq!(id, shown.row.client_request_id);
        let mut batch = LocalBatch::new(inner.scope.clone());
        batch.put_intents.push(PendingIntent {
            client_request_id: id.clone(),
            method: command.method().to_owned(),
            payload: command.encode(),
        });
        batch
            .put_identities
            .extend(identity.map(|identity| (id.clone(), identity)));
        inner.storage.commit(batch).await?;
        shown.set_recorded(command.clone());
        match inner.dispatch_command(&id, command).await {
            Ok(receipt) => {
                inner.settle(receipt.clone()).await?;
                Ok(receipt)
            }
            Err(error) if error.is_transport() => {
                inner.mark_unknown(&id);
                Inner::reconcile(inner.clone(), id).await
            }
            Err(error) => {
                inner.forget(&id).await?;
                Err(error)
            }
        }
    }
}
