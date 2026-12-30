// SPDX-License-Identifier: AGPL-3.0-only
use akort_design::ir::{McpContentBlock, McpToolResult};
use akort_design::mcp::{design_error_to_mcp_code, design_error_to_mcp_result};
use akort_design::{DesignError, ErrorCode};
use akort_design_host::{BundleError, DesignHostError};

/// Why a call has no answer, as the agent will read it.
#[derive(Debug)]
pub(super) struct Failure {
    code: ErrorCode,
    message: String,
}

impl Failure {
    /// Capture names what it reads from the workspace root, but the linker from the project root.
    pub(super) fn of_capture(error: DesignHostError) -> Self {
        let failure = Self::from(error);
        match failure.code {
            ErrorCode::ParseError | ErrorCode::LinkError | ErrorCode::ValidationError => {
                failure.with_note("paths are relative to the folder of the nearest akdesign.toml")
            }
            _ => failure,
        }
    }

    /// Keeps the advice that the crate adds for `tool`.
    pub(super) fn of_engine(tool: &str, error: &DesignError) -> Self {
        let message = match design_error_to_mcp_result(tool, error).content().first() {
            Some(McpContentBlock::Text { text }) => text.clone(),
            _ => error.to_string(),
        };
        Self {
            code: design_error_to_mcp_code(error),
            message,
        }
    }

    pub(super) fn in_project(self, folder: Option<&str>) -> Self {
        match folder {
            Some(folder) => {
                self.with_note(&format!("paths are relative to the project `{folder}`"))
            }
            None => self,
        }
    }

    fn with_note(mut self, note: &str) -> Self {
        self.message = format!("{} ({note})", self.message);
        self
    }

    pub(super) fn into_answer(self) -> McpToolResult {
        McpToolResult::err(self.code, self.message)
    }

    /// For the one tool whose answer cannot carry a failure; a code without a plain text form moves into the message.
    pub(super) fn into_error(self) -> DesignError {
        let Self { code, message } = self;
        let detail = |prefix: &str| message.strip_prefix(prefix).unwrap_or(&message).to_owned();
        match code {
            ErrorCode::InvalidParams => DesignError::InvalidParams(detail("invalid parameters: ")),
            ErrorCode::NotFound => DesignError::NotFound(detail("not found: ")),
            ErrorCode::UnsupportedFeature => {
                DesignError::UnsupportedFeature(detail("unsupported feature: "))
            }
            ErrorCode::LinkError => DesignError::Link(detail("link error: ")),
            ErrorCode::CodecError => DesignError::Codec(detail("codec error: ")),
            ErrorCode::LayoutError => DesignError::Layout(detail("layout error: ")),
            ErrorCode::MergeConflict => DesignError::Merge(detail("merge conflict: ")),
            ErrorCode::IoError => DesignError::Io(std::io::Error::other(detail("io error: "))),
            ErrorCode::InternalError => DesignError::Internal(detail("internal error: ")),
            ErrorCode::ValidationError => DesignError::Validation(detail("validation error: ")),
            _ => {
                let code = serde_json::json!(code);
                let code = code.as_str().unwrap_or("UNKNOWN");
                tracing::warn!(code, %message, "a design error is answered as VALIDATION_ERROR");
                DesignError::Validation(format!("{code}: {message}"))
            }
        }
    }
}

impl From<DesignError> for Failure {
    fn from(error: DesignError) -> Self {
        Self {
            code: design_error_to_mcp_code(&error),
            message: error.to_string(),
        }
    }
}

impl From<DesignHostError> for Failure {
    fn from(error: DesignHostError) -> Self {
        let code = match &error {
            DesignHostError::Engine { code, .. } => *code,
            DesignHostError::Capture(_)
            | DesignHostError::Bundle(
                BundleError::TooLarge { .. } | BundleError::TooManyFiles { .. },
            ) => ErrorCode::LimitExceeded,
            DesignHostError::Bundle(_) => ErrorCode::ValidationError,
            DesignHostError::Io(_) => ErrorCode::IoError,
            DesignHostError::Busy
            | DesignHostError::DeadlineExceeded
            | DesignHostError::Stalled
            | DesignHostError::Panicked { .. } => ErrorCode::InternalError,
        };
        Self {
            code,
            message: error.to_string(),
        }
    }
}
