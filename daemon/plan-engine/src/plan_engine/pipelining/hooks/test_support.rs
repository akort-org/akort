use crate::state::{Attestation, DaemonState};

pub(crate) fn attestation<'a>(state: &'a DaemonState, node_id: &str) -> Option<&'a Attestation> {
    super::attestation(state, node_id)
}
