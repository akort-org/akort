//! `ContinueAccountLogin`: a direct call beside the ledger, because its code must never be stored.

use tonic::{Request, Response, Status};
use zeroize::{Zeroize, Zeroizing};

use akort_daemon_authz::authz::ActorKind;

use super::{Actor, AkortDaemon};
use crate::bound::login_code;
use crate::mesh::policy::Rpc;
use crate::routing::cliproxy::cache_dir_key;
use crate::server::AkortService;
use crate::v1;

/// Wipes the code on every way out, a refusal included.
struct Wiped(v1::ContinueAccountLoginRequest);

impl Drop for Wiped {
    fn drop(&mut self) {
        #[cfg(test)]
        WIPED.set(WIPED.get() + usize::from(self.0.code.is_some()));
        self.0.code.zeroize();
    }
}

#[cfg(test)]
thread_local! {
    /// The codes that a dropped request wiped on this thread.
    pub(super) static WIPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl AkortService {
    /// Takes hold of the code before the caller is known, so a refused caller's code is wiped too.
    pub(crate) async fn finish_account_login(
        &self,
        request: Request<v1::ContinueAccountLoginRequest>,
    ) -> Result<Response<v1::ContinueAccountLoginResponse>, Status> {
        let request = request.map(Wiped);
        let (actor, _) = self.authorize(&request, Rpc::ExistingCommand).await?;
        let answer = self.daemon.answer_login(&actor, request.into_inner());
        answer.map(Response::new)
    }
}

impl AkortDaemon {
    /// Owner only, checked before anything of the request is looked at.
    pub async fn continue_account_login(
        &self,
        actor: &Actor,
        request: v1::ContinueAccountLoginRequest,
    ) -> Result<v1::ContinueAccountLoginResponse, Status> {
        self.answer_login(actor, Wiped(request))
    }

    fn answer_login(
        &self,
        actor: &Actor,
        mut request: Wiped,
    ) -> Result<v1::ContinueAccountLoginResponse, Status> {
        if actor.kind != ActorKind::Owner {
            return Err(Status::permission_denied(
                "ContinueAccountLogin is restricted to the owner",
            ));
        }
        let environment = request.0.target.as_ref().map(|t| t.environment_id.as_str());
        if environment.is_some_and(|id| !id.is_empty() && id != self.environment_id()) {
            return Err(Status::not_found("environment is not served by this host"));
        }
        akort_proto::validate_continue_account_login(&request.0)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        let code = request.0.code.take().map(Zeroizing::new);
        let dir_key = cache_dir_key(self.state_dir());
        login_code::answer(&dir_key, actor, &request.0.client_request_id, code)
    }

    /// Between `signal_shutdown` and `shutdown`: lets the pasted-code sign-ins that the signal stopped settle their receipts.
    pub async fn drain_pasted_logins(&self) {
        login_code::drain(&cache_dir_key(self.state_dir())).await;
    }
}
