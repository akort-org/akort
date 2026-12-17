//! Advisory DAG-shape validation seam (`plan_manage(action="validate")`); filled by `w4bi-dag-shape-lint`.

use serde_json::Value;

use crate::error::{Rejection, unsupported};
use crate::state::DaemonState;

/// Validates the plan DAG shape for `mission_id` against anti-monolith and contract-edge rules.
pub fn validate_plan(_state: &DaemonState, _mission_id: &str) -> Result<Value, Rejection> {
    Err(unsupported())
}
