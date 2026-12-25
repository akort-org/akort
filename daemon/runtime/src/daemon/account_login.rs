//! `ContinueAccountLogin`: a direct call beside the ledger, because its code must never be stored.

use tonic::Status;
use zeroize::{Zeroize, Zeroizing};

use super::{Actor, AkortDaemon};
use crate::authz::ActorKind;
use crate::bound::login_code;
use crate::routing::cliproxy::cache_dir_key;
use crate::v1;

/// Wipes the code on every way out, a refusal included.
struct Wiped(v1::ContinueAccountLoginRequest);

impl Drop for Wiped {
    fn drop(&mut self) {
        self.0.code.zeroize();
    }
}

impl AkortDaemon {
    /// Owner only, checked before anything of the request is looked at.
    pub async fn continue_account_login(
        &self,
        actor: &Actor,
        request: v1::ContinueAccountLoginRequest,
    ) -> Result<v1::ContinueAccountLoginResponse, Status> {
        let mut request = Wiped(request);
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
}
