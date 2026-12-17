//! Browser Native Messaging bridge stubs; filled by `w4e-browser-host`.

use akort_proto::v1;
use rusqlite::Connection;
use tonic::Status;

use crate::daemon::{Actor, AkortDaemon};
use crate::error::{DaemonError, unsupported};
use crate::storage::{Decision, Tx};

/// Browser RPCs intentionally left unimplemented until `w4e-browser-host` lands.
pub const PENDING_RPCS: &[&str] = &[
    "BindTab",
    "UnbindTab",
    "ListTabBindings",
    "InvokeBrowserTool",
];

pub(crate) struct AdmittedBrowserOp;

pub(crate) async fn admit_bind_tab(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::BindTabRequest,
) -> AdmittedBrowserOp {
    AdmittedBrowserOp
}

pub(crate) fn bind_tab(
    _tx: &mut Tx,
    _request: &v1::BindTabRequest,
    _admitted: AdmittedBrowserOp,
) -> Decision {
    Err(unsupported())
}

pub(crate) async fn admit_unbind_tab(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::UnbindTabRequest,
) -> AdmittedBrowserOp {
    AdmittedBrowserOp
}

pub(crate) fn unbind_tab(
    _tx: &mut Tx,
    _request: &v1::UnbindTabRequest,
    _admitted: AdmittedBrowserOp,
) -> Decision {
    Err(unsupported())
}

pub fn list_tab_bindings(
    _sql: &Connection,
    _actor: &Actor,
    _request: &v1::ListTabBindingsRequest,
) -> Result<v1::ListTabBindingsResponse, DaemonError> {
    Err(DaemonError::Unsupported("ListTabBindings".into()))
}

pub async fn invoke_browser_tool(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: v1::BrowserToolRequest,
) -> Result<v1::BrowserToolResponse, Status> {
    Err(Status::unimplemented("InvokeBrowserTool"))
}
