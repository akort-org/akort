//! `mark_code_ready` and `reconcile_upstream`, and the off-lock tip read they share with `mark_done`.
#![allow(dead_code)]

use akort_proto::v1;
use tonic::Status;

use super::{Locator, NeedsReconcile, ReconcileReason, RepoBinding};
use crate::authz::CommandAction;
use crate::daemon::{Actor, AkortDaemon, Command, CommandIdentity, meta_identity};
use crate::error::unsupported;
use crate::storage::{Decision, Tx};

#[derive(Clone, PartialEq, prost::Message)]
pub struct MarkCodeReadyRequest {
    #[prost(message, optional, tag = "1")]
    pub meta: Option<v1::CommandMeta>,
    #[prost(string, tag = "2")]
    pub head_sha: String,
    #[prost(string, optional, tag = "3")]
    pub branch: Option<String>,
}

#[derive(Clone, PartialEq, prost::Message)]
pub struct ReconcileUpstreamRequest {
    #[prost(message, optional, tag = "1")]
    pub meta: Option<v1::CommandMeta>,
}

impl Command for MarkCodeReadyRequest {
    const METHOD: &'static str = "MarkCodeReadyRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        meta_identity(self.meta.as_ref(), env)
    }

    fn decide(_tx: &mut Tx, _request: &Self) -> Decision {
        Err(unsupported())
    }

    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::LaneComplete
    }
}

impl Command for ReconcileUpstreamRequest {
    const METHOD: &'static str = "ReconcileUpstreamRequest";

    fn identity(&self, env: &str) -> Result<CommandIdentity, Status> {
        meta_identity(self.meta.as_ref(), env)
    }

    fn decide(_tx: &mut Tx, _request: &Self) -> Decision {
        Err(unsupported())
    }

    fn auth_action(&self, _identity: &CommandIdentity) -> CommandAction {
        CommandAction::LaneComplete
    }
}

/// The lane's branch tip read off-lock, with the binding and locator it was read through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TipAdmission {
    NotNeeded,
    Tip {
        repo: RepoBinding,
        locator: Locator,
        tip: String,
    },
    Unresolved(NeedsReconcile),
}

/// Shared by `mark_done` and `reconcile_upstream`.
pub(crate) async fn read_tip(_daemon: &AkortDaemon, _node_id: &str) -> TipAdmission {
    TipAdmission::Unresolved(NeedsReconcile {
        reason: ReconcileReason::WorktreeUnresolved,
        detail: "the tip read is not implemented".to_owned(),
        paths: Vec::new(),
        paths_total: 0,
        bumped_contracts: Vec::new(),
    })
}

pub(crate) async fn admit_mark_done(
    _daemon: &AkortDaemon,
    _actor: &Actor,
    _request: &v1::MarkDoneRequest,
) -> TipAdmission {
    TipAdmission::NotNeeded
}
