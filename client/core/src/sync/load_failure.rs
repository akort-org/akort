//! What a failed snapshot load does to its interest.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{ClientFrameKind, Interest, InterestTable, Phase};
use crate::{ClientError, v1};

/// What the store does next about a failed load.
#[derive(Debug)]
pub(crate) enum LoadFailure {
    /// The interest has failed; the host may stop its changes.
    Stop(Box<v1::ClientFrame>),
    /// Load again after the backoff of this attempt, unless the generation has changed by then.
    Retry { attempt: u32 },
}

impl InterestTable {
    /// Ends the load of a current generation; `None` when another generation has replaced it.
    pub(crate) fn load_failed(
        &mut self,
        interest_id: &str,
        generation: u64,
        error: &ClientError,
    ) -> Option<LoadFailure> {
        let interest = self
            .interests
            .get_mut(interest_id)
            .filter(|interest| interest.generation == generation)?;
        if error.is_permanent() {
            interest.phase = Phase::Failed(Arc::from(error.to_string()));
            let close = v1::Close {
                interest_id: interest_id.to_owned(),
                generation,
            };
            return Some(LoadFailure::Stop(Box::new(v1::ClientFrame {
                frame: Some(ClientFrameKind::Close(close)),
            })));
        }
        interest.discard_buffer();
        interest.failed_loads = interest.failed_loads.saturating_add(1);
        Some(LoadFailure::Retry {
            attempt: interest.failed_loads,
        })
    }
}

impl Interest {
    /// The retry starts from a fresh cut, so nothing that arrives until then is kept.
    fn discard_buffer(&mut self) {
        if let Phase::Loading { buffer, bytes, .. } = &mut self.phase {
            *buffer = BTreeMap::new();
            *bytes = 0;
        }
        self.is_overflowed = true;
    }
}
