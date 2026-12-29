//! The signed bytes of a forwarded command, for every crate that signs one in a test.

use super::*;

pub fn signed_message(
    envelope: &v1::ForwardedCommandEnvelope,
) -> Result<canon::CanonicalMessage, Status> {
    super::signed_message(envelope)
}
