// SPDX-License-Identifier: AGPL-3.0-only
//! The disk checks of one request, under one budget.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use akort_design_host::SourceWitness;

use crate::design::source::RootedFs;

#[cfg(test)]
mod tests;

/// Twice the largest bundle, so the first design of a request always fits.
const MAX_HASHED_BYTES: u64 = 32 * 1024 * 1024;
/// More than the 6,784 operations that capture allows one design to need.
const MAX_OPERATIONS: u64 = 8_192;

/// What a look at the workspace said about an attached design; only `Unchanged` opens the gate.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WitnessCheck {
    Unchanged,
    Changed,
    /// Not looked at: the request had too little budget left.
    OverBudget,
}

impl WitnessCheck {
    /// For callers that cannot report an unchecked design apart from a changed one.
    pub(super) fn opens_gate(self, node_id: &str) -> bool {
        if self == Self::OverBudget {
            tracing::warn!(
                code = "design_verification_budget",
                node_id,
                "design gate stays closed: the request has no budget left to check its files"
            );
        }
        self == Self::Unchanged
    }
}

/// Create one per request and hand it to every gate check of that request.
pub struct WitnessPass {
    bytes_left: u64,
    operations_left: u64,
    checked: HashMap<(PathBuf, String), WitnessCheck>,
}

impl Default for WitnessPass {
    fn default() -> Self {
        Self {
            bytes_left: MAX_HASHED_BYTES,
            operations_left: MAX_OPERATIONS,
            checked: HashMap::new(),
        }
    }
}

impl WitnessPass {
    /// Charges the most the check can need before it starts; an equal witness under `root` is free.
    pub(super) fn check(&mut self, root: &Path, witness: &SourceWitness) -> WitnessCheck {
        let key = (root.to_path_buf(), witness.digest());
        if let Some(known) = self.checked.get(&key) {
            return *known;
        }
        let bytes_left = self.bytes_left.checked_sub(witness.hashed_bytes());
        let operations_left = self.operations_left.checked_sub(witness.max_operations());
        let (Some(bytes_left), Some(operations_left)) = (bytes_left, operations_left) else {
            return WitnessCheck::OverBudget;
        };
        self.bytes_left = bytes_left;
        self.operations_left = operations_left;
        let check = match verify(root, witness) {
            Ok(()) => WitnessCheck::Unchanged,
            Err(reason) => {
                tracing::info!(%reason, "an attached design no longer matches its files");
                WitnessCheck::Changed
            }
        };
        self.checked.insert(key, check);
        check
    }
}

fn verify(root: &Path, witness: &SourceWitness) -> Result<(), String> {
    let fs = RootedFs::open(root).map_err(|error| error.to_string())?;
    witness.verify(&fs).map_err(|error| error.to_string())
}
