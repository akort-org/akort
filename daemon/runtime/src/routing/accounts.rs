// SPDX-License-Identifier: AGPL-3.0-only
//! Named and local logins, beside the account pool of the routing crate.

pub(crate) use crate::bound::accounts::{
    add_account_source, admit_add_account_source, admit_remove_account_source,
    admit_update_account_source, local_login_settled, update_account_source, writer_read,
};
pub(crate) use akort_daemon_routing::routing::accounts::*;

pub(crate) mod identity {
    pub(crate) use crate::bound::accounts::admit_import;
    pub(crate) use akort_daemon_routing::routing::accounts::identity::*;
}
#[doc(hidden)]
pub mod login_receipt;
#[doc(hidden)]
pub mod named_login;
pub(crate) mod renewal;
pub(crate) use login_receipt::LOGIN_SESSION_KIND;
pub(crate) use named_login::{
    LoginAdmission, admit_enabling, admit_login, admit_named_login, ensure_login_offered,
};
pub(crate) use renewal::admit_renewal;
