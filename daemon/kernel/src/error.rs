use akort_proto::v1;
use akort_proto::v1::IssueCode;

#[derive(Debug, thiserror::Error)]
pub enum DaemonError {
    #[error("sqlite: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("decode: {0}")]
    Decode(#[from] prost::DecodeError),
    #[error("json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("transport: {0}")]
    Transport(#[from] tonic::transport::Error),
    #[error("migration {version} checksum mismatch: recorded {recorded}, shipped {shipped}")]
    MigrationChecksum {
        version: i64,
        recorded: String,
        shipped: String,
    },
    #[error("state directory belongs to environment {found}, not {expected}")]
    IdentityMismatch { expected: String, found: String },
    #[error(
        "refusing plaintext listener on non-loopback {0}; use loopback or set allow_insecure_plaintext_remote"
    )]
    InsecureListener(std::net::SocketAddr),
    #[error("writer thread stopped")]
    WriterStopped,
    #[error("writer thread panicked")]
    WriterPanicked,
    #[error("the store's read connections are closed")]
    ReadersStopped,
    #[error("mesh handshake failed: {0}")]
    MeshHandshake(String),
    #[error("presented TLS SPKI is not covered by a pinned rotation record; re-pair required")]
    SpkiPinMismatch,
    #[error("bundle quarantine rejected: {0}")]
    QuarantineRejected(String),
    #[error("containment unavailable: {0}")]
    Containment(String),
    #[error("secret vault unavailable: {0}")]
    VaultUnavailable(String),
    #[error("{0}")]
    Invalid(String),
    /// A stored row that contradicts its own table; never the caller's fault.
    #[error("corrupt ledger row: {0}")]
    Corrupt(String),
    /// A typed rejection from a read or maintenance path; maps to `issue_status`.
    #[error("rejected: {0:?}")]
    Rejected(Rejection),
    #[error("not implemented yet: {0}")]
    Unsupported(String),
    #[error("{}", crate::mesh::PEER_DAEMONS_HELD_BACK)]
    PeerDaemonsHeldBack,
}

impl From<Rejection> for DaemonError {
    fn from(rejection: Rejection) -> Self {
        Self::Rejected(rejection)
    }
}

impl From<DaemonError> for tonic::Status {
    fn from(error: DaemonError) -> Self {
        match error {
            DaemonError::Invalid(message) => tonic::Status::invalid_argument(message),
            DaemonError::Rejected(rejection) => issue_status(rejection),
            DaemonError::Unsupported(message) => tonic::Status::unimplemented(message),
            DaemonError::MeshHandshake(_) | DaemonError::SpkiPinMismatch => {
                tonic::Status::unauthenticated(error.to_string())
            }
            DaemonError::QuarantineRejected(_)
            | DaemonError::Containment(_)
            | DaemonError::PeerDaemonsHeldBack => {
                tonic::Status::failed_precondition(error.to_string())
            }
            // The job may have committed before its reply was lost.
            DaemonError::WriterStopped => {
                tonic::Status::unavailable("the outcome is unknown; retry with the same request id")
            }
            DaemonError::VaultUnavailable(_) | DaemonError::WriterPanicked => {
                tonic::Status::unavailable(error.to_string())
            }
            other => tonic::Status::internal(other.to_string()),
        }
    }
}

/// A `guardrail_events.kind` value (the `guardrail_events_kind` CHECK).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardrailKind {
    FileLockConflictPrevented,
    ExclusiveResourceQueued,
    StaleShaBlocked,
    UntriagedFindingBlocked,
    ExecutedModelMismatch,
}

impl GuardrailKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::FileLockConflictPrevented => "file_lock_conflict_prevented",
            Self::ExclusiveResourceQueued => "exclusive_resource_queued",
            Self::StaleShaBlocked => "stale_sha_blocked",
            Self::UntriagedFindingBlocked => "untriaged_finding_blocked",
            Self::ExecutedModelMismatch => "executed_model_mismatch",
        }
    }
}

/// A guardrail that fired; on a rejection it is recorded after rollback via `telemetry::record_rejected_guardrail`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GuardrailEvent {
    pub kind: GuardrailKind,
    pub mission_id: String,
    pub plan_node_id: Option<String>,
    pub detail: Option<String>,
}

/// Why an unpinned thread cannot start a turn; the UI shows it verbatim.
pub const NO_ROUTE_REASON: &str = "No connected account can run this thread. Connect an account in Settings or pick a model, then send again.";
/// The same refusal when an account exists but admits no new launch right now.
pub const ROUTES_BUSY_REASON: &str =
    "Every connected account is busy or rate limited. Try again shortly.";
/// The same refusal when an account exists but its private home folder is not the one Akort made for it.
pub const ACCOUNT_HOME_REASON: &str = "A connected account's home folder is missing or was changed, so Akort will not run it. Remove that account in Settings and connect it again, then send again.";

/// A typed rejection: the command was validly addressed but refused. Boxed to keep `Result` small.
#[derive(Debug, Clone, PartialEq)]
pub struct Rejection {
    issue: Box<v1::Issue>,
    pub guardrail: Option<Box<GuardrailEvent>>,
}

impl Rejection {
    pub fn issue(&self) -> &v1::Issue {
        &self.issue
    }

    pub fn into_issue(self) -> v1::Issue {
        *self.issue
    }

    /// Attaches a guardrail event that survives the decide rollback.
    pub fn with_guardrail(
        mut self,
        kind: GuardrailKind,
        mission_id: &str,
        plan_node_id: Option<&str>,
    ) -> Self {
        self.guardrail = Some(Box::new(GuardrailEvent {
            kind,
            mission_id: mission_id.to_owned(),
            plan_node_id: plan_node_id.map(str::to_owned),
            detail: None,
        }));
        self
    }

    pub fn code(&self) -> Option<IssueCode> {
        self.issue
            .code
            .and_then(|raw| IssueCode::try_from(raw).ok())
    }

    pub fn with_winner(mut self, winner: v1::Ref) -> Self {
        self.issue.winner = Some(winner);
        self
    }

    pub fn with_moved_folder(mut self, moved: v1::MovedFolder) -> Self {
        self.issue.moved_folder = Some(moved);
        self
    }

    pub fn with_blockers(mut self, blockers: v1::Ref) -> Self {
        self.issue.blockers = Some(blockers);
        self
    }

    /// Owner-facing text, carried in the only free-text field an `Issue` has.
    pub fn with_reason(mut self, text: &str) -> Self {
        self.issue.provider.get_or_insert_default().reason_code = text.to_owned();
        self
    }

    pub fn with_count(mut self, count: u64) -> Self {
        self.issue.blocker_count = Some(count);
        self
    }
}

pub fn issue(code: IssueCode) -> Rejection {
    Rejection {
        issue: Box::new(v1::Issue {
            code: Some(code as i32),
            ..Default::default()
        }),
        guardrail: None,
    }
}

pub fn invalid() -> Rejection {
    issue(IssueCode::InvalidArgument)
}

pub fn not_found() -> Rejection {
    issue(IssueCode::NotFound)
}

pub fn unsupported() -> Rejection {
    issue(IssueCode::Unsupported)
}

pub fn revision_conflict(current: u64) -> Rejection {
    let mut rejection = issue(IssueCode::RevisionConflict);
    rejection.issue.current_revision = Some(current);
    rejection
}

pub fn gate_blocked(blockers: v1::Ref, count: u64) -> Rejection {
    issue(IssueCode::GateBlocked)
        .with_blockers(blockers)
        .with_count(count)
}

/// Host-internal rejections surface as `FAILED_PRECONDITION` carrying the issue code name.
pub fn issue_status(rejection: Rejection) -> tonic::Status {
    let code = rejection
        .code()
        .map(|code| code.as_str_name())
        .unwrap_or("ISSUE_CODE_UNKNOWN");
    tonic::Status::failed_precondition(code)
}

pub fn conflict_with(code: IssueCode, winner: v1::Ref) -> Rejection {
    issue(code).with_winner(winner)
}

#[cfg(test)]
mod tests {
    use tonic::{Code, Status};

    use super::*;

    #[test]
    fn writer_failures_are_retryable_and_the_peer_hold_back_is_not() {
        for (error, code, message) in [
            (
                DaemonError::PeerDaemonsHeldBack,
                Code::FailedPrecondition,
                "Linking computers and moving missions between them is not available in this version. Phone pairing works.",
            ),
            (
                DaemonError::WriterPanicked,
                Code::Unavailable,
                "writer thread panicked",
            ),
            (
                DaemonError::WriterStopped,
                Code::Unavailable,
                "the outcome is unknown; retry with the same request id",
            ),
        ] {
            let status = Status::from(error);
            assert_eq!((status.code(), status.message()), (code, message));
        }
    }
}
