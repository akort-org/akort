//! `ContinueAccountLogin`: a direct call beside the ledger, because its code must never be stored.

use tonic::Status;

use super::{Actor, AkortDaemon};
use crate::authz::ActorKind;
use crate::v1;

impl AkortDaemon {
    /// Owner only, checked before anything of the request is looked at.
    pub async fn continue_account_login(
        &self,
        actor: &Actor,
        request: v1::ContinueAccountLoginRequest,
    ) -> Result<v1::ContinueAccountLoginResponse, Status> {
        if actor.kind != ActorKind::Owner {
            return Err(Status::permission_denied(
                "ContinueAccountLogin is restricted to the owner",
            ));
        }
        let environment = request.target.as_ref().map(|t| t.environment_id.as_str());
        if environment.is_some_and(|id| !id.is_empty() && id != self.environment_id()) {
            return Err(Status::not_found("environment is not served by this host"));
        }
        akort_proto::validate_continue_account_login(&request)
            .map_err(|error| Status::invalid_argument(error.to_string()))?;
        Err(Status::unimplemented(
            akort_proto::CONTINUE_ACCOUNT_LOGIN_UNSUPPORTED,
        ))
    }
}
