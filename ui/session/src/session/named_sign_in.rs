//! The sign-ins this session started for new named accounts and for ones it renews, and how each one stands.

use std::sync::Arc;

use akort_accounts::account_name::{NamedAccount, named_account};
use akort_client::{NamedLoginOutcome, Rpc, StoreSnapshot, named_login_outcome};
use gpui::Context;

use super::DesktopSession;
use crate::providers::provider_title;
use crate::v1;

mod board;
mod paste_code;
mod refusal;
mod renewal;
#[cfg(test)]
mod tests;

use paste_code::{Failure, Stage, takes_pasted_code};
pub use refusal::RefusedAt;
use refusal::{Refusal, Subject, answer_of, login_blocker};
pub use renewal::turned_off;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NamedSignInPhase {
    Starting,
    Open,
    /// The page is being prepared.
    Preparing,
    /// Waits for the code from the sign-in page.
    AwaitingCode,
    /// The code was sent; the host checks it.
    Finishing,
    /// A renewed account is there with its new login.
    Added,
    /// `label` is the existing account's label, or its id when it has none.
    AlreadyConnected {
        label: String,
    },
    /// The host did not start it.
    Refused {
        at: RefusedAt,
        message: String,
    },
    /// It opened but did not finish.
    Failed {
        message: String,
    },
}

/// A sign-in the host opened.
#[derive(Debug, Clone)]
struct Opened {
    attempt_id: u64,
    request_id: String,
    /// Why it could not finish, once it failed and the host said so.
    blocker: Option<String>,
    /// Only for a provider whose sign-in takes a pasted code.
    stage: Option<Stage>,
    /// Started for a capture, which takes it along when it goes.
    for_board: bool,
    /// How the store says it ended; the session's snapshot can still be older.
    ended: Option<NamedLoginOutcome>,
}

impl Opened {
    fn new(attempt_id: u64, request_id: String) -> Self {
        Self {
            attempt_id,
            request_id,
            blocker: None,
            stage: None,
            for_board: false,
            ended: None,
        }
    }
}

#[derive(Debug, Clone)]
enum Attempt {
    Starting,
    Open(Opened),
    Refused(Refusal),
    /// What a capture shows; no host was asked.
    Shown(NamedSignInPhase),
}

#[derive(Debug, Clone)]
pub struct NamedSignIn {
    pub provider: Arc<str>,
    pub account: NamedAccount,
    paste_code: bool,
    /// The account is there already and gets a new login.
    renews: bool,
    attempt_id: u64,
    attempt: Attempt,
    /// An attempt before this one that may still be running on the host; never kept with `paste_code`, which opens no window there.
    earlier: Option<Opened>,
}

impl NamedSignIn {
    pub fn is_for(&self, provider: &str, account_id: &str) -> bool {
        &*self.provider == provider && self.account.account_id == account_id
    }

    /// A sign-in window opened before this attempt may still be waiting for the user.
    #[doc(hidden)]
    pub fn has_earlier_window(&self) -> bool {
        self.earlier.is_some()
    }

    fn outcome(&self, snapshot: &StoreSnapshot, opened: &Opened) -> NamedLoginOutcome {
        match named_login_outcome(snapshot, &opened.request_id) {
            NamedLoginOutcome::Open
                if !self.renews && snapshot.accounts.contains_key(&self.account.account_id) =>
            {
                NamedLoginOutcome::Added {
                    account_id: self.account.account_id.clone(),
                }
            }
            NamedLoginOutcome::Open => opened.ended.clone().unwrap_or(NamedLoginOutcome::Open),
            outcome => outcome,
        }
    }

    fn still_running(&self, snapshot: &StoreSnapshot) -> Option<Opened> {
        if self.paste_code {
            return None;
        }
        let opened = match &self.attempt {
            Attempt::Open(opened) => Some(opened),
            Attempt::Starting | Attempt::Refused(_) => self.earlier.as_ref(),
            Attempt::Shown(_) => None,
        }?;
        (self.outcome(snapshot, opened) == NamedLoginOutcome::Open).then(|| opened.clone())
    }

    fn opened_as(&mut self, request_id: &str) -> Option<&mut Opened> {
        let current = match &mut self.attempt {
            Attempt::Open(opened) => Some(opened),
            Attempt::Starting | Attempt::Refused(_) | Attempt::Shown(_) => None,
        };
        let mut all = current.into_iter().chain(&mut self.earlier);
        all.find(|opened| opened.request_id == request_id)
    }

    fn phase(&self, snapshot: &StoreSnapshot) -> NamedSignInPhase {
        let phase_of = |opened: &Opened| {
            let outcome = self.outcome(snapshot, opened);
            self.phase_of(snapshot, outcome, opened)
        };
        let earlier = self.earlier.as_ref().map(phase_of);
        match &self.attempt {
            Attempt::Open(opened) => phase_of(opened),
            Attempt::Starting => match earlier {
                Some(NamedSignInPhase::Added) => NamedSignInPhase::Added,
                _ => NamedSignInPhase::Starting,
            },
            Attempt::Refused(refusal) => match earlier {
                None | Some(NamedSignInPhase::Open) => NamedSignInPhase::Refused {
                    at: refusal.at,
                    message: refusal.message.clone(),
                },
                Some(ended) => ended,
            },
            Attempt::Shown(phase) => phase.clone(),
        }
    }

    fn phase_of(
        &self,
        snapshot: &StoreSnapshot,
        outcome: NamedLoginOutcome,
        opened: &Opened,
    ) -> NamedSignInPhase {
        match outcome {
            NamedLoginOutcome::Open => {
                let title = || provider_title(snapshot, &self.provider);
                let stage = opened.stage.as_ref();
                stage.map_or(NamedSignInPhase::Open, |stage| {
                    self.stage_phase(stage, title)
                })
            }
            NamedLoginOutcome::Added { .. } => NamedSignInPhase::Added,
            NamedLoginOutcome::AlreadyConnected { account_id } => {
                NamedSignInPhase::AlreadyConnected {
                    label: account_label(snapshot, account_id),
                }
            }
            NamedLoginOutcome::Refused if self.renews => NamedSignInPhase::Failed {
                message: turned_off(
                    "The sign-in saved the logins of two different people.",
                    &self.account.label,
                ),
            },
            NamedLoginOutcome::Refused | NamedLoginOutcome::Failed => {
                let title = provider_title(snapshot, &self.provider);
                let message = match (&opened.stage, &opened.blocker) {
                    (Some(Stage::Failed(why @ Failure::BadPage)), _) => {
                        self.failure_text(*why, &title)
                    }
                    (_, Some(blocker)) => self.with_account(blocker.clone()),
                    (_, None) if self.paste_code => self.failure_text(Failure::NotFinished, &title),
                    (_, None) => {
                        format!("The sign-in to {title} did not finish, so no account was added.")
                    }
                };
                NamedSignInPhase::Failed { message }
            }
        }
    }
}

fn account_label(snapshot: &StoreSnapshot, account_id: String) -> String {
    let source = snapshot.account_sources.get(&account_id);
    let account = snapshot.accounts.get(&account_id);
    let labels = [
        source.map(|source| &source.label),
        account.map(|account| &account.label),
    ];
    let label = labels
        .into_iter()
        .flatten()
        .find(|label| !label.trim().is_empty());
    label.cloned().unwrap_or(account_id)
}

impl DesktopSession {
    /// Asks the host to open `provider`'s own sign-in for a new account called `name`.
    pub fn start_named_sign_in(&mut self, provider: &str, name: &str, cx: &mut Context<Self>) {
        let account = match named_account(provider, name) {
            Ok(account) => account,
            Err(reason) => {
                tracing::warn!(provider, reason, "no sign-in can start for this name");
                self.report_failure(super::failures::Failure::input(reason), cx);
                return;
            }
        };
        let rpc = self
            .store
            .launch_named_account_login(provider, &account.label);
        self.start_sign_in(provider.into(), account, false, rpc, cx);
    }

    fn start_sign_in(
        &mut self,
        provider: Arc<str>,
        account: NamedAccount,
        renews: bool,
        rpc: Rpc<v1::Receipt>,
        cx: &mut Context<Self>,
    ) {
        let attempt = Attempt::Starting;
        let attempt_id = self.put_sign_in(provider.clone(), account.clone(), renews, attempt);
        let handle = self.rt.spawn(rpc);
        cx.spawn(async move |this, cx| {
            let outcome = handle.await;
            this.update(cx, |session, cx| {
                let title = provider_title(&session.snapshot, &provider);
                let subject = Subject {
                    title: &title,
                    name: &account.label,
                    paste_code: takes_pasted_code(&session.snapshot, &provider),
                    renews,
                };
                let answer = answer_of(subject, outcome);
                let account_id = &account.account_id;
                session
                    .named_sign_in_answered(&provider, account_id, attempt_id, renews, answer, cx);
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Those for new accounts, in start order, one per provider and account id; one started again keeps its place.
    pub fn named_sign_ins(&self) -> &[NamedSignIn] {
        &self.named_sign_ins
    }

    pub fn named_sign_in_phase(&self, sign_in: &NamedSignIn) -> NamedSignInPhase {
        sign_in.phase(&self.snapshot)
    }

    /// Forgets the sign-in here; one already open on the host goes on and can still add its account.
    pub fn dismiss_named_sign_in(
        &mut self,
        provider: &str,
        account_id: &str,
        cx: &mut Context<Self>,
    ) {
        let before = self.sign_ins().count();
        self.keep_sign_ins(|sign_in| !sign_in.is_for(provider, account_id));
        if self.sign_ins().count() != before {
            cx.notify();
        }
    }

    /// Those for new accounts and the renewals.
    pub(crate) fn sign_ins(&self) -> impl Iterator<Item = &NamedSignIn> {
        self.named_sign_ins.iter().chain(&self.renewals)
    }

    fn sign_ins_mut(&mut self) -> impl Iterator<Item = &mut NamedSignIn> {
        self.named_sign_ins.iter_mut().chain(&mut self.renewals)
    }

    fn keep_sign_ins(&mut self, keep: impl Fn(&NamedSignIn) -> bool) {
        self.named_sign_ins.retain(&keep);
        self.renewals.retain(&keep);
    }

    fn put_sign_in(
        &mut self,
        provider: Arc<str>,
        account: NamedAccount,
        renews: bool,
        attempt: Attempt,
    ) -> u64 {
        self.named_sign_in_seq += 1;
        let attempt_id = self.named_sign_in_seq;
        let paste_code = takes_pasted_code(&self.snapshot, &provider);
        // An account is either new or there, so what is left of the other kind is over.
        let (same, other) = match renews {
            true => (&mut self.renewals, &mut self.named_sign_ins),
            false => (&mut self.named_sign_ins, &mut self.renewals),
        };
        other.retain(|sign_in| !sign_in.is_for(&provider, &account.account_id));
        let place = same
            .iter()
            .position(|sign_in| sign_in.is_for(&provider, &account.account_id));
        let earlier = place.and_then(|at| same[at].still_running(&self.snapshot));
        let sign_in = NamedSignIn {
            provider,
            account,
            paste_code,
            renews,
            attempt_id,
            attempt,
            earlier,
        };
        match place {
            Some(at) => same[at] = sign_in,
            None => same.push(sign_in),
        }
        attempt_id
    }

    /// `None` once the sign-in was dismissed or replaced.
    fn opened_as(&mut self, request_id: &str) -> Option<&mut Opened> {
        self.sign_ins_mut()
            .find_map(|sign_in| sign_in.opened_as(request_id))
    }

    /// `answer` is the request id of a sign-in the host opened.
    fn named_sign_in_answered(
        &mut self,
        provider: &Arc<str>,
        account_id: &str,
        attempt_id: u64,
        renews: bool,
        answer: Result<String, Refusal>,
        cx: &mut Context<Self>,
    ) {
        if let Ok(request_id) = &answer {
            self.follow_named_sign_in(provider, account_id, renews, request_id.clone(), cx);
        }
        let sign_in = self
            .sign_ins_mut()
            .find(|sign_in| sign_in.is_for(provider, account_id));
        let Some(sign_in) = sign_in else {
            return;
        };
        match answer {
            Ok(request_id) if sign_in.attempt_id == attempt_id => {
                let mut opened = Opened::new(attempt_id, request_id.clone());
                opened.stage = sign_in.paste_code.then_some(Stage::Preparing);
                sign_in.attempt = Attempt::Open(opened);
                sign_in.earlier = None;
                if sign_in.paste_code {
                    self.await_sign_in_page(attempt_id, &request_id, cx);
                }
            }
            Err(refusal) if sign_in.attempt_id == attempt_id => {
                let is_generic = refusal.is_generic;
                sign_in.attempt = Attempt::Refused(refusal);
                if is_generic {
                    self.read_login_blocker(provider, cx, move |session, blocker| {
                        let sign_in = session
                            .sign_ins_mut()
                            .find(|sign_in| sign_in.attempt_id == attempt_id)?;
                        let blocker = sign_in.with_account(blocker);
                        match &mut sign_in.attempt {
                            Attempt::Refused(refusal) => refusal.message = blocker,
                            Attempt::Starting | Attempt::Open(_) | Attempt::Shown(_) => {
                                return None;
                            }
                        }
                        Some(())
                    });
                }
            }
            // The host runs one sign-in per account, so an open newer attempt means this one is over.
            Ok(request_id)
                if !sign_in.paste_code && !matches!(sign_in.attempt, Attempt::Open(_)) =>
            {
                let shown = sign_in.earlier.as_ref().map(|opened| opened.attempt_id);
                if shown.is_none_or(|shown| shown < attempt_id) {
                    sign_in.earlier = Some(Opened::new(attempt_id, request_id));
                }
            }
            Ok(_) | Err(_) => {}
        }
        cx.notify();
    }

    /// The account's sign-in source is not streamed, so it is read once the account is there.
    fn follow_named_sign_in(
        &self,
        provider: &Arc<str>,
        account_id: &str,
        renews: bool,
        request_id: String,
        cx: &mut Context<Self>,
    ) {
        let (id, request) = (account_id.to_owned(), request_id.clone());
        let ended = self.store.wait_for(move |snapshot| {
            (!renews && snapshot.accounts.contains_key(&id))
                || named_login_outcome(snapshot, &request) != NamedLoginOutcome::Open
        });
        let handle = self.rt.spawn(ended);
        let (provider, account_id) = (provider.clone(), account_id.to_owned());
        cx.spawn(async move |this, cx| match handle.await {
            Ok(Ok(snapshot)) => {
                this.update(cx, |session, cx| {
                    session.sign_in_settled(&request_id, &snapshot, cx);
                })
                .ok();
                let outcome = named_login_outcome(&snapshot, &request_id);
                let added = matches!(outcome, NamedLoginOutcome::Added { .. });
                if added || (!renews && snapshot.accounts.contains_key(&account_id)) {
                    this.update(cx, |session, cx| session.refresh_account_sources(cx))
                        .ok();
                    return;
                }
                let duplicate = matches!(outcome, NamedLoginOutcome::AlreadyConnected { .. });
                tracing::warn!(%provider, duplicate, "a sign-in ended without a new account");
                if renews && (duplicate || outcome == NamedLoginOutcome::Refused) {
                    // The host turned the account off, which shows even when the renewal was dismissed.
                    this.update(cx, |session, cx| session.refresh_account_sources(cx))
                        .ok();
                } else if !duplicate {
                    this.update(cx, |session, cx| {
                        if session.opened_as(&request_id).is_none() {
                            return;
                        }
                        session.read_login_blocker(&provider, cx, move |session, blocker| {
                            session.opened_as(&request_id)?.blocker = Some(blocker);
                            Some(())
                        });
                    })
                    .ok();
                }
            }
            Ok(Err(error)) => tracing::debug!(%error, "stopped waiting for a sign-in to end"),
            Err(error) => tracing::warn!(%error, "waiting for a sign-in to end failed"),
        })
        .detach();
    }

    /// Receipts carry no text, so what stops the sign-in is read from the provider's fresh descriptor.
    /// `show` returns `None` when the attempt was dismissed or replaced.
    fn read_login_blocker(
        &self,
        provider: &Arc<str>,
        cx: &mut Context<Self>,
        show: impl FnOnce(&mut Self, String) -> Option<()> + 'static,
    ) {
        let handle = self.rt.spawn(self.store.refresh_account_sources());
        let provider = provider.clone();
        cx.spawn(async move |this, cx| {
            let listed = handle.await;
            let error: &dyn std::fmt::Display = match &listed {
                Ok(Ok(_)) => {
                    this.update(cx, |session, cx| {
                        let snapshot = session.store.snapshot();
                        let Some(blocker) = login_blocker(&snapshot, &provider) else {
                            return;
                        };
                        match show(session, blocker) {
                            Some(()) => cx.notify(),
                            None => tracing::debug!(%provider, "the failed sign-in is not shown any more"),
                        }
                    })
                    .ok();
                    return;
                }
                Ok(Err(error)) => error,
                Err(error) => error,
            };
            tracing::warn!(%provider, %error, "why a sign-in failed was not read; it keeps the general text");
        })
        .detach();
    }
}
