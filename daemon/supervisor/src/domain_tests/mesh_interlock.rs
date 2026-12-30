use akort_daemon_kernel::mesh::interlock::test_support::{
    LANE, code, dispatch, lock, run, state_with_lock,
};
use akort_daemon_runtime::mesh::{DispatchState, PromotionState};
use akort_proto::v1;
use akort_proto::v1::IssueCode;

use crate::release_files::guarded_release_files;

#[test]
fn guarded_release_files_blocks_while_promotion_reserved() {
    let mut state = state_with_lock();
    let request = v1::ReleaseFilesRequest {
        grant_ref: lock("src/held.rs", LANE, 1).grant_ref,
        ..Default::default()
    };
    let blocked = run(&mut state, |tx| {
        dispatch(tx, DispatchState::Completed, PromotionState::Reserved);
        guarded_release_files(tx, &request).map(|_| ())
    });
    assert_eq!(code(blocked), Some(IssueCode::OwnershipUncertain));
    let released = run(&mut state, |tx| {
        guarded_release_files(tx, &request).map(|_| ())
    });
    assert_eq!(released, Ok(()));
}
