use akort_design::{DesignError, ErrorCode};

use crate::bundle::BundleError;

/// A capture stopped before it went over `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("design capture limit {limit} exceeded: {actual} > {max}")]
pub struct CaptureLimit {
    pub limit: &'static str,
    pub actual: u64,
    pub max: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DesignHostError {
    #[error("{message}")]
    Engine { code: ErrorCode, message: String },
    #[error(transparent)]
    Bundle(#[from] BundleError),
    #[error(transparent)]
    Capture(#[from] CaptureLimit),
    #[error("no design slot became free in time")]
    Busy,
    #[error("the design took longer than its deadline")]
    DeadlineExceeded,
    #[error("an earlier run of this design is past its deadline and still running")]
    Stalled,
    #[error("the design engine panicked: {message}")]
    Panicked { message: String },
    #[error("design i/o failed: {0}")]
    Io(String),
}

impl DesignHostError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Engine { code, .. } => engine_code(*code),
            Self::Bundle(error) => error.code(),
            Self::Capture(_) => "LIMIT_EXCEEDED",
            Self::Busy => "BUSY",
            Self::DeadlineExceeded => "DEADLINE_EXCEEDED",
            Self::Stalled => "STALLED",
            Self::Panicked { .. } => "PANICKED",
            Self::Io(_) => "IO_ERROR",
        }
    }

    pub(crate) fn not_implemented(what: &str) -> Self {
        Self::Engine {
            code: ErrorCode::InternalError,
            message: format!("{what} is not implemented"),
        }
    }
}

impl From<DesignError> for DesignHostError {
    fn from(error: DesignError) -> Self {
        Self::Engine {
            code: error.code(),
            message: error.to_string(),
        }
    }
}

impl From<std::io::Error> for DesignHostError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.to_string())
    }
}

fn engine_code(code: ErrorCode) -> &'static str {
    match code {
        ErrorCode::InvalidParams => "INVALID_PARAMS",
        ErrorCode::PathOutsideRoot => "PATH_OUTSIDE_ROOT",
        ErrorCode::ParseError => "PARSE_ERROR",
        ErrorCode::NotFound => "NOT_FOUND",
        ErrorCode::LimitExceeded => "LIMIT_EXCEEDED",
        ErrorCode::UnsupportedFeature => "UNSUPPORTED_FEATURE",
        ErrorCode::UnsupportedFilesystemAtomics => "UNSUPPORTED_FILESYSTEM_ATOMICS",
        ErrorCode::UnsupportedPlatformJail => "UNSUPPORTED_PLATFORM_JAIL",
        ErrorCode::ReadOnlyViolation => "READ_ONLY_VIOLATION",
        ErrorCode::InterruptedTransactionPending => "INTERRUPTED_TRANSACTION_PENDING",
        ErrorCode::ResponseTooLarge => "RESPONSE_TOO_LARGE",
        ErrorCode::ValidationError => "VALIDATION_ERROR",
        ErrorCode::LinkError => "LINK_ERROR",
        ErrorCode::CodecError => "CODEC_ERROR",
        ErrorCode::LayoutError => "LAYOUT_ERROR",
        ErrorCode::RenderError => "RENDER_ERROR",
        ErrorCode::MergeConflict => "MERGE_CONFLICT",
        ErrorCode::IoError => "IO_ERROR",
        ErrorCode::InternalError => "INTERNAL_ERROR",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_codes_match_the_names_the_engine_serializes() {
        for code in [
            ErrorCode::InvalidParams,
            ErrorCode::PathOutsideRoot,
            ErrorCode::ParseError,
            ErrorCode::NotFound,
            ErrorCode::LimitExceeded,
            ErrorCode::UnsupportedFeature,
            ErrorCode::UnsupportedFilesystemAtomics,
            ErrorCode::UnsupportedPlatformJail,
            ErrorCode::ReadOnlyViolation,
            ErrorCode::InterruptedTransactionPending,
            ErrorCode::ResponseTooLarge,
            ErrorCode::ValidationError,
            ErrorCode::LinkError,
            ErrorCode::CodecError,
            ErrorCode::LayoutError,
            ErrorCode::RenderError,
            ErrorCode::MergeConflict,
            ErrorCode::IoError,
            ErrorCode::InternalError,
        ] {
            assert_eq!(serde_json::to_value(code).unwrap(), engine_code(code));
        }
    }

    #[test]
    fn an_engine_error_keeps_its_code_and_message() {
        let error = DesignHostError::from(DesignError::LimitExceeded {
            limit: "MAX_AST_DEPTH",
            actual: 129,
            max: 128,
        });
        assert_eq!(error.code(), "LIMIT_EXCEEDED");
        assert!(error.to_string().contains("MAX_AST_DEPTH"));
    }
}
