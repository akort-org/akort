//! Sign-ins that end with a pasted code; neither the code nor the link is ever stored or logged.

use std::fmt;
use std::time::Duration;

use akort_client::{ClientError, StoreSnapshot, continue_account_login_request};
use gpui::Context;
use tokio::task::{JoinError, JoinHandle};

use super::{Attempt, DesktopSession, NamedSignIn, NamedSignInPhase as Phase, Opened};
use crate::providers::{descriptor, hooks, provider_title};
use crate::v1;

/// How often the host is asked for the page while it prepares it.
pub(super) const ASK_EVERY: Duration = Duration::from_secs(1);
/// The host ends every sign-in after this long.
pub(super) const LOGIN_LIMIT: Duration = Duration::from_secs(600);
/// How long the receipt of a sign-in the host calls ended may take to arrive.
pub(super) const RECEIPT_GRACE: Duration = Duration::from_secs(5);
const MAX_LINK_BYTES: usize = 4_096;

const BAD_PAGE: &str = "This machine sent an unusable sign-in page.";
const TOO_OLD: &str =
    "This machine cannot finish a sign-in with a pasted code yet. Update Akort on it.";
const NO_CODE: &str = "Paste the code from the sign-in page first.";
const BAD_CODE: &str =
    "That is not a usable code. Copy the code, or the page's whole address, as one line.";
const NOT_READY: &str = "The sign-in page is not ready yet.";
const NOT_RUNNING: &str = "This sign-in is not running any more. Start again to get a new page.";

/// The provider's sign-in ends with a code the user pastes here.
pub(super) fn takes_pasted_code(snapshot: &StoreSnapshot, provider: &str) -> bool {
    descriptor(snapshot, provider).is_some_and(|provider| hooks(provider).login_paste_code)
}

pub(super) fn not_finished(title: &str) -> String {
    format!(
        "The sign-in to {title} did not finish, so no account was added. Start again to get a new page."
    )
}

/// A checked sign-in link.
#[derive(Clone)]
pub(super) struct SignInLink(String);

impl fmt::Debug for SignInLink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SignInLink([REDACTED])")
    }
}

impl SignInLink {
    /// Takes only an https link with a host and without user info.
    pub(super) fn parse(link: String) -> Option<Self> {
        let rest = link.strip_prefix("https://")?;
        let authority = rest.split(['/', '?', '#']).next()?;
        let (host, port) = authority.split_once(':').unwrap_or((authority, "443"));
        let usable = link.len() <= MAX_LINK_BYTES
            && link.bytes().all(|b| b.is_ascii_graphic() && b != b'\\')
            && !host.is_empty()
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            && port.parse::<u16>().is_ok();
        usable.then_some(Self(link))
    }
}

/// How far an open sign-in with a pasted code is, until its receipt says how it ended.
#[derive(Debug, Clone)]
pub(super) enum Stage {
    Preparing,
    AwaitingCode(SignInLink),
    Finishing,
    Failed(String),
}

impl Stage {
    pub(super) fn phase(&self) -> Phase {
        match self {
            Self::Preparing => Phase::Preparing,
            Self::AwaitingCode(_) => Phase::AwaitingCode,
            Self::Finishing => Phase::Finishing,
            Self::Failed(message) => Phase::Failed {
                message: message.clone(),
            },
        }
    }
}

/// What the host said, without any text of its own.
enum Answer {
    State(v1::AccountLoginState, String),
    /// It is unknown whether the host got the call.
    Lost(&'static str),
    TooOld,
    Refused(&'static str),
}

type Asked = Result<Result<v1::ContinueAccountLoginResponse, ClientError>, JoinError>;

impl Answer {
    fn of(asked: Asked) -> Self {
        let error = match asked {
            Ok(Ok(response)) => {
                let state = response.state.map(v1::AccountLoginState::try_from);
                return match state {
                    Some(Ok(state)) => Self::State(state, response.sign_in_url),
                    Some(Err(_)) | None => Self::Lost("no known state"),
                };
            }
            Ok(Err(error)) => error,
            Err(_) => return Self::Lost("the call was cut off"),
        };
        match error {
            error if error.is_transport() => Self::Lost("transport"),
            ClientError::IncompatibleProtocol(_) => Self::TooOld,
            ClientError::Unauthorized(_) => Self::Refused("unauthorized"),
            ClientError::InvalidArgument(_) => Self::Refused("invalid argument"),
            ClientError::NotFound(_) => Self::Refused("not found"),
            ClientError::Conflict(_) => Self::Refused("conflict"),
            _ => Self::Refused("other"),
        }
    }
}

impl DesktopSession {
    /// Opens the page the host prepared in this computer's browser; only for a user's click.
    pub fn open_sign_in_page(&mut self, provider: &str, account_id: &str, cx: &mut Context<Self>) {
        let sign_in = self.sign_in_for(provider, account_id);
        let waiting = sign_in.filter(|one| one.phase(&self.snapshot) == Phase::AwaitingCode);
        match waiting.map(|one| &one.attempt) {
            Some(Attempt::Open(Opened {
                stage: Some(Stage::AwaitingCode(link)),
                ..
            })) => cx.open_url(&link.0),
            _ => tracing::warn!(provider, "there is no sign-in page to open"),
        }
    }

    /// Takes the code once. `Err` is a text for beside the field and never quotes the input; the attempt goes on.
    pub fn finish_named_sign_in(
        &mut self,
        provider: &str,
        account_id: &str,
        code: String,
        cx: &mut Context<Self>,
    ) -> Result<(), &'static str> {
        let sign_in = self.sign_in_for(provider, account_id).ok_or(NOT_RUNNING)?;
        match sign_in.phase(&self.snapshot) {
            Phase::AwaitingCode => {}
            Phase::Finishing => return Ok(()),
            Phase::Starting | Phase::Preparing => return Err(NOT_READY),
            _ => return Err(NOT_RUNNING),
        }
        let Attempt::Open(opened) = &sign_in.attempt else {
            return Err(NOT_RUNNING);
        };
        let attempt_id = sign_in.attempt_id;
        let code = code.trim();
        if code.is_empty() {
            return Err(NO_CODE);
        }
        let request = self.login_request(&opened.request_id, Some(code.to_owned()));
        let asked = self.ask_login(request.map_err(|_| BAD_CODE)?);
        self.set_stage(attempt_id, Stage::Finishing, cx);
        cx.spawn(async move |this, cx| {
            let answer = Answer::of(asked.await);
            this.update(cx, |session, cx| {
                session.code_answered(attempt_id, answer, cx)
            })
            .ok();
        })
        .detach();
        Ok(())
    }

    /// Asks until the page is there, the sign-in ended or was dismissed or replaced, or its time is over.
    pub(super) fn await_sign_in_page(
        &mut self,
        attempt_id: u64,
        request_id: &str,
        cx: &mut Context<Self>,
    ) {
        let Ok(request) = self.login_request(request_id, None) else {
            self.fail_sign_in(attempt_id, "its request id is invalid", not_finished, cx);
            return;
        };
        self.fail_after(LOGIN_LIMIT, attempt_id, Phase::Preparing, cx);
        cx.spawn(async move |this, cx| {
            let mut warned = false;
            loop {
                cx.background_executor().timer(ASK_EVERY).await;
                let asked = this.update(cx, |session, _| {
                    let waits = session.stands_at(attempt_id, &Phase::Preparing);
                    waits.then(|| session.ask_login(request.clone()))
                });
                let Ok(Some(asked)) = asked else {
                    return;
                };
                let answer = Answer::of(asked.await);
                if let Answer::Lost(reason) = &answer
                    && !warned
                {
                    warned = true;
                    tracing::warn!(attempt_id, reason, "no sign-in page yet; asking again");
                }
                let shown = this.update(cx, |session, cx| {
                    session.page_answered(attempt_id, answer, cx);
                });
                if shown.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// The receipt ended the sign-in, so its link is of no use any more.
    pub(super) fn drop_sign_in_page(&mut self, request_id: &str) {
        if let Some(opened) = self.opened_as(request_id)
            && matches!(opened.stage, Some(Stage::AwaitingCode(_)))
        {
            opened.stage = Some(Stage::Finishing);
        }
    }

    fn page_answered(&mut self, attempt_id: u64, answer: Answer, cx: &mut Context<Self>) {
        use v1::AccountLoginState as State;
        if !self.stands_at(attempt_id, &Phase::Preparing) {
            return;
        }
        match answer {
            Answer::State(State::AwaitingCode, link) if !link.is_empty() => {
                match SignInLink::parse(link) {
                    Some(link) => self.set_stage(attempt_id, Stage::AwaitingCode(link), cx),
                    None => {
                        let text = |_: &str| BAD_PAGE.to_owned();
                        self.fail_sign_in(attempt_id, "its page is unusable", text, cx);
                    }
                }
            }
            Answer::State(State::Starting | State::AwaitingCode, _) | Answer::Lost(_) => {}
            Answer::State(State::Finishing, _) => self.set_stage(attempt_id, Stage::Finishing, cx),
            Answer::State(State::Ended, _) => self.sign_in_ended(attempt_id, cx),
            Answer::TooOld => self.host_too_old(attempt_id, cx),
            Answer::Refused(reason) => self.fail_sign_in(attempt_id, reason, not_finished, cx),
        }
    }

    fn code_answered(&mut self, attempt_id: u64, answer: Answer, cx: &mut Context<Self>) {
        if !self.stands_at(attempt_id, &Phase::Finishing) {
            return;
        }
        match answer {
            Answer::State(v1::AccountLoginState::Ended, _) => self.sign_in_ended(attempt_id, cx),
            Answer::State(..) => {}
            Answer::Lost(reason) => tracing::warn!(
                attempt_id,
                reason,
                "no answer to a pasted code; the receipt decides"
            ),
            Answer::TooOld => self.host_too_old(attempt_id, cx),
            Answer::Refused(reason) => self.fail_sign_in(attempt_id, reason, not_finished, cx),
        }
    }

    /// The receipt says how it ended; without one in time no account was added.
    fn sign_in_ended(&mut self, attempt_id: u64, cx: &mut Context<Self>) {
        self.set_stage(attempt_id, Stage::Finishing, cx);
        self.fail_after(RECEIPT_GRACE, attempt_id, Phase::Finishing, cx);
    }

    fn host_too_old(&mut self, attempt_id: u64, cx: &mut Context<Self>) {
        let text = |_: &str| TOO_OLD.to_owned();
        self.fail_sign_in(attempt_id, "the host is too old", text, cx);
    }

    /// Fails the sign-in when it still stands at `phase` after `time`.
    fn fail_after(&self, time: Duration, attempt_id: u64, phase: Phase, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(time).await;
            this.update(cx, |session, cx| {
                if session.stands_at(attempt_id, &phase) {
                    session.fail_sign_in(attempt_id, "its time is over", not_finished, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    fn fail_sign_in(
        &mut self,
        attempt_id: u64,
        reason: &'static str,
        text: impl FnOnce(&str) -> String,
        cx: &mut Context<Self>,
    ) {
        let Some(sign_in) = self.sign_in_of(attempt_id) else {
            return;
        };
        let provider = &sign_in.provider;
        tracing::warn!(%provider, attempt_id, reason, "a sign-in with a pasted code failed");
        let message = text(&provider_title(&self.snapshot, provider));
        self.set_stage(attempt_id, Stage::Failed(message), cx);
    }

    fn login_request(
        &self,
        request_id: &str,
        code: Option<String>,
    ) -> Result<v1::ContinueAccountLoginRequest, ClientError> {
        let target = v1::Target {
            environment_id: self.store.scope().environment_id.clone(),
            ..Default::default()
        };
        continue_account_login_request(target, request_id, code)
    }

    /// A direct call: the store must never see its code or link.
    fn ask_login(
        &self,
        request: v1::ContinueAccountLoginRequest,
    ) -> JoinHandle<Result<v1::ContinueAccountLoginResponse, ClientError>> {
        let client = self.store.client();
        self.rt.spawn(client.continue_account_login(request))
    }

    fn sign_in_for(&self, provider: &str, account_id: &str) -> Option<&NamedSignIn> {
        let mut shown = self.named_sign_ins.iter();
        shown.find(|sign_in| sign_in.is_for(provider, account_id))
    }

    fn sign_in_of(&self, attempt_id: u64) -> Option<&NamedSignIn> {
        let mut shown = self.named_sign_ins.iter();
        shown.find(|sign_in| sign_in.attempt_id == attempt_id)
    }

    fn stands_at(&self, attempt_id: u64, phase: &Phase) -> bool {
        let sign_in = self.sign_in_of(attempt_id);
        sign_in.is_some_and(|sign_in| sign_in.phase(&self.snapshot) == *phase)
    }

    fn set_stage(&mut self, attempt_id: u64, stage: Stage, cx: &mut Context<Self>) {
        let mut shown = self.named_sign_ins.iter_mut();
        let sign_in = shown.find(|sign_in| sign_in.attempt_id == attempt_id);
        if let Some(Attempt::Open(opened)) = sign_in.map(|sign_in| &mut sign_in.attempt) {
            opened.stage = Some(stage);
            cx.notify();
        }
    }
}
