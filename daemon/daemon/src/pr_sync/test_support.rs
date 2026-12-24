use akort_proto::v1;

use crate::storage::Tx;

pub(crate) fn set_queue(tx: &mut Tx, pr_id: &str, state: v1::MergeQueueState) {
    super::set_queue(tx, pr_id, state);
}

pub(crate) fn update_pr(
    tx: &mut Tx,
    pr_id: &str,
    change: impl FnOnce(&mut v1::PullRequest) -> bool,
) -> bool {
    super::update_pr(tx, pr_id, change)
}

pub(crate) fn sha256_prefixed(bytes: &[u8]) -> String {
    super::sha256_prefixed(bytes)
}
