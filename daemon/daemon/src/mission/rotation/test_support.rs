use akort_proto::v1;

use crate::error::Rejection;
use crate::storage::Tx;

pub(crate) const CRITICAL_ENVELOPE_HEAD: &str = super::CRITICAL_ENVELOPE_HEAD;

pub(crate) fn seed_text(rotation_gen: u64, scope: Option<&v1::LeadScope>) -> String {
    super::seed_text(rotation_gen, scope)
}

pub(crate) fn next_ordinal(tx: &Tx, thread_id: &str) -> Result<u64, Rejection> {
    super::next_ordinal(tx, thread_id)
}
