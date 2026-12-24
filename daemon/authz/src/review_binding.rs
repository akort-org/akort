use akort_proto::v1;

use crate::state::ReviewBinding;

/// Bound review subject of a reviewer: `(node_id, spec)`.
#[doc(hidden)]
pub fn binding_subject(binding: &ReviewBinding) -> (&str, bool) {
    if binding.plan_id.is_empty() {
        (binding.lane_id.as_str(), false)
    } else {
        (binding.plan_id.as_str(), true)
    }
}

/// Why a submit does not match its reviewer's binding.
#[doc(hidden)]
pub enum BindingMismatch {
    /// Another subject, slot, round or (code review) head: never this reviewer's to submit.
    Subject,
    /// The bound subject moved on; carries the node's current revision of the moved counter.
    Stale(u64),
}

/// The one binding check behind ReviewSubmit authz and decide. A spec (`plan_id`) binding skips
/// `head_sha` and `review_generation`; both kinds compare `structural_revision`. The Owner is exempt (callers skip it).
#[doc(hidden)]
pub fn binding_matches(
    binding: &ReviewBinding,
    request: &v1::ReviewSubmitRequest,
    node: &v1::PlanNode,
) -> Result<(), BindingMismatch> {
    let (subject, spec) = binding_subject(binding);
    if subject.is_empty()
        || subject != node.id
        || binding.review_slot_id != request.review_slot_id
        || binding.round != request.review_round
        || (!spec && binding.head_sha != request.reviewed_sha)
    {
        return Err(BindingMismatch::Subject);
    }
    if !spec && binding.review_generation != node.review_generation {
        return Err(BindingMismatch::Stale(node.review_generation));
    }
    if binding.structural_revision != node.structural_revision {
        return Err(BindingMismatch::Stale(node.structural_revision));
    }
    Ok(())
}
