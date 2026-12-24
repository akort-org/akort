//! Bundles of the lanes crate, plus the RPC side that needs a daemon.

pub use crate::mesh::bundle_rpc::{
    collect_staged_attempts, negotiate_bundle_refs, stream_git_bundle,
};
pub(crate) use akort_daemon_lanes::mesh::bundle::*;
pub use akort_daemon_lanes::mesh::bundle::{
    BundleClaims, BundlePlan, BundleReceiver, CHUNK_BYTES, EditFence, GC_BATCH, GcPass,
    MAX_CANDIDATE_TIPS, Received, Staged, WipBundle, WipCapture, WipLimits, WipRequest,
    answer_negotiation, capture_wip, check_claims, check_digest, chunks, create_bundle,
    dispatch_in_ref, file_sha256, sign_manifest, stage_present_tip, verify_manifest,
};
