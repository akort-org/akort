//! The permission broker: policy is decided live on every ask, and what the owner must decide becomes a card.

use std::sync::Arc;

use akort_proto::v1::IssueCode;
use akort_providers::permission::{
    AskKey, OutstandingAsk, PermissionAsk, PermissionBroker, Recorded, Verdict,
};

use crate::Io;
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection, issue};
use crate::internal;
use crate::pool::TurnAttempt;
use crate::session::StoreError;
use crate::storage::Tx;

mod card;
mod preview;
mod rules;
#[cfg(test)]
mod tests;
mod ticket;

use card::End;
use rules::{Outcome, Ruling};
use ticket::CardTicket;

const NOT_RECORDED: &str = "this request could not be recorded";
const NOT_CHECKED: &str = "this request could not be checked against the agent's permissions";

/// Answers every permission ask of every session; it keeps no state outside the database.
pub struct PermissionHub {
    daemon: Arc<AkortDaemon>,
}

impl PermissionHub {
    pub fn new(daemon: Arc<AkortDaemon>) -> Self {
        Self { daemon }
    }

    /// Closes every card that no session can take an answer for. Runs once boot has reconciled the sessions.
    pub async fn recover(&self) -> Result<(), String> {
        let closed = self
            .daemon
            .host(|tx| {
                let mut closed = 0_usize;
                for (request_id, key) in card::undelivered(tx.state()) {
                    if rules::fence(tx.state(), tx.sql, &key)
                        .map_err(|error| unreadable(&key, &error))?
                        .is_some()
                    {
                        continue;
                    }
                    // Its own savepoint: one card that cannot close must not keep the others open.
                    let ended = tx
                        .savepoint(|tx| {
                            card::end(tx, &request_id, End::Withdrawn).map_err(DaemonError::from)
                        })
                        .map_err(|error| {
                            tracing::error!(code = "permission_recover_failed", %error, "closing orphaned permission cards broke the transaction");
                            issue(IssueCode::Unsupported)
                        })?;
                    match ended {
                        Ok(()) => closed += 1,
                        Err(error) => {
                            tracing::error!(code = "permission_card_close_failed", agent_id = %key.agent_id, request_id, %error, "an orphaned permission card stays open");
                        }
                    }
                }
                Ok(closed)
            })
            .await;
        match flatten(closed) {
            Ok(0) => Ok(()),
            Ok(closed) => {
                tracing::warn!(
                    code = "permission_cards_orphaned",
                    closed,
                    "closed permission cards whose session cannot take an answer"
                );
                Ok(())
            }
            Err(reason) => {
                tracing::error!(
                    code = "permission_recover_failed",
                    %reason,
                    "orphaned permission cards were not closed"
                );
                Err(reason)
            }
        }
    }

    async fn decide(&self, ask: PermissionAsk) -> Recorded {
        let ask = Arc::new(ask);
        let (daemon, asked) = (self.daemon.clone(), ask.clone());
        let read = internal::read_sql(&self.daemon, move |sql| {
            // Looks at files, so it runs before the projection is locked.
            let own_files = rules::reads_own_files(daemon.state_dir(), &asked);
            let ruling = daemon
                .read(|state| rules::rule(state, sql, &asked, own_files))
                .map_err(|error| DaemonError::Invalid(error.to_string()))?;
            Ok((ruling, own_files))
        })
        .await;
        let (ruling, own_files) = match read {
            Ok(read) => read,
            Err(error) => {
                tracing::error!(code = "permission_check_failed", agent_id = %ask.key.agent_id, %error, "a permission ask could not be checked; denied");
                return Recorded::Decided(rules::deny(NOT_CHECKED));
            }
        };
        let outcome = match ruling {
            Ruling::Settled(outcome) => outcome,
            Ruling::AskOwner(_) => return self.ask_owner(ask, own_files).await,
        };
        self.recorded(&ask.key, outcome, internal::commits(&self.daemon))
    }

    /// Writes the card, unless the rules, read again in its transaction, now decide without the owner.
    async fn ask_owner(&self, ask: Arc<PermissionAsk>, own_files: bool) -> Recorded {
        // Before the card exists, so that no answer to it can be missed.
        let commits = internal::commits(&self.daemon);
        let asked = ask.clone();
        let written = self
            .daemon
            .host(move |tx| {
                let ruling = rules::rule(tx.state(), tx.sql, &asked, own_files)
                    .map_err(|error| unreadable(&asked.key, &error))?;
                match ruling {
                    Ruling::Settled(outcome) => Ok(outcome),
                    Ruling::AskOwner(session) => card::open(tx, &asked, session).map(Outcome::Card),
                }
            })
            .await;
        match flatten(written) {
            Ok(outcome) => self.recorded(&ask.key, outcome, commits),
            Err(reason) => {
                tracing::error!(
                    code = "permission_card_failed",
                    agent_id = %ask.key.agent_id,
                    ask = %ask.key.provider_request_ref,
                    reason,
                    "the card for a permission ask could not be written; denied"
                );
                Recorded::Decided(rules::deny(NOT_RECORDED))
            }
        }
    }

    fn recorded(&self, key: &AskKey, outcome: Outcome, commits: ticket::Commits) -> Recorded {
        match outcome {
            Outcome::Decided(verdict) => {
                if let Verdict::Deny { reason } = &verdict {
                    tracing::info!(agent_id = %key.agent_id, ask = %key.provider_request_ref, reason, "permission denied");
                }
                Recorded::Decided(verdict)
            }
            Outcome::Card(request_id) => Recorded::Waiting(Box::new(CardTicket::new(
                self.daemon.clone(),
                commits,
                request_id,
            ))),
        }
    }

    /// Ends the ask's card if it has one that is not over; an ask decided without a card has nothing to end.
    async fn end(&self, key: &AskKey, end: End) {
        let found = self.daemon.read(|state| {
            card::find(state, key)
                .filter(|(_, card)| !card.is_over())
                .map(|(request, _)| crate::state::ref_id(&request.r#ref))
        });
        let Some(request_id) = found else {
            return;
        };
        let ended = self
            .daemon
            .host(move |tx| card::end(tx, &request_id, end))
            .await;
        if let Err(reason) = flatten(ended) {
            tracing::error!(
                code = "permission_card_close_failed",
                agent_id = %key.agent_id,
                ask = %key.provider_request_ref,
                ?end,
                reason,
                "the end of a permission ask could not be recorded"
            );
        }
    }
}

impl PermissionBroker for PermissionHub {
    fn record<'a>(&'a self, ask: PermissionAsk) -> Io<'a, Recorded> {
        Box::pin(self.decide(ask))
    }

    fn cancel<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(self.end(key, End::Withdrawn))
    }

    fn delivered<'a>(&'a self, key: &'a AskKey) -> Io<'a, ()> {
        Box::pin(self.end(key, End::Delivered))
    }

    fn outstanding<'a>(
        &'a self,
        agent_id: &'a str,
        session_gen: i64,
    ) -> Io<'a, Vec<OutstandingAsk>> {
        Box::pin(async move {
            self.daemon
                .read(|state| card::outstanding(state, agent_id, session_gen))
        })
    }
}

/// Closes every card of `attempt` whose reply is not confirmed; the caller settles the attempt in the same transaction.
pub fn close_open_in_tx(tx: &mut Tx, agent: &str, attempt: &TurnAttempt) -> Result<(), Rejection> {
    for (request_id, key) in card::undelivered_of(tx.state(), agent) {
        if key.attempt == *attempt {
            card::end(tx, &request_id, End::Withdrawn)?;
        }
    }
    Ok(())
}

fn unreadable(key: &AskKey, error: &StoreError) -> Rejection {
    tracing::error!(code = "permission_session_unreadable", agent_id = %key.agent_id, %error, "the session behind a permission ask cannot be read");
    issue(IssueCode::Unsupported)
}

fn flatten<T>(written: Result<Result<T, Rejection>, tonic::Status>) -> Result<T, String> {
    match written {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(rejection)) => Err(format!("{:?}", rejection.issue())),
        Err(status) => Err(status.to_string()),
    }
}
