//! Why a host refused a call, as metadata of the error status; the message is only for people.

/// Metadata key of the reason; a refusal without it has no reason a client may act on.
pub const REFUSAL_METADATA_KEY: &str = "x-akort-refusal";

/// The read is for the owner of the host, and the caller is a paired device.
pub const REFUSAL_OWNER_ONLY: &str = "owner-only";
