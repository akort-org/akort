// SPDX-License-Identifier: AGPL-3.0-only
//! The disk checks of one request, under one budget.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use akort_design_host::SourceWitness;

use self::metered::Metered;
use crate::design::source::RootedFs;

mod metered;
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
    /// Starts only if the most the check can need is left, then charges what it used; an equal witness under `root` is free.
    pub(super) fn check(&mut self, root: &Path, witness: &SourceWitness) -> WitnessCheck {
        let key = (root.to_path_buf(), witness.digest());
        if let Some(known) = self.checked.get(&key) {
            return *known;
        }
        let check = if !is_possible(witness) {
            tracing::warn!(
                code = "design_witness_invalid",
                "an attached design stays closed: no capture could have recorded its files"
            );
            WitnessCheck::Changed
        } else if witness.hashed_bytes() > self.bytes_left
            || witness.max_operations() > self.operations_left
        {
            return WitnessCheck::OverBudget;
        } else {
            self.verify(root, witness)
        };
        self.checked.insert(key, check);
        check
    }

    fn verify(&mut self, root: &Path, witness: &SourceWitness) -> WitnessCheck {
        let result = RootedFs::open(root)
            .map_err(|error| error.to_string())
            .and_then(|fs| {
                let metered = Metered::new(&fs);
                let result = witness.verify(&metered);
                let (bytes, operations) = metered.used();
                self.bytes_left = self.bytes_left.saturating_sub(bytes);
                self.operations_left = self.operations_left.saturating_sub(operations);
                result.map_err(|error| error.to_string())
            });
        match result {
            Ok(()) => WitnessCheck::Unchanged,
            Err(reason) => {
                tracing::info!(%reason, "an attached design no longer matches its files");
                WitnessCheck::Changed
            }
        }
    }
}

/// False for a malformed witness and for one that would not fit into any request, so neither reads as over budget.
fn is_possible(witness: &SourceWitness) -> bool {
    let is_digest = |sha256: &str| akort_proto::validate_sha256("sha256", sha256).is_ok();
    let is_listing = |stamp: &String| {
        stamp.split_once(':').is_some_and(|(count, sha256)| {
            let is_canonical = count
                .parse::<usize>()
                .is_ok_and(|entries| entries.to_string() == count);
            is_canonical && is_digest(sha256)
        })
    };
    witness.hashed_bytes() <= MAX_HASHED_BYTES
        && witness.max_operations() <= MAX_OPERATIONS
        && witness.files.values().all(|stamp| is_digest(&stamp.sha256))
        && witness.listings.values().all(is_listing)
}
