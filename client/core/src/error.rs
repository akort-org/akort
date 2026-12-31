use akort_mesh::canon;
use akort_mesh::pake::PakeError;
use akort_proto::{ConversionError, REFUSAL_METADATA_KEY, REFUSAL_OWNER_ONLY};

#[cfg(test)]
mod tests;

/// Transport, authorization, protocol, page-cut and storage failures; rejections and provider errors stay in generated messages.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ClientError {
    #[error("transport: {0}")]
    Transport(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    /// The host keeps this read for its owner and will not serve it to a paired device.
    #[error("owner only: {0}")]
    OwnerOnly(String),
    #[error("incompatible protocol: {0}")]
    IncompatibleProtocol(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("invalid page cut: {0}")]
    InvalidPageCut(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("device storage: {0}")]
    DeviceStorage(String),
    #[error("stream closed")]
    Closed,
    /// The host presented a TLS key no signed rotation record covers; the user must re-pair.
    #[error("host TLS key changed without a signed rotation; re-pair required")]
    SpkiPinMismatch,
    #[error("pairing failed: {0}")]
    Pairing(PairingFailure),
}

/// Why a pairing attempt failed; the origin's uniform codes never reveal whether an offer exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PairingFailure {
    /// Confirmation failed: wrong code or a substituted origin. The offer is burned.
    #[error("wrong code or untrusted host")]
    WrongCode,
    #[error("offer expired")]
    Expired,
    #[error("pairing locked out after repeated failures")]
    LockedOut,
    #[error("no such offer")]
    NotFound,
    #[error("invalid pairing request")]
    Invalid,
}

impl ClientError {
    /// True when the outcome of a sent command is unknown and must be reconciled by receipt.
    pub fn is_transport(&self) -> bool {
        matches!(self, Self::Transport(_) | Self::Closed)
    }

    /// True when the same host will answer the same request with this error again, so retrying is useless.
    pub fn is_permanent(&self) -> bool {
        match self {
            // The link failed, not the request.
            Self::Transport(_) | Self::Closed => false,
            // A grant can arrive while the session is open.
            Self::Unauthorized(_) => false,
            // A paired device never becomes the owner.
            Self::OwnerOnly(_) => true,
            // The host does not serve this call.
            Self::IncompatibleProtocol(_) => true,
            // The request or its answer breaks a rule of the protocol, and a repeat is the same request.
            Self::InvalidArgument(_) => true,
            // A repeat starts from a fresh cut.
            Self::InvalidPageCut(_) => false,
            // Another device or agent can still create the entity.
            Self::NotFound(_) => false,
            // The state it conflicts with moves on.
            Self::Conflict(_) => false,
            // The device's own disk, not an answer of the host.
            Self::DeviceStorage(_) => false,
            // The host keeps this key until the user pairs again.
            Self::SpkiPinMismatch => true,
            // The pairing offer is spent or refused; only a new offer can succeed.
            Self::Pairing(_) => true,
        }
    }
}

impl From<tonic::Status> for ClientError {
    fn from(status: tonic::Status) -> Self {
        use tonic::Code;
        let message = status.message().to_owned();
        let refusal = status.metadata().get(REFUSAL_METADATA_KEY);
        let is_owner_only = refusal.is_some_and(|value| value == REFUSAL_OWNER_ONLY);
        match status.code() {
            Code::PermissionDenied if is_owner_only => Self::OwnerOnly(message),
            Code::Unauthenticated | Code::PermissionDenied => Self::Unauthorized(message),
            Code::Unimplemented => Self::IncompatibleProtocol(message),
            Code::InvalidArgument | Code::OutOfRange => Self::InvalidArgument(message),
            Code::FailedPrecondition => Self::InvalidPageCut(message),
            Code::NotFound => Self::NotFound(message),
            Code::AlreadyExists | Code::Aborted => Self::Conflict(message),
            Code::Ok
            | Code::Cancelled
            | Code::Unknown
            | Code::DeadlineExceeded
            | Code::ResourceExhausted
            | Code::Internal
            | Code::Unavailable
            | Code::DataLoss => Self::Transport(format!("{:?}: {message}", status.code())),
        }
    }
}

impl From<ConversionError> for ClientError {
    fn from(error: ConversionError) -> Self {
        Self::InvalidArgument(error.to_string())
    }
}

impl From<PakeError> for ClientError {
    fn from(error: PakeError) -> Self {
        match error {
            PakeError::ConfirmationMismatch => Self::Pairing(PairingFailure::WrongCode),
            PakeError::Aead | PakeError::IdentityElement => Self::Unauthorized(error.to_string()),
            PakeError::Rng => Self::Transport(error.to_string()),
            _ => Self::InvalidArgument(error.to_string()),
        }
    }
}

impl From<canon::CanonError> for ClientError {
    fn from(error: canon::CanonError) -> Self {
        match error {
            canon::CanonError::InvalidSignature
            | canon::CanonError::InvalidPublicKey
            | canon::CanonError::SignerMismatch
            | canon::CanonError::Expired => Self::Unauthorized(error.to_string()),
            _ => Self::InvalidArgument(error.to_string()),
        }
    }
}
