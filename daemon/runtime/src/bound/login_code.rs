// SPDX-License-Identifier: AGPL-3.0-only
//! Sign-ins finished with a pasted code: the link their CLI prints, the one code it gets, and who may ask. Memory only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use akort_daemon_kernel::login_files::LoginStyle;
use akort_daemon_routing::routing::accounts::local_logins;
use akort_daemon_routing::routing::login_store::read_home_login;
use akort_daemon_routing::routing::provider_port::AccountProviders;
use akort_proto::v1;
use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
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
pub(crate) const NOTHING_SAVED: &str = "The sign-in finished but saved no login for this account.";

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

enum State {
    Starting,
    AwaitingCode {
        link: Zeroizing<String>,
        code: oneshot::Sender<Zeroizing<Vec<u8>>>,
    },
    Finishing,
    Ended,
    /// Its CLI hears back from the browser by itself.
    TakesNoCode,
}

struct Entry {
    session_id: String,
    state: Arc<Mutex<State>>,
}

static ENTRIES: LazyLock<Mutex<HashMap<Starter, Entry>>> = LazyLock::new(Default::default);

/// The running side of a sign-in; dropping it wipes the link and leaves only the fact that it ended.
pub(crate) struct LoginCode {
    session_id: String,
    state: Arc<Mutex<State>>,
}

impl LoginCode {
    /// For a session that was just claimed. An ended one is forgotten once `LocalLogins` no longer keeps its session.
    pub(crate) fn open(dir_key: &Path, actor: &Actor, request_id: &str, session_id: &str) -> Self {
        let state = Arc::new(Mutex::new(State::Starting));
        let entry = Entry {
            session_id: session_id.to_owned(),
            state: Arc::clone(&state),
        };
        let mut entries = ENTRIES.lock();
        let logins = local_logins().0.lock();
        entries.retain(|starter, entry| {
            let over = matches!(*entry.state.lock(), State::Ended | State::TakesNoCode);
            let session = (starter.dir_key.clone(), entry.session_id.clone());
            !over || logins.statuses.contains_key(&session)
        });
        entries.insert(Starter::new(dir_key, actor, request_id), entry);
        Self {
            session_id: session_id.to_owned(),
            state,
        }
    }

    /// The hosts the link may be on; `None` for a sign-in that takes no code, which then answers like an unknown one.
    pub(crate) fn link_hosts(&self, style: Option<LoginStyle>) -> Option<&'static [&'static str]> {
        match style {
            Some(LoginStyle::PasteCode { url_hosts }) => Some(url_hosts),
            Some(LoginStyle::OpensBrowser) | None => {
                *self.state.lock() = State::TakesNoCode;
                None
            }
        }
    }

    /// Offers the link the CLI prints on `from`, hands it the one code on `to` and closes that; nothing else it prints is kept.
    pub(crate) async fn talk(
        &self,
        hosts: &'static [&'static str],
        mut to: impl AsyncWrite + Unpin,
        mut from: impl AsyncRead + Unpin,
    ) -> Result<(), &'static str> {
        let session_id = &self.session_id;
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
        *self.state.lock() = State::AwaitingCode { link, code };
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

    /// The CLI is gone, so its link and an unsent code are of no more use.
    pub(crate) fn finish(&self) {
        let mut state = self.state.lock();
        if !matches!(*state, State::TakesNoCode) {
            *state = State::Finishing;
        }
    }
}

impl Drop for LoginCode {
    fn drop(&mut self) {
        let mut state = self.state.lock();
        if !matches!(*state, State::TakesNoCode) {
            *state = State::Ended;
        }
    }
}

async fn read(from: &mut (impl AsyncRead + Unpin), chunk: &mut [u8]) -> usize {
    from.read(chunk).await.unwrap_or_else(|error| {
        tracing::warn!(kind = ?error.kind(), "the output of a sign-in is not readable");
        0
    })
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
    let entry = ENTRIES.lock().get(&starter).map(|e| Arc::clone(&e.state));
    let entry = entry.ok_or_else(|| Status::not_found(NOT_YOURS))?;
    let mut state = entry.lock();
    let refused = Status::failed_precondition;
    let (now, link) = match (&*state, code) {
        (State::TakesNoCode, _) => return Err(Status::not_found(NOT_YOURS)),
        (State::Starting, None) => (Wire::Starting, String::new()),
        (State::AwaitingCode { link, .. }, None) => (Wire::AwaitingCode, link.to_string()),
        (State::Finishing, None) => (Wire::Finishing, String::new()),
        (State::Ended, None) => (Wire::Ended, String::new()),
        (State::Starting, Some(_)) => return Err(refused(TOO_EARLY)),
        (State::Finishing, Some(_)) => return Err(refused(CODE_USED)),
        (State::Ended, Some(_)) => return Err(refused(ALREADY_ENDED)),
        (State::AwaitingCode { .. }, Some(text)) => {
            if let State::AwaitingCode { code, .. } =
                std::mem::replace(&mut *state, State::Finishing)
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

/// Blocking: exit 0 alone does not prove a sign-in, so `home` must hold a login its provider can use.
pub(crate) fn check_saved(
    providers: &dyn AccountProviders,
    provider: &str,
    home: &Path,
    owner_uid: u32,
) -> Result<(), &'static str> {
    let unusable = match read_home_login(providers, provider, home, owner_uid) {
        Ok(Some(login)) => match providers.check_login(provider, login.files()) {
            Ok(()) => return Ok(()),
            Err(reason) => reason.to_owned(),
        },
        Ok(None) => "no login file".to_owned(),
        Err(error) => error.to_string(),
    };
    tracing::warn!(code = "login_not_saved", provider, reason = %unusable, "a sign-in left no usable login");
    Err(NOTHING_SAVED)
}

#[cfg(all(test, unix))]
mod tests;
