// SPDX-License-Identifier: AGPL-3.0-only
//! The explicit opt-in that keeps provider-backed runs out of default builds and CI.

pub const LIVE_ENV: &str = "AKORT_EVALS_LIVE";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cert {
    None,
    V1,
}

impl Cert {
    pub const fn as_str(self) -> Option<&'static str> {
        match self {
            Self::None => None,
            Self::V1 => Some("v1-cert"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GateError {
    #[error("live provider runs are off; set {LIVE_ENV}=1 to enable them")]
    LiveDisabled,
    #[error("unknown certification {0:?}; the only one is \"v1-cert\"")]
    UnknownCert(String),
}

/// Live runs are on only when the variable is exactly `1`.
pub fn live_enabled(get: impl Fn(&str) -> Option<String>) -> bool {
    get(LIVE_ENV).as_deref() == Some("1")
}

pub fn authorize(
    cert: Option<&str>,
    get: impl Fn(&str) -> Option<String>,
) -> Result<Cert, GateError> {
    if !live_enabled(get) {
        return Err(GateError::LiveDisabled);
    }
    match cert {
        None => Ok(Cert::None),
        Some("v1-cert") => Ok(Cert::V1),
        Some(other) => Err(GateError::UnknownCert(other.to_owned())),
    }
}
