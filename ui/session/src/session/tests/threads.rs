//! Creating threads from the popover.

use std::sync::Arc;
use std::time::Duration;

use akort_client::AkortStore;
use gpui::AppContext as _;

use crate::session::{DesktopSession, ThreadLaunch, bootstrap_store};
use crate::v1;

#[gpui::test]
fn new_thread_submission_fencing_protects_reopened_popover_and_newer_draft(
    cx: &mut gpui::TestAppContext,
) {
    use std::sync::atomic::{AtomicBool, Ordering};

    use akort_client::shadow::atlas::{ENV_LOCAL, PROJECT_ATLAS};
    use akort_client::{BackendMode, DeviceScope, connect};
    use parking_lot::Mutex;

    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow)
            .await
            .expect("shadow backend connects");
        let store = AkortStore::new(
            connected.client,
            DeviceScope {
                environment_id: ENV_LOCAL.to_owned(),
                principal_id: "owner-test".to_owned(),
                device_id: "desktop-local".to_owned(),
            },
        );
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });

    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "Shadow",
            mission_id,
            false,
            cx,
        )
    });

    let initial_missions = store.snapshot().missions.len();
    let prompt_draft = Arc::new(Mutex::new("First thread draft".to_owned()));
    let first_cb_accepted = Arc::new(AtomicBool::new(false));
    let second_cb_accepted = Arc::new(AtomicBool::new(true));

    let prompt_for_cb = prompt_draft.clone();
    let first_flag = first_cb_accepted.clone();
    let second_flag = second_cb_accepted.clone();
    session.update(cx, |s, cx| {
        s.open_new_thread_popover(cx);
        let submitted_prompt = prompt_draft.lock().clone();
        s.create_thread_with_callback(
            PROJECT_ATLAS.to_owned(),
            v1::WorktreePolicy::IsolatedPerLane,
            s.default_interaction_mode,
            ENV_LOCAL.to_owned(),
            submitted_prompt.clone(),
            None,
            cx,
            move |launch, _| {
                let accepted = launch == ThreadLaunch::Accepted;
                first_flag.store(accepted, Ordering::SeqCst);
                if !accepted {
                    return false;
                }
                let mut draft = prompt_for_cb.lock();
                if *draft == submitted_prompt {
                    draft.clear();
                    true
                } else {
                    false
                }
            },
        );
        assert!(s.new_thread_submitting);
        assert_eq!(s.new_thread_submit_seq, 1);

        // Second concurrent submission is blocked while the first is in flight.
        s.create_thread_with_callback(
            PROJECT_ATLAS.to_owned(),
            v1::WorktreePolicy::IsolatedPerLane,
            s.default_interaction_mode,
            ENV_LOCAL.to_owned(),
            "Blocked concurrent draft".to_owned(),
            None,
            cx,
            move |launch, _| {
                let accepted = launch == ThreadLaunch::Accepted;
                second_flag.store(accepted, Ordering::SeqCst);
                accepted
            },
        );
        assert_eq!(s.new_thread_submit_seq, 1);

        // Closing and reopening does not clear new_thread_submitting.
        s.close_new_thread_popover(cx);
        assert!(!s.new_thread_popover_open);
        assert!(s.new_thread_submitting);

        s.open_new_thread_popover(cx);
        assert!(s.new_thread_popover_open);
        assert!(s.new_thread_submitting);
        *prompt_draft.lock() = "Newer reopened draft".to_owned();
    });

    assert!(!second_cb_accepted.load(Ordering::SeqCst));

    rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(5),
            store.wait_for(|snap| {
                snap.missions
                    .values()
                    .any(|m| m.title.contains("First thread draft"))
            }),
        )
        .await
        .expect("first submission arrives in store")
        .expect("store stream alive");
    });
    cx.run_until_parked();

    session.read_with(cx, |s, _| {
        assert!(
            s.new_thread_popover_open,
            "delayed completion from an earlier submission must not close a reopened popover"
        );
        assert!(!s.new_thread_submitting);
        assert_eq!(s.snapshot.missions.len(), initial_missions + 1);
    });
    assert!(!first_cb_accepted.load(Ordering::SeqCst));
    assert_eq!(*prompt_draft.lock(), "Newer reopened draft");

    store.close();
}
