//! How a reattached session sorts the input tags the shim reports.

use super::permissions::REPLY_TAG_PREFIX;
use super::permissions_test_support::*;
use super::*;

const WRITE_ERROR: &str = "Broken pipe (os error 32)";

fn tags(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| (*name).to_owned()).collect()
}

async fn reconcile(rig: &Rig, tag: &str) -> TurnReconcile {
    in_time("reconcile_turn", rig.cli.reconcile_turn(&rig.launch, tag)).await
}

/// The answer once the shim's result for `tag` was read.
async fn reconciled(rig: &Rig, tag: &str) -> TurnReconcile {
    in_time("the result of a queued write", async {
        while rig.session().book.lock().unproven.contains(tag) {
            tokio::task::yield_now().await;
        }
    })
    .await;
    reconcile(rig, tag).await
}

#[tokio::test]
async fn a_turn_is_reconciled_by_what_the_shim_says_of_its_tag() {
    let told = Told {
        written: tags(&["written"]),
        queued: tags(&["queued"]),
        failed: vec![
            failure("failed", WRITE_ERROR),
            failure("behind", akort_shim::STDIN_CLOSED),
        ],
        ..Told::default()
    };
    let rig = Rig::attach(None, told).await;
    assert!(matches!(
        reconcile(&rig, "written").await,
        TurnReconcile::Accepted(_)
    ));
    for tag in ["queued", "failed"] {
        assert!(
            matches!(reconcile(&rig, tag).await, TurnReconcile::Unknown(_)),
            "{tag}"
        );
    }
    for tag in ["behind", "never-taken"] {
        assert_eq!(
            reconcile(&rig, tag).await,
            TurnReconcile::NotExecuted,
            "{tag}"
        );
    }
}

#[tokio::test]
async fn a_queued_turn_is_reconciled_by_the_result_of_its_write() {
    let told = Told {
        queued: tags(&["first", "second", "third"]),
        ..Told::default()
    };
    let mut rig = Rig::attach(None, told).await;
    rig.shim.wrote("first").await;
    rig.shim.failed("second", WRITE_ERROR).await;
    rig.shim.failed("third", akort_shim::STDIN_CLOSED).await;
    assert!(matches!(
        reconciled(&rig, "first").await,
        TurnReconcile::Accepted(_)
    ));
    assert_eq!(reconciled(&rig, "third").await, TurnReconcile::NotExecuted);
    assert!(matches!(
        reconcile(&rig, "second").await,
        TurnReconcile::Unknown(_)
    ));
}

#[tokio::test]
async fn control_tags_are_not_turns_after_a_reattach() {
    for prefix in [SHIM_INTERRUPT_TAG_PREFIX, REPLY_TAG_PREFIX] {
        let tag = |name: &str| format!("{prefix}{name}");
        let told = Told {
            written: vec![tag("written")],
            queued: vec![tag("queued")],
            failed: vec![
                failure(&tag("failed"), WRITE_ERROR),
                failure(&tag("behind"), akort_shim::STDIN_CLOSED),
            ],
            ..Told::default()
        };
        let rig = Rig::attach(None, told).await;
        let session = rig.session();
        let book = session.book.lock();
        assert!(book.delivered.is_empty(), "{prefix}");
        assert!(book.unproven.is_empty(), "{prefix}");
    }
}
