//! Cross-mission reads of the authz crate, plus the pinned transcript reads.

pub use crate::bound::transcripts::{
    read_transcript, read_transcript_page, read_transcript_page_for_window,
};
#[cfg(test)]
pub(crate) use akort_daemon_authz::authz::cross_read::*;
pub use akort_daemon_authz::authz::cross_read::{
    BoundedTranscriptPage, MAX_AGENT_BEARER_LEN, MIN_TRANSCRIPT_READ_TOKENS, TranscriptTarget,
    authorize_cross_mission_read, create_thread_read_grant, list_thread_read_grants,
    revoke_thread_read_grant, validate_transcript_bounds,
};
