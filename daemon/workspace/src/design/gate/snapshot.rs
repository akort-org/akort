// SPDX-License-Identifier: AGPL-3.0-only
//! `Artifact` rows backing `design_artifacts` refs.

use akort_proto::v1;

use crate::error::{Rejection, revision_conflict};
use crate::storage::Tx;

/// Backs the returned `design_artifacts` ref with an `Artifact` row over the blob admission snapshotted.
pub(super) fn register_design_snapshot(
    tx: &mut Tx,
    mission_id: &str,
    node_id: &str,
    rev: u64,
    digest: &str,
    size_bytes: u64,
) {
    let artifact_id = format!("{node_id}@{rev}");
    tx.put(v1::Artifact {
        r#ref: Some(tx.make_ref("artifacts", &artifact_id, rev)),
        source_revision: format!("design:{artifact_id}"),
        digest: format!("sha256:{digest}"),
        media_type: DESIGN_MEDIA_TYPE.to_owned(),
        size_bytes,
        author_id: design_snapshot_author(mission_id),
    });
}

/// `mission:` resolves unambiguously in authz; a bare node id could collide with an agent id, `owner` or `host`.
fn design_snapshot_author(mission_id: &str) -> String {
    format!("mission:{mission_id}")
}

/// Re-registers `source_rev`'s snapshot under `next_rev`; attachments that predate snapshots have no row to carry.
pub(super) fn carry_design_snapshot(
    tx: &mut Tx,
    mission_id: &str,
    node_id: &str,
    source_rev: u64,
    next_rev: u64,
    digest: &str,
) -> Result<(), Rejection> {
    let Some(source) = tx
        .get::<v1::Artifact>(&format!("{node_id}@{source_rev}"))
        .map(|artifact| {
            (
                artifact.digest.clone(),
                artifact.size_bytes,
                artifact.author_id.clone(),
            )
        })
    else {
        return Ok(());
    };
    if source.0 != format!("sha256:{digest}") || source.2 != design_snapshot_author(mission_id) {
        return Err(revision_conflict(source_rev));
    }
    register_design_snapshot(tx, mission_id, node_id, next_rev, digest, source.1);
    Ok(())
}

const DESIGN_MEDIA_TYPE: &str = "application/vnd.akort.design-bundle";
