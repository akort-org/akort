//! Turns the artifact refs of a Send into the attachments its message carries.

use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::error::{Rejection, invalid, issue, not_found};
use crate::storage::Tx;

const MAX_ID_BYTES: usize = 256;
/// Matches the filename cap uploads enforce.
const MAX_NAME_BYTES: usize = 512;

fn require(ok: bool) -> Result<(), Rejection> {
    if ok { Ok(()) } else { Err(invalid()) }
}

fn bounded_text(value: &str, max: usize) -> bool {
    value.len() <= max && !value.chars().any(char::is_control)
}

fn bounded_id(value: &str) -> bool {
    !value.is_empty() && bounded_text(value, MAX_ID_BYTES)
}

/// Count and duplicate limits are `validate_send_request`'s, which every Send has passed by now.
pub(super) fn resolve_attachments(
    tx: &Tx,
    refs: &[v1::Ref],
) -> Result<Vec<v1::Attachment>, Rejection> {
    let attachments = refs
        .iter()
        .map(|reference| resolve_attachment(tx, reference))
        .collect::<Result<Vec<_>, _>>()?;
    akort_proto::validate_attachments(&attachments).map_err(|_| invalid())?;
    Ok(attachments)
}

/// The `Attachment` for one artifact ref, refused unless the stored artifact carries a verifiable digest.
fn resolve_attachment(tx: &Tx, reference: &v1::Ref) -> Result<v1::Attachment, Rejection> {
    require(
        reference.kind == "artifacts"
            && bounded_id(&reference.id)
            && (reference.environment_id.is_empty() || reference.environment_id == tx.env),
    )?;
    let artifact = tx.get::<v1::Artifact>(&reference.id);
    // Agents get one answer for missing and unreadable so the attach path is no existence oracle.
    if tx.device == crate::authz::agent_device_id(tx.actor) {
        let readable = crate::authz::canonical_agent_mission(tx.state(), tx.actor)
            .zip(artifact)
            .is_some_and(|(mission_id, artifact)| {
                crate::authz::artifact_readable_by_mission(
                    tx.state(),
                    Some(tx.transcripts()),
                    mission_id,
                    tx.actor,
                    artifact,
                )
            });
        if !readable {
            return Err(issue(IssueCode::PermissionDenied));
        }
    }
    let artifact = artifact.ok_or_else(not_found)?;
    let sha256 = artifact
        .digest
        .strip_prefix("sha256:")
        .unwrap_or(&artifact.digest);
    akort_proto::validate_sha256("artifact.digest", sha256).map_err(|_| invalid())?;
    require(
        bounded_id(&artifact.media_type) && bounded_text(&artifact.source_revision, MAX_NAME_BYTES),
    )?;
    Ok(v1::Attachment {
        id: reference.id.clone(),
        media_type: artifact.media_type.clone(),
        byte_size: artifact.size_bytes,
        sha256: sha256.to_owned(),
        name: artifact.source_revision.clone(),
        artifact: Some(tx.make_ref(
            "artifacts",
            &reference.id,
            artifact.r#ref.as_ref().map_or(1, |r| r.revision.max(1)),
        )),
        ..Default::default()
    })
}
