//! One composer message as a host command whose client request ID is chosen before anything is sent.

use akort_client::{AkortStore, ClientError, Command, SendOptions};

use super::super::{StagedHandoff, to_proto_context_policy};
use crate::v1;

pub(crate) enum Delivery {
    Send(SendOptions),
    /// Acts on exactly `turn_id`: the host refuses it once that turn is over.
    OnTurn {
        turn_id: String,
        method: v1::SteerMethod,
    },
    ClearContext,
}

impl Delivery {
    /// The host sends at once when the agent is free and queues otherwise.
    pub(super) fn send_or_queue() -> Self {
        Self::Send(SendOptions {
            delivery_mode: Some(v1::SendDeliveryMode::Auto),
            ..Default::default()
        })
    }
}

pub(crate) struct MessageRequest {
    pub(super) id: String,
    pub(super) thread_id: String,
    pub(super) body: String,
    pub(super) delivery: Delivery,
}

fn thread_target(store: &AkortStore, thread_id: &str) -> v1::Target {
    let snapshot = store.snapshot();
    let entity_id = snapshot
        .agent_by_thread(thread_id)
        .and_then(|agent| agent.r#ref.as_ref())
        .map(|agent_ref| agent_ref.id.clone());
    v1::Target {
        environment_id: store.scope().environment_id.clone(),
        mission_id: entity_id
            .as_deref()
            .and_then(|id| snapshot.agent_mission(id)),
        thread_id: Some(thread_id.to_owned()),
        entity_id,
        ..Default::default()
    }
}

pub(super) fn meta(store: &AkortStore, id: &str, target: v1::Target) -> v1::CommandMeta {
    v1::CommandMeta {
        client_request_id: id.to_owned(),
        target: Some(target),
        expected_revision: 0,
        device_id: store.scope().device_id.clone(),
    }
}

impl MessageRequest {
    fn command(&self, meta: v1::CommandMeta, message: v1::Ref) -> Result<Command, ClientError> {
        match &self.delivery {
            Delivery::Send(options) if options.attachment_refs.is_empty() => {
                Command::send_with_options(
                    Some(meta),
                    message,
                    options.citations.clone(),
                    options.delivery_mode,
                    options.fresh_context,
                )
            }
            Delivery::Send(options) => Command::send_with_attachments_and_options(
                Some(meta),
                message,
                options.attachment_refs.clone(),
                options.citations.clone(),
                options.delivery_mode,
                options.fresh_context,
            ),
            Delivery::OnTurn { turn_id, method } => Ok(Command::Steer(v1::SteerRequest {
                meta: Some(meta),
                turn_id: turn_id.clone(),
                method: Some(*method as i32),
                message_ref: Some(message),
                promote_item_id: None,
            })),
            Delivery::ClearContext => Command::clear_context(Some(meta)),
        }
    }

    /// Checks the message, seals its body and names it in a command; the message itself is not sent.
    pub(super) async fn prepare(&self, store: &AkortStore) -> Result<Command, ClientError> {
        if self.thread_id.trim().is_empty() {
            return Err(ClientError::InvalidArgument("thread_id is required".into()));
        }
        let target = thread_target(store, &self.thread_id);
        let placeholder = v1::Ref {
            kind: "staged".into(),
            id: "pending".into(),
            ..Default::default()
        };
        let checked = self.command(meta(store, &self.id, target.clone()), placeholder)?;
        if matches!(self.delivery, Delivery::ClearContext) {
            return Ok(checked);
        }
        let stage_target = if target.mission_id.is_some() && target.entity_id.is_some() {
            target.clone()
        } else {
            v1::Target {
                environment_id: target.environment_id.clone(),
                ..Default::default()
            }
        };
        let purpose = v1::StagePurpose::MessageBody;
        let body = self.body.clone().into_bytes();
        let message = store.stage_for(purpose, stage_target, body).await?;
        self.command(meta(store, &self.id, target), message)
    }
}

/// The staged route change a message applies first.
pub(super) struct RouteSwitch {
    pub(super) id: String,
    pub(super) agent_id: String,
    pub(super) handoff: StagedHandoff,
}

impl RouteSwitch {
    pub(super) fn command(&self, store: &AkortStore) -> Command {
        let snapshot = store.snapshot();
        let target = v1::Target {
            environment_id: store.scope().environment_id.clone(),
            thread_id: snapshot
                .agents
                .get(&self.agent_id)
                .map(|agent| agent.thread_id.clone()),
            entity_id: Some(self.agent_id.clone()),
            ..Default::default()
        };
        let account = &self.handoff.account_key;
        Command::SetAgentRoute(v1::SetAgentRouteRequest {
            meta: Some(meta(store, &self.id, target)),
            agent_id: self.agent_id.clone(),
            target_route: Some(self.handoff.target_route.clone()),
            context_policy: Some(to_proto_context_policy(self.handoff.context_mode) as i32),
            apply_timing: Some(v1::RouteApplyTiming::Immediate as i32),
            expected_generation: snapshot
                .pins
                .get(&self.agent_id)
                .map_or(0, |pin| pin.generation),
            target_account_key: (!account.is_empty()).then(|| account.clone()),
        })
    }
}
