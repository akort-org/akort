//! Follows a request that may have reached the host: its receipt first, then its recorded command, never a new one.

use std::collections::BTreeMap;
use std::sync::{Arc, Weak};

use parking_lot::Mutex;
use tokio::sync::OwnedMutexGuard;

use super::Inner;
use crate::ClientError;
use crate::client::Rpc;
use crate::command::Command;
use crate::v1;

/// Lets one attempt of a request finish before the next one of the same id starts.
#[derive(Default)]
pub(super) struct RequestTurns(Mutex<BTreeMap<String, Weak<tokio::sync::Mutex<()>>>>);

impl RequestTurns {
    pub(super) async fn take(&self, id: &str) -> OwnedMutexGuard<()> {
        let turn = {
            let mut turns = self.0.lock();
            turns.retain(|_, turn| turn.strong_count() > 0);
            let known = turns.get(id).and_then(Weak::upgrade);
            known.unwrap_or_else(|| {
                let turn = Arc::new(tokio::sync::Mutex::new(()));
                turns.insert(id.to_owned(), Arc::downgrade(&turn));
                turn
            })
        };
        turn.lock_owned().await
    }
}

fn held(id: &str) -> ClientError {
    ClientError::Transport(format!("outcome of {id} unknown; held for validation"))
}

impl Inner {
    /// The host's receipt of this request; `None` only when the host says that it has none.
    pub(super) async fn find_receipt(&self, id: &str) -> Result<Option<v1::Receipt>, ClientError> {
        let query = v1::ReceiptQuery {
            environment_id: self.scope.environment_id.clone(),
            device_id: self.scope.device_id.clone(),
            client_request_id: id.to_owned(),
        };
        match self.client.get_receipt(query).await?.lookup {
            Some(v1::receipt_lookup::Lookup::Receipt(receipt)) => Ok(Some(receipt)),
            Some(v1::receipt_lookup::Lookup::Absent(_)) => Ok(None),
            None => Err(ClientError::IncompatibleProtocol(
                "empty receipt lookup".into(),
            )),
        }
    }

    /// The command an earlier attempt recorded under this id, in this process or before a restart.
    pub(super) async fn recorded(&self, id: &str) -> Result<Option<Command>, ClientError> {
        let known = self.state.lock().commands.get(id).cloned();
        if known.is_some() {
            return Ok(known);
        }
        let local = self.storage.load(self.scope.clone()).await?;
        let Some(intent) = local.intents.get(id) else {
            return Ok(None);
        };
        let command = Command::decode(&intent.method, &intent.payload);
        command.map(Some).ok_or_else(|| {
            ClientError::DeviceStorage(format!(
                "the stored {} command {id} cannot be read; it is kept and not sent",
                intent.method
            ))
        })
    }

    /// Follows a committed outcome; only explicit absence permits resending an eligible identical intent.
    pub(super) fn reconcile(inner: Arc<Self>, id: String) -> Rpc<v1::Receipt> {
        Box::pin(async move {
            let receipt = match inner.find_receipt(&id).await? {
                Some(receipt) => receipt,
                None => {
                    let command = inner.recorded(&id).await?;
                    let command = command.filter(Command::resend_eligible);
                    let command = command.ok_or_else(|| held(&id))?;
                    command.dispatch(inner.client.as_ref()).await?
                }
            };
            inner.settle(receipt.clone()).await?;
            Ok(receipt)
        })
    }

    /// Repeats a recorded command for a caller that keeps its content: a definite refusal forgets the record, so that the caller may start over.
    pub(super) async fn repeat(
        &self,
        id: &str,
        command: Command,
    ) -> Result<v1::Receipt, ClientError> {
        let sent = match self.find_receipt(id).await {
            Ok(Some(receipt)) => Ok(receipt),
            Ok(None) if command.resend_eligible() => {
                match command.dispatch(self.client.as_ref()).await {
                    Err(error) if !error.is_transport() => {
                        self.forget(id).await?;
                        return Err(error);
                    }
                    sent => sent,
                }
            }
            Ok(None) => Err(held(id)),
            Err(error) => Err(error),
        };
        match sent {
            Ok(receipt) => {
                self.settle(receipt.clone()).await?;
                Ok(receipt)
            }
            Err(error) => {
                self.mark_unknown(id);
                Err(error)
            }
        }
    }
}
