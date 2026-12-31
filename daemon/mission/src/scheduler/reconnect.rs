//! Reconnect: `SetAccountStatus(ACTIVE)` on a Disconnected account, or on one whose login was rejected.

use akort_proto::v1::{self, AccountHealth, AccountLifecycleStatus as Status, IssueCode};

use super::{pool_error, report_missing_source, tx_state_dir};
use crate::error::{Rejection, gate_blocked, invalid, issue, not_found};
use crate::mission::{blockers, bump};
use crate::routing::accounts;
use crate::routing::cliproxy::cache_dir_key;
use crate::storage::{Accepted, Decision, Tx};

mod rejected;

pub(super) use rejected::{activate_rejected, lift_if_confirmed};

/// What the host found about the login of a Disconnected or rejected account before the transaction.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReconnectEvidence {
    /// The login, the proxy or the database could not be read; that proves nothing either way.
    Unreadable,
    /// A sign-in of the provider, into the home of `account` if it names one, may have changed which account holds which login.
    SigningIn { account: Option<String> },
    /// Holds for the account source at `generation`, while the provider has had only `sign_ins` sign-ins.
    Read {
        generation: u64,
        sign_ins: u64,
        sign_in: SignIn,
        credential: CredentialCheck,
    },
}

/// What the host found about a login that the provider may have rejected.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialCheck {
    /// Nothing was rejected when the host looked, so nothing was proven either.
    NotRejected,
    Rejected,
    /// The provider accepted the login of this credential epoch just now.
    Confirmed {
        epoch: u64,
    },
}

#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SignIn {
    Found,
    Missing,
    /// This other account, which is on, holds the same login.
    HeldBy(String),
}

const SIGN_IN_AGAIN_REASON: &str = "sign in to this account again";
const SOURCE_OFF_REASON: &str = "turn this account on first";

/// Makes the Disconnected `account` Active with unknown health, if its source is enabled and of the same harness and
/// `evidence` shows a login for the source as it is now.
pub(super) fn reconnect(
    tx: &mut Tx,
    account_id: &str,
    mut account: v1::Account,
    evidence: Option<ReconnectEvidence>,
) -> Decision {
    let source = usable_source(tx, account_id, &account)?;
    let evidence = sign_ins_since(tx, &source, evidence);
    let (sign_in, _) = current_read(account_id, source.generation, evidence)?;
    check_sign_in(sign_in)?;
    match tx.internal().accounts.get_mut(account_id) {
        Some(meta) => {
            meta.outage_since_ms = None;
            meta.retry_after_until_ms = None;
        }
        None => tracing::warn!(
            code = "account_without_meta",
            account_id,
            "a reconnected account has no scheduler record; no outage or retry time to clear"
        ),
    }
    account.status = Some(Status::AccountStatusActive as i32);
    account.pending_status = None;
    account.health = Some(AccountHealth::Unknown as i32);
    account.measured_at = None;
    let rev = bump(&mut account.r#ref);
    let result = account.r#ref.clone();
    tx.put(account);
    blockers::account_freed(tx, account_id, None);
    Ok(Accepted::completed(rev, result))
}

/// The account's source, refused unless it is enabled and of the account's harness.
fn usable_source(
    tx: &Tx,
    account_id: &str,
    account: &v1::Account,
) -> Result<accounts::AccountSource, Rejection> {
    let Some(source) = accounts::get(tx.sql, account_id).map_err(pool_error)? else {
        report_missing_source(account_id);
        return Err(not_found());
    };
    if accounts::harness_for_provider(&source.provider) != account.harness_key {
        tracing::error!(
            code = "account_source_harness_mismatch",
            account_id,
            provider = %source.provider,
            harness_key = %account.harness_key,
            "an account's source belongs to another harness; its reconnect is refused"
        );
        return Err(invalid());
    }
    if !source.enabled {
        tracing::warn!(
            code = "reconnect_source_disabled",
            account_id,
            "a turned off account cannot reconnect"
        );
        return Err(issue(IssueCode::GateBlocked).with_reason(SOURCE_OFF_REASON));
    }
    Ok(source)
}

/// Replaces evidence about a login folder that a sign-in of the provider, still running or already over, may have outdated.
fn sign_ins_since(
    tx: &Tx,
    source: &accounts::AccountSource,
    evidence: Option<ReconnectEvidence>,
) -> Option<ReconnectEvidence> {
    if !matches!(source.binding, accounts::Binding::Local { .. }) {
        return evidence;
    }
    let now = tx_state_dir(tx)
        .map(|dir| accounts::provider_sign_ins(&cache_dir_key(dir), &source.provider))
        .unwrap_or_default();
    let outdated = match &evidence {
        Some(ReconnectEvidence::Read { sign_ins, .. }) => *sign_ins != now.claimed,
        _ => false,
    };
    match now.running || outdated {
        true => Some(ReconnectEvidence::SigningIn {
            account: now.account,
        }),
        false => evidence,
    }
}

/// What `evidence` read of the account source at `current` generation; refused when it read nothing or another one.
fn current_read(
    account_id: &str,
    current: u64,
    evidence: Option<ReconnectEvidence>,
) -> Result<(SignIn, CredentialCheck), Rejection> {
    match evidence {
        Some(ReconnectEvidence::Unreadable) => {
            tracing::error!(
                code = "reconnect_evidence_unreadable",
                account_id,
                "a reconnect is refused: its login could not be read"
            );
            Err(issue(IssueCode::Unsupported))
        }
        Some(ReconnectEvidence::SigningIn { account }) => {
            tracing::warn!(
                code = "reconnect_while_signing_in",
                account_id,
                signing_in = account.as_deref(),
                "a reconnect is refused: a sign-in of its provider ran at the same time"
            );
            Err(match account {
                Some(account) => gate_blocked(source_ref(account), 1),
                None => issue(IssueCode::GateBlocked).with_count(1),
            })
        }
        Some(ReconnectEvidence::Read {
            generation,
            sign_in,
            credential,
            ..
        }) if generation == current => Ok((sign_in, credential)),
        _ => {
            tracing::warn!(
                code = "reconnect_evidence_stale",
                account_id,
                "a reconnect is refused: the account changed after its login was looked for"
            );
            Err(issue(IssueCode::RevisionConflict))
        }
    }
}

fn check_sign_in(sign_in: SignIn) -> Result<(), Rejection> {
    let sign_in_again = issue(IssueCode::GateBlocked).with_reason(SIGN_IN_AGAIN_REASON);
    match sign_in {
        SignIn::Found => Ok(()),
        SignIn::Missing => Err(sign_in_again),
        SignIn::HeldBy(holder) => Err(sign_in_again
            .with_blockers(source_ref(holder))
            .with_count(1)),
    }
}

fn source_ref(account_id: String) -> v1::Ref {
    v1::Ref {
        kind: "account_sources".into(),
        id: account_id,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use akort_proto::v1::AccountDrainPolicy;
    use rusqlite::params;

    use super::super::set_account_status;
    use super::*;
    use crate::state::{AccountMeta, DaemonState};
    use crate::storage::run_detached;

    const ID: &str = "work";

    /// A Disconnected, unhealthy codex account with an outage and a retry time; `source` is its row's provider and switch.
    fn disconnected(source: Option<(&str, bool)>) -> DaemonState {
        let mut state = DaemonState::default();
        state.internal.accounts.insert(
            ID.into(),
            AccountMeta {
                pool_key: "second-pool".into(),
                outage_since_ms: Some(1),
                retry_after_until_ms: Some(i64::MAX),
                ..Default::default()
            },
        );
        decide(&mut state, source, |tx| {
            let account = v1::Account {
                r#ref: Some(tx.make_ref("accounts", ID, 4)),
                harness_key: "codex".into(),
                status: Some(Status::AccountStatusDisconnected as i32),
                pending_status: Some(Status::AccountStatusDisconnected as i32),
                health: Some(AccountHealth::Unhealthy as i32),
                measured_at: Some(Default::default()),
                ..Default::default()
            };
            tx.put(account);
            Ok(Accepted::completed(4, None))
        })
        .expect("seeded");
        state
    }

    /// Runs `command` on a fresh database, which holds only the source row.
    fn decide(
        state: &mut DaemonState,
        source: Option<(&str, bool)>,
        command: impl FnOnce(&mut Tx) -> Decision,
    ) -> Decision {
        run_detached(state, "env", chrono::Utc::now(), |tx| {
            if let Some((provider, enabled)) = source {
                tx.sql
                    .execute(
                        "INSERT INTO account_sources (account_id, provider, provider_account_id,
                           source_kind, priority, enabled, refresh_owner, home_path, generation,
                           created_at_ms, updated_at_ms)
                         VALUES (?1, ?2, 'identity', 'local', 0, ?3, 'local_harness', '/home', 1, 0, 0)",
                        params![ID, provider, enabled],
                    )
                    .expect("insert the source");
            }
            command(tx)
        })
        .expect("no storage error")
    }

    fn set(state: &mut DaemonState, source: Option<(&str, bool)>, status: Status) -> Decision {
        let found = ReconnectEvidence::Read {
            generation: 1,
            sign_ins: 0,
            sign_in: SignIn::Found,
            credential: CredentialCheck::NotRejected,
        };
        set_with(state, source, status, Some(found))
    }

    fn set_with(
        state: &mut DaemonState,
        source: Option<(&str, bool)>,
        status: Status,
        evidence: Option<ReconnectEvidence>,
    ) -> Decision {
        let request = v1::SetAccountStatusRequest {
            harness_id: "codex".into(),
            account_id: ID.into(),
            status: Some(status as i32),
            drain_policy: Some(AccountDrainPolicy::AccountDrainKeepPins as i32),
            idempotency_key: "key".into(),
        };
        decide(state, source, |tx| {
            set_account_status(tx, &request, evidence)
        })
    }

    fn reason(rejection: &Rejection) -> Option<&str> {
        let provider = rejection.issue().provider.as_ref();
        provider.map(|provider| provider.reason_code.as_str())
    }

    #[test]
    fn reconnect_activates_the_account_and_forgets_its_old_health() {
        let source = Some(("codex", true));
        let mut state = disconnected(source);
        let accepted = set(&mut state, source, Status::AccountStatusActive).expect("reconnected");
        let account = state.get::<v1::Account>(ID).unwrap();
        assert_eq!(accepted.phase, Some(v1::ReceiptPhase::Completed));
        assert_eq!((accepted.revision, &accepted.result), (5, &account.r#ref));
        assert_eq!(account.status, Some(Status::AccountStatusActive as i32));
        assert_eq!(account.health, Some(AccountHealth::Unknown as i32));
        assert_eq!((account.pending_status, account.measured_at), (None, None));
        let meta = &state.internal.accounts[ID];
        assert_eq!(meta.pool_key, "second-pool");
        assert_eq!(
            (meta.outage_since_ms, meta.retry_after_until_ms),
            (None, None)
        );
    }

    #[test]
    fn a_refused_reconnect_changes_nothing() {
        for (source, code, why) in [
            (None, IssueCode::NotFound, None),
            (Some(("claude", false)), IssueCode::InvalidArgument, None),
            (
                Some(("codex", false)),
                IssueCode::GateBlocked,
                Some("turn this account on first"),
            ),
        ] {
            let mut state = disconnected(source);
            let before = state.get::<v1::Account>(ID).cloned();
            let refused = set(&mut state, source, Status::AccountStatusActive).unwrap_err();
            assert_eq!(refused.code(), Some(code), "{source:?}");
            assert_eq!(reason(&refused), why, "{source:?}");
            assert_eq!(state.get::<v1::Account>(ID).cloned(), before);
            let meta = &state.internal.accounts[ID];
            assert_eq!(meta.outage_since_ms, Some(1), "{source:?}");
            assert_eq!(meta.retry_after_until_ms, Some(i64::MAX), "{source:?}");
        }
    }

    #[test]
    fn a_reconnect_needs_a_login_found_for_the_source_as_it_is_now() {
        let source = Some(("codex", true));
        let read = |generation, sign_in| {
            Some(ReconnectEvidence::Read {
                generation,
                sign_ins: 0,
                sign_in,
                credential: CredentialCheck::NotRejected,
            })
        };
        let again = Some("sign in to this account again");
        for (evidence, code, why, holder) in [
            (None, IssueCode::RevisionConflict, None, None),
            (
                read(2, SignIn::Found),
                IssueCode::RevisionConflict,
                None,
                None,
            ),
            (
                read(2, SignIn::Missing),
                IssueCode::RevisionConflict,
                None,
                None,
            ),
            (
                Some(ReconnectEvidence::Unreadable),
                IssueCode::Unsupported,
                None,
                None,
            ),
            (
                Some(ReconnectEvidence::SigningIn {
                    account: Some("other".into()),
                }),
                IssueCode::GateBlocked,
                None,
                Some("other"),
            ),
            (
                Some(ReconnectEvidence::SigningIn { account: None }),
                IssueCode::GateBlocked,
                None,
                None,
            ),
            (
                Some(ReconnectEvidence::Read {
                    generation: 1,
                    sign_ins: 1,
                    sign_in: SignIn::Found,
                    credential: CredentialCheck::NotRejected,
                }),
                IssueCode::GateBlocked,
                None,
                None,
            ),
            (
                read(1, SignIn::Missing),
                IssueCode::GateBlocked,
                again,
                None,
            ),
            (
                read(1, SignIn::HeldBy("other".into())),
                IssueCode::GateBlocked,
                again,
                Some("other"),
            ),
        ] {
            let case = format!("{evidence:?}");
            let mut state = disconnected(source);
            let before = state.get::<v1::Account>(ID).cloned();
            let active = Status::AccountStatusActive;
            let refused = set_with(&mut state, source, active, evidence).unwrap_err();
            assert_eq!(refused.code(), Some(code), "{case}");
            assert_eq!(reason(&refused), why, "{case}");
            let blockers = refused.issue().blockers.as_ref();
            assert_eq!(blockers.map(|by| by.id.as_str()), holder, "{case}");
            assert_eq!(state.get::<v1::Account>(ID).cloned(), before, "{case}");
            assert_eq!(state.internal.accounts[ID].outage_since_ms, Some(1));
        }
    }

    #[test]
    fn a_disconnected_account_takes_no_other_status() {
        let source = Some(("codex", true));
        for status in [
            Status::AccountStatusCooldown,
            Status::AccountStatusDraining,
            Status::AccountStatusDisabled,
            Status::AccountStatusDisconnected,
        ] {
            let mut state = disconnected(source);
            let refused = set(&mut state, source, status).unwrap_err();
            assert_eq!(refused.code(), Some(IssueCode::GateBlocked), "{status:?}");
        }
    }
}
