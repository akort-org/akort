// SPDX-License-Identifier: AGPL-3.0-only
//! `ContinueAccountLogin` as the daemon answers it: a direct call that leaves no receipt.

use super::{R, Shared, serves};
use crate::{ClientError, v1};

impl Shared {
    pub(crate) fn continue_account_login(
        &self,
        request: v1::ContinueAccountLoginRequest,
    ) -> R<v1::ContinueAccountLoginResponse> {
        self.require_owner("ContinueAccountLogin")?;
        serves(&self.world.lock(), request.target.as_ref())?;
        akort_proto::validate_continue_account_login(&request)?;
        Err(ClientError::IncompatibleProtocol(
            akort_proto::CONTINUE_ACCOUNT_LOGIN_UNSUPPORTED.into(),
        ))
    }
}
