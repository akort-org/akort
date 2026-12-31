// SPDX-License-Identifier: AGPL-3.0-only
//! Designs attached to a message: who may preview one, and the bytes behind it.

use akort_daemon_authz::authz::{
    ActorKind, ReadScope, UnknownBridge, canonical_agent_mission, canonical_thread_agent,
};
use akort_daemon_kernel::transcript::{ImportScope, Transcripts, is_imported_thread};
use akort_daemon_workspace::artifacts::MAX_ARTIFACT_ID_BYTES;
use akort_proto::v1::{self, DesignAttachmentSource, RenderDesignPreviewRequest};
use akort_proto::{DesignFileKind, MAX_RAW_DESIGN_BYTES, design_file_kind, validate_sha256};
use tokio_stream::StreamExt as _;
use tonic::{Code, Status};

use super::scope::PreviewScope;
use super::source::{MAX_INLINE_BYTES, RequestSource};
use crate::daemon::{Actor, AkortDaemon};

/// A design read from a message; `file` is its fixed name in the bundle.
pub(super) struct AttachedDesign {
    pub(super) key: (String, String, String),
    pub(super) file: &'static str,
    pub(super) bytes: Vec<u8>,
}

/// The row would name the agent, and that means its whole mission; agents read the file itself.
pub(super) fn refuse_agents(
    actor: &Actor,
    request: &RenderDesignPreviewRequest,
) -> Result<(), Status> {
    let is_attachment = matches!(request.source, Some(RequestSource::Attachment(_)));
    if is_attachment && !matches!(actor.kind, ActorKind::Owner | ActorKind::Device) {
        return Err(Status::permission_denied(
            "only the owner previews a design attached to a message",
        ));
    }
    Ok(())
}

/// The design and its file name, which comes from the message and never from the request.
pub(super) async fn load(
    daemon: &AkortDaemon,
    actor: &Actor,
    scope: &PreviewScope,
    source: &DesignAttachmentSource,
) -> Result<(AttachedDesign, String), Status> {
    for id in [&source.item_id, &source.artifact_id] {
        if id.is_empty() || id.len() > MAX_ARTIFACT_ID_BYTES || id.chars().any(char::is_control) {
            return Err(Status::invalid_argument(
                "attachment ids must be 1..=256 non-control bytes",
            ));
        }
    }
    validate_sha256("attachment.sha256", &source.sha256)
        .map_err(|error| Status::invalid_argument(error.to_string()))?;

    let (item, mission_id) = message(daemon, actor, &source.item_id).await?;
    let attachment = item
        .attachments
        .into_iter()
        .find(|listed| listed.id == source.artifact_id && listed.sha256 == source.sha256)
        .ok_or_else(|| Status::not_found("the message has no such attachment"))?;
    if mission_id != scope.mission_id {
        return Err(Status::permission_denied(
            "target.mission_id is not the mission of the message",
        ));
    }

    let name = attachment.name;
    let (file, max) = match design_file_kind(&name) {
        Some(DesignFileKind::Akd) => ("attachment.akd", MAX_INLINE_BYTES),
        Some(DesignFileKind::Akdesign) => ("attachment.akdesign", MAX_INLINE_BYTES),
        Some(DesignFileKind::Fig) => ("attachment.fig", MAX_RAW_DESIGN_BYTES),
        None => {
            return Err(Status::invalid_argument(format!(
                "{name:?} is not a named .akd, .akdesign or .fig file"
            )));
        }
    };
    let too_large = || Status::invalid_argument(format!("{name:?} is larger than {max} bytes"));
    if attachment.byte_size > max as u64 {
        return Err(too_large());
    }
    let request = v1::FetchArtifactRequest {
        target: Some(v1::Target {
            environment_id: daemon.environment_id().to_owned(),
            mission_id,
            ..Default::default()
        }),
        artifact_id: source.artifact_id.clone(),
        expected_sha256: source.sha256.clone(),
        ..Default::default()
    };
    let mut chunks = crate::bound::artifacts::fetch_artifact(daemon, actor, &request).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = chunks.next().await {
        bytes.extend_from_slice(&chunk?.data);
        if bytes.len() > max {
            return Err(too_large());
        }
    }
    let design = AttachedDesign {
        key: (
            source.item_id.clone(),
            source.artifact_id.clone(),
            source.sha256.clone(),
        ),
        file,
        bytes,
    };
    Ok((design, name))
}

/// The message and the mission of its thread; a missing and a refused message look the same.
async fn message(
    daemon: &AkortDaemon,
    actor: &Actor,
    item_id: &str,
) -> Result<(v1::TranscriptItem, Option<String>), Status> {
    let missing = || Status::not_found("message not found");
    let id = item_id.to_owned();
    let thread_id = daemon
        .query_ledger(move |sql| Ok(Transcripts::new(sql).get(&id)?.map(|item| item.thread_id)))
        .await?
        .ok_or_else(missing)?;
    let scope = ReadScope::Thread {
        thread_id: Some(thread_id.clone()),
    };
    let id = item_id.to_owned();
    let read = daemon.read_pinned(
        actor,
        scope,
        UnknownBridge::Denied,
        {
            let thread_id = thread_id.clone();
            move |state, _, _| {
                let agent = canonical_thread_agent(state, &thread_id);
                let mission = agent.and_then(|agent| canonical_agent_mission(state, agent));
                Ok(mission.map(str::to_owned))
            }
        },
        move |mission, sql| {
            let transcripts = Transcripts::new(sql);
            let mission = if is_imported_thread(&thread_id) {
                match transcripts.import_scope(&thread_id)? {
                    ImportScope::Verified(scope) => scope.mission_id,
                    ImportScope::Empty | ImportScope::Hidden => None,
                }
            } else {
                mission
            };
            let item = transcripts.get(&id)?;
            Ok(item
                .filter(|item| item.thread_id == thread_id)
                .map(|item| (item, mission)))
        },
    );
    match read.await {
        Ok(found) => found.ok_or_else(missing),
        Err(refused) if refused.code() == Code::PermissionDenied => Err(missing()),
        Err(error) => Err(error),
    }
}
