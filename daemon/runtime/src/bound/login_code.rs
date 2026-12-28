// SPDX-License-Identifier: AGPL-3.0-only
//! Sign-ins finished with a pasted code: the link their CLI prints, the one code it gets, and who may ask. Memory only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use akort_daemon_kernel::login_files::LoginStyle;
use akort_daemon_routing::routing::accounts::{LocalLoginOutcome, local_logins};
use akort_daemon_routing::routing::login_store::{LoginSnapshot, read_home_login};
use akort_daemon_routing::routing::provider_port::AccountProviders;
use akort_proto::v1;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Notify, oneshot, watch};
use tonic::Status;
use zeroize::Zeroizing;

use crate::daemon::Actor;

mod link;

use link::{LinkSearch, Searched};

/// One text for an unknown id, a sign-in of someone else and one that takes no code, so no answer tells them apart.
pub(crate) const NOT_YOURS: &str =
    "No sign-in that you started on this device is waiting for a code.";
pub(crate) const TOO_EARLY: &str =
    "This sign-in has not shown its link yet. Open the link first, then send the code.";
pub(crate) const CODE_USED: &str =
    "This sign-in takes only one code and is finishing now. If it fails, start again.";
pub(crate) const ALREADY_ENDED: &str = "This sign-in has already ended. Start again.";

pub(crate) const NO_LINK: &str = "The sign-in printed too much text without a sign-in link.";
pub(crate) const NO_SIGN_IN_LINK: &str = "The sign-in ended without showing a sign-in link.";
pub(crate) const READ_FAILED: &str = "reading the sign-in output failed";
pub(crate) const NOTHING_SAVED: &str = "The sign-in finished but saved no login for this account.";

pub(crate) const REPLACED: &str = "A newer sign-in for this account took its place.";

pub(crate) const STOPPED: &str = "Akort is shutting down.";

/// How long a shutdown waits for the sign-ins it stops.
const DRAIN_LIMIT: Duration = Duration::from_secs(5);

const READ_BYTES: usize = 8 * 1024;

/// The launch that started a sign-in, and who sent it.
#[derive(PartialEq, Eq, Hash)]
struct Starter {
    dir_key: PathBuf,
    principal: String,
    device: String,
    request_id: String,
}

impl Starter {
    fn new(dir_key: &Path, actor: &Actor, request_id: &str) -> Self {
        Self {
            dir_key: dir_key.to_path_buf(),
            principal: actor.principal.clone(),
            device: actor.device.clone(),
            request_id: request_id.to_owned(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LoginFlow {
    PasteCode(&'static [&'static str]),
    OpenPrintedUrl(&'static [&'static str]),
    Background,
}

enum State {
    Starting,
    AwaitingCode {
        link: Zeroizing<String>,
        code: oneshot::Sender<Zeroizing<Vec<u8>>>,
    },
    AwaitingBrowser,
    Finishing,
    /// A newer sign-in of its starter waits until this one has ended.
    Replaced,
    Ended,
    /// Its CLI hears back from the browser by itself, or that is not known yet.
    TakesNoCode,
}

struct SessionState {
    state: State,
    takes_code: bool,
    link_opened: bool,
}

struct Session {
    id: String,
    /// The account a named sign-in will add, or the one that signs in again.
    account_id: Option<String>,
    inner: Mutex<SessionState>,
    changed: Notify,
}

impl Session {
    async fn ended(&self) {
        self.reaches(|state| matches!(state, State::Ended)).await;
    }

    async fn reaches(&self, wanted: impl Fn(&State) -> bool) {
        loop {
            let mut changed = std::pin::pin!(self.changed.notified());
            changed.as_mut().enable();
            if wanted(&self.inner.lock().state) {
                return;
            }
            changed.await;
        }
    }
}

static ENTRIES: LazyLock<Mutex<HashMap<Starter, Arc<Session>>>> = LazyLock::new(Default::default);

/// The running side of a sign-in; dropping it wipes the link and leaves only the fact that it ended.
pub(crate) struct LoginCode {
    session: Arc<Session>,
    shutdown: watch::Receiver<bool>,
}

impl LoginCode {
    /// For a session that was just claimed; it stays untracked until `begin` confirms its style.
    pub(crate) fn open(
        dir_key: &Path,
        actor: &Actor,
        request_id: &str,
        session_id: &str,
        account_id: Option<&str>,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        let session = Arc::new(Session {
            id: session_id.to_owned(),
            account_id: account_id.map(str::to_owned),
            inner: Mutex::new(SessionState {
                state: State::TakesNoCode,
                takes_code: false,
                link_opened: false,
            }),
            changed: Notify::new(),
        });
        let mut entries = ENTRIES.lock();
        let logins = local_logins().0.lock();
        entries.retain(|starter, session| {
            let over = matches!(
                session.inner.lock().state,
                State::Ended | State::TakesNoCode
            );
            let key = (starter.dir_key.clone(), session.id.clone());
            !over || logins.statuses.contains_key(&key)
        });
        let starter = Starter::new(dir_key, actor, request_id);
        entries.insert(starter, Arc::clone(&session));
        Self { session, shutdown }
    }

    /// Confirms the provider's login style and transitions an unstarted session into its tracked state.
    pub(crate) fn begin(&self, style: Option<LoginStyle>) -> LoginFlow {
        let mut inner = self.session.inner.lock();
        let (flow, changed) = match style {
            Some(LoginStyle::PasteCode { url_hosts }) => {
                let changed = if matches!(inner.state, State::TakesNoCode) {
                    inner.state = State::Starting;
                    inner.takes_code = true;
                    true
                } else {
                    false
                };
                (LoginFlow::PasteCode(url_hosts), changed)
            }
            Some(LoginStyle::OpensPrintedUrl { url_hosts }) => {
                let changed = if matches!(inner.state, State::TakesNoCode | State::Starting) {
                    inner.state = State::AwaitingBrowser;
                    inner.takes_code = false;
                    true
                } else {
                    false
                };
                (LoginFlow::OpenPrintedUrl(url_hosts), changed)
            }
            Some(LoginStyle::OpensBrowser) | None => {
                let changed = if matches!(inner.state, State::Starting | State::AwaitingBrowser) {
                    inner.state = State::TakesNoCode;
                    inner.takes_code = false;
                    true
                } else {
                    false
                };
                (LoginFlow::Background, changed)
            }
        };
        drop(inner);
        if changed {
            self.session.changed.notify_waiters();
        }
        flow
    }

    #[cfg(all(test, unix))]
    pub(crate) fn link_hosts(&self, style: Option<LoginStyle>) -> Option<&'static [&'static str]> {
        match self.begin(style) {
            LoginFlow::PasteCode(hosts) => Some(hosts),
            LoginFlow::OpenPrintedUrl(_) | LoginFlow::Background => None,
        }
    }

    #[cfg(all(test, unix))]
    pub(crate) fn takes_code(&self) -> bool {
        self.session.inner.lock().takes_code
    }

    /// Whether this sign-in tracks concurrency, replacement, shutdown drain, and receipt settlement.
    pub(crate) fn tracks_lifecycle(&self) -> bool {
        !matches!(self.session.inner.lock().state, State::TakesNoCode)
    }

    /// Whether an allowed printed sign-in link was opened during this session.
    pub(crate) fn link_opened(&self) -> bool {
        self.session.inner.lock().link_opened
    }

    /// Opens the first allowed printed sign-in link and drains stdout; aborts on replacement or shutdown.
    pub(crate) async fn talk_printed_url(
        &self,
        hosts: &'static [&'static str],
        from: impl AsyncRead + Unpin,
        open: impl FnOnce(&str) -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        let replaced = self
            .session
            .reaches(|state| matches!(state, State::Replaced));
        let mut shutdown = self.shutdown.clone();
        let talk = async {
            open_printed_link(hosts, from, |url| {
                open(url)?;
                self.session.inner.lock().link_opened = true;
                Ok(())
            })
            .await?;
            std::future::pending().await
        };
        tokio::select! {
            biased;
            () = replaced => Err(REPLACED),
            _ = shutdown.wait_for(|stop| *stop) => Err(STOPPED),
            failed = talk => failed,
        }
    }

    /// [`Self::converse`] until the CLI exits; an error as soon as a newer sign-in replaces this one or the daemon stops.
    pub(crate) async fn talk(
        &self,
        hosts: &'static [&'static str],
        to: impl AsyncWrite + Unpin,
        from: impl AsyncRead + Unpin,
    ) -> Result<(), &'static str> {
        let replaced = self
            .session
            .reaches(|state| matches!(state, State::Replaced));
        let mut shutdown = self.shutdown.clone();
        let talk = async {
            self.converse(hosts, to, from).await?;
            std::future::pending().await
        };
        tokio::select! {
            biased;
            () = replaced => Err(REPLACED),
            // Also when the daemon is gone without a signal.
            _ = shutdown.wait_for(|stop| *stop) => Err(STOPPED),
            failed = talk => failed,
        }
    }

    /// Offers the link the CLI prints on `from`, hands it the one code on `to` and closes that; nothing else it prints is kept.
    async fn converse(
        &self,
        hosts: &'static [&'static str],
        mut to: impl AsyncWrite + Unpin,
        mut from: impl AsyncRead + Unpin,
    ) -> Result<(), &'static str> {
        let session_id = &self.session.id;
        let mut chunk = Zeroizing::new(vec![0; READ_BYTES]);
        let mut search = LinkSearch::new(hosts);
        let link = loop {
            let read = read(&mut from, &mut chunk).await;
            if read == 0 {
                tracing::warn!(code = "login_link_missing", %session_id, "the sign-in closed its output without a link");
                return Ok(());
            }
            match search.push(&chunk[..read]) {
                Searched::Nothing => {}
                Searched::Link(link) => break link,
                Searched::Full => {
                    tracing::warn!(code = "login_link_missing", %session_id, "the sign-in printed too much without a link");
                    return Err(NO_LINK);
                }
            }
        };
        drop(search);
        let (code, pasted) = oneshot::channel();
        {
            let mut inner = self.session.inner.lock();
            if !matches!(inner.state, State::Starting) {
                return Ok(());
            }
            inner.state = State::AwaitingCode { link, code };
        }
        tracing::info!(%session_id, "the sign-in waits for a pasted code");
        let answer = async move {
            if let Ok(line) = pasted.await
                && let Err(error) = to.write_all(&line).await
            {
                tracing::warn!(%session_id, kind = ?error.kind(), "the sign-in did not take its code");
            }
        };
        let drain = async { while read(&mut from, &mut chunk).await > 0 {} };
        tokio::join!(answer, drain);
        Ok(())
    }

    /// The CLI is gone, so its link is of no more use. From here on nothing replaces the sign-in; an error when something did.
    pub(crate) fn finish(&self) -> Result<(), &'static str> {
        let mut inner = self.session.inner.lock();
        match inner.state {
            State::TakesNoCode => {}
            State::Replaced => return Err(REPLACED),
            _ => inner.state = State::Finishing,
        }
        Ok(())
    }
}

impl Drop for LoginCode {
    fn drop(&mut self) {
        if *self.shutdown.borrow() || self.shutdown.has_changed().is_err() {
            // The next daemon on this ledger knows nothing of the sign-in.
            let mut entries = ENTRIES.lock();
            entries.retain(|_, session| !Arc::ptr_eq(session, &self.session));
        }
        let mut inner = self.session.inner.lock();
        if !matches!(inner.state, State::TakesNoCode) {
            inner.state = State::Ended;
        }
        drop(inner);
        self.session.changed.notify_waiters();
    }
}

/// Whether a tracked sign-in for `account_id` still runs, of whomever.
pub(crate) fn is_running(dir_key: &Path, account_id: &str) -> bool {
    let entries = ENTRIES.lock();
    let logins = local_logins().0.lock();
    entries.iter().any(|(starter, session)| {
        let status = || {
            let key = (starter.dir_key.clone(), session.id.clone());
            logins.statuses.get(&key)
        };
        starter.dir_key == dir_key
            && session.account_id.as_deref() == Some(account_id)
            && !matches!(session.inner.lock().state, State::TakesNoCode)
            && status().is_some_and(|status| status.outcome == LocalLoginOutcome::Running)
    })
}

/// A sign-in that gave way to a newer one and is on its way out.
pub(crate) struct Outgoing(Arc<Session>);

impl Outgoing {
    /// Its process is stopped, its home removed and its receipt settled.
    pub(crate) async fn ended(&self) {
        self.0.ended().await;
    }
}

/// Waits until every tracked sign-in of the daemon at `dir_key` has ended, once its shutdown was signalled.
pub(crate) async fn drain(dir_key: &Path) {
    let running: Vec<_> = {
        let entries = ENTRIES.lock();
        let here = entries
            .iter()
            .filter(|(starter, _)| starter.dir_key == dir_key);
        here.filter(|(_, session)| {
            !matches!(
                session.inner.lock().state,
                State::Ended | State::TakesNoCode
            )
        })
        .map(|(_, session)| Arc::clone(session))
        .collect()
    };
    let ended = async {
        for session in running {
            session.ended().await;
        }
    };
    if tokio::time::timeout(DRAIN_LIMIT, ended).await.is_err() {
        tracing::warn!(
            code = "login_drain_timeout",
            "a sign-in did not end before the shutdown; its receipt may stay open"
        );
    }
}

/// Stops the tracked sign-in that `actor` started for `account_id`, unless it is already finishing.
pub(crate) fn replace(dir_key: &Path, actor: &Actor, account_id: &str) -> Option<Outgoing> {
    let entries = ENTRIES.lock();
    let mut same = entries.iter().filter_map(|(starter, session)| {
        (starter.dir_key == dir_key
            && starter.principal == actor.principal
            && starter.device == actor.device
            && session.account_id.as_deref() == Some(account_id))
        .then_some(session)
    });
    let stop = |session: &&Arc<Session>| {
        let mut inner = session.inner.lock();
        let waits = matches!(
            inner.state,
            State::Starting | State::AwaitingCode { .. } | State::AwaitingBrowser
        );
        if waits {
            inner.state = State::Replaced;
        }
        waits
    };
    let leaving = |session: &&Arc<Session>| matches!(session.inner.lock().state, State::Replaced);
    // One that is on its way out already only counts when no other one waits.
    let session = same.clone().find(stop).or_else(|| same.find(leaving))?;
    let session = Arc::clone(session);
    tracing::info!(session_id = %session.id, "a sign-in gives way to a newer one with its name");
    session.changed.notify_waiters();
    Some(Outgoing(session))
}

async fn read(from: &mut (impl AsyncRead + Unpin), chunk: &mut [u8]) -> usize {
    from.read(chunk).await.unwrap_or_else(|error| {
        tracing::warn!(kind = ?error.kind(), "the output of a sign-in is not readable");
        0
    })
}

/// Finds the first allowed sign-in link on `from`, opens it once via `open`, and drains stdout to EOF.
pub(crate) async fn open_printed_link(
    hosts: &'static [&'static str],
    mut from: impl AsyncRead + Unpin,
    open: impl FnOnce(&str) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    let mut chunk = Zeroizing::new(vec![0; READ_BYTES]);
    let mut search = LinkSearch::new(hosts);
    loop {
        match from.read(&mut chunk).await {
            Ok(0) => {
                tracing::warn!(
                    code = "login_link_missing",
                    "the sign-in ended without showing a link"
                );
                return Err(NO_SIGN_IN_LINK);
            }
            Ok(read) => match search.push(&chunk[..read]) {
                Searched::Nothing => {}
                Searched::Link(url) => {
                    let opened = open(&url);
                    drop(url);
                    drop(search);
                    opened?;
                    break;
                }
                Searched::Full => {
                    tracing::warn!(
                        code = "login_link_missing",
                        "the sign-in printed too much without a link"
                    );
                    return Err(NO_LINK);
                }
            },
            Err(error) => {
                tracing::warn!(kind = ?error.kind(), "the output of a sign-in is not readable");
                return Err(READ_FAILED);
            }
        }
    }
    loop {
        match from.read(&mut chunk).await {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(kind = ?error.kind(), "the output of a sign-in is not readable");
                return Err(READ_FAILED);
            }
        }
    }
}

/// What the owner who started a sign-in learns about it; with a `code`, hands that to the waiting CLI. No refusal quotes the code.
pub(crate) fn answer(
    dir_key: &Path,
    actor: &Actor,
    request_id: &str,
    code: Option<Zeroizing<String>>,
) -> Result<v1::ContinueAccountLoginResponse, Status> {
    use v1::AccountLoginState as Wire;

    let starter = Starter::new(dir_key, actor, request_id);
    let session = ENTRIES.lock().get(&starter).cloned();
    let session = session.ok_or_else(|| Status::not_found(NOT_YOURS))?;
    let mut inner = session.inner.lock();
    if !inner.takes_code {
        return Err(Status::not_found(NOT_YOURS));
    }
    let refused = Status::failed_precondition;
    let (now, link) = match (&inner.state, code) {
        (State::TakesNoCode | State::AwaitingBrowser, _) => {
            return Err(Status::not_found(NOT_YOURS));
        }
        (State::Starting, None) => (Wire::Starting, String::new()),
        (State::AwaitingCode { link, .. }, None) => (Wire::AwaitingCode, link.to_string()),
        (State::Finishing | State::Replaced, None) => (Wire::Finishing, String::new()),
        (State::Ended, None) => (Wire::Ended, String::new()),
        (State::Starting, Some(_)) => return Err(refused(TOO_EARLY)),
        (State::Finishing, Some(_)) => return Err(refused(CODE_USED)),
        (State::Replaced | State::Ended, Some(_)) => return Err(refused(ALREADY_ENDED)),
        (State::AwaitingCode { .. }, Some(text)) => {
            if let State::AwaitingCode { code, .. } =
                std::mem::replace(&mut inner.state, State::Finishing)
            {
                // Sized first: growing would leave a copy behind.
                let mut line = Zeroizing::new(Vec::with_capacity(text.len() + 1));
                line.extend_from_slice(text.as_bytes());
                line.push(b'\n');
                code.send(line).map_err(|_| refused(CODE_USED))?;
            }
            (Wire::Finishing, String::new())
        }
    };
    Ok(v1::ContinueAccountLoginResponse {
        state: Some(now as i32),
        sign_in_url: link,
    })
}

/// Blocking: exit 0 alone does not prove a sign-in, so what was written into `home` since `before` must be a login its provider can use.
pub(crate) fn check_saved(
    providers: &dyn AccountProviders,
    provider: &str,
    home: &Path,
    owner_uid: u32,
    before: &LoginSnapshot,
) -> Result<(), &'static str> {
    let unusable = match read_home_login(providers, provider, home, owner_uid) {
        Ok(Some(login)) => {
            let written = login.written_since(before);
            let checked = match written.is_empty() {
                true => Err("only the old login files"),
                false => providers.check_login(provider, &written),
            };
            match checked {
                Ok(()) => return Ok(()),
                Err(reason) => reason.to_owned(),
            }
        }
        Ok(None) => "no login file".to_owned(),
        Err(error) => error.to_string(),
    };
    tracing::warn!(code = "login_not_saved", provider, reason = %unusable, "a sign-in left no usable login");
    Err(NOTHING_SAVED)
}

#[cfg(all(test, unix))]
mod tests;
