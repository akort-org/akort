//! Interests and quote targets across mission switches.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use akort_client::shadow::atlas::{ENV_LOCAL, MISSION_LIVE, THREAD_MAP_VIEW};
use akort_client::{
    AkortClient, AkortStore, BackendMode, DeviceScope, Inbound, InterestPhase, Rpc, connect,
};
use akort_client_core::{for_each_extended_unary_rpc, for_each_unary_rpc};
use gpui::{AppContext as _, TestAppContext};
use parking_lot::Mutex;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

use crate::session::drafts::apply_quote_for_mission;
use crate::session::{
    DesktopSession, bootstrap_store, close_inline_interest_pair, close_thread_interest_pair,
    coordinator_thread_id_in_snapshot, open_inline_interest_pair, open_thread_interest_pair,
    sync_mission_interests, thread_interests_live,
};
use crate::test_support::test_runtime;
use crate::v1;

#[tokio::test]
async fn coordinator_thread_and_quote_target_detached_mission_after_switch() {
    use akort_client::shadow::atlas::MISSION_SEARCH;
    use akort_client::{Collection, InterestSpec};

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
    let live_mission = bootstrap_store(&store).await.expect("store bootstraps");
    assert_eq!(live_mission, MISSION_LIVE);

    let live_root = store
        .snapshot()
        .missions
        .get(MISSION_LIVE)
        .expect("live mission present")
        .root_id
        .clone();
    store.open_interest(InterestSpec {
        interest_id: "popout-live-prs-tree".to_owned(),
        collection: Collection::Agents,
        target: v1::Target {
            mission_id: Some(MISSION_LIVE.to_owned()),
            entity_id: Some(live_root),
            ..Default::default()
        },
        filter: String::new(),
        page_size: 200,
    });

    sync_mission_interests(&store, MISSION_SEARCH)
        .await
        .expect("switch to search mission");
    let snapshot = store.snapshot();

    let live_thread = coordinator_thread_id_in_snapshot(&snapshot, MISSION_LIVE)
        .expect("detached live mission resolves its coordinator thread");
    let search_thread = coordinator_thread_id_in_snapshot(&snapshot, MISSION_SEARCH)
        .expect("active search mission resolves its coordinator thread");
    assert_ne!(live_thread, search_thread);

    let mut composer_draft = "search draft".to_owned();
    apply_quote_for_mission(
        &store,
        &snapshot,
        MISSION_SEARCH,
        &mut composer_draft,
        MISSION_LIVE,
        "[quote a]",
    );
    assert_eq!(composer_draft, "search draft");
    assert_eq!(
        store
            .snapshot()
            .drafts
            .get(&live_thread)
            .map(String::as_str),
        Some("[quote a]")
    );

    apply_quote_for_mission(
        &store,
        &snapshot,
        MISSION_SEARCH,
        &mut composer_draft,
        MISSION_LIVE,
        "[quote b]",
    );
    assert_eq!(composer_draft, "search draft");
    assert_eq!(
        store
            .snapshot()
            .drafts
            .get(&live_thread)
            .map(String::as_str),
        Some("[quote a] [quote b]")
    );

    apply_quote_for_mission(
        &store,
        &snapshot,
        MISSION_SEARCH,
        &mut composer_draft,
        MISSION_SEARCH,
        "[quote c]",
    );
    assert_eq!(composer_draft, "search draft [quote c]");
    assert_eq!(
        store
            .snapshot()
            .drafts
            .get(&search_thread)
            .map(String::as_str),
        Some("search draft [quote c]")
    );
}

#[tokio::test]
async fn inline_and_popout_interests_are_independent_across_open_close_and_mission_switch() {
    use akort_client::shadow::atlas::MISSION_SEARCH;
    use std::time::Duration;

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
    let live_mission = bootstrap_store(&store).await.expect("store bootstraps");
    assert_eq!(live_mission, MISSION_LIVE);

    let mut gen_counter = 0u64;
    let mut inline_t = None;
    let mut inline_q = None;

    let (t1, q1) = open_inline_interest_pair(
        &store,
        &mut gen_counter,
        &mut inline_t,
        &mut inline_q,
        MISSION_LIVE,
        THREAD_MAP_VIEW,
    );
    assert_eq!(
        (t1.as_str(), q1.as_str()),
        ("inline-transcript-1", "inline-queue-1")
    );

    let (pop_t, pop_q) =
        open_thread_interest_pair(&store, "popout-win-1", MISSION_LIVE, THREAD_MAP_VIEW);
    assert_eq!(
        (pop_t.as_str(), pop_q.as_str()),
        ("popout-win-1-transcript", "popout-win-1-queue")
    );

    let (t1_w, q1_w, pt_w, pq_w) = (t1.clone(), q1.clone(), pop_t.clone(), pop_q.clone());
    let snap = tokio::time::timeout(
        Duration::from_secs(5),
        store.wait_for(move |s| {
            thread_interests_live(s, &t1_w, &q1_w) && thread_interests_live(s, &pt_w, &pq_w)
        }),
    )
    .await
    .expect("interests live in time")
    .expect("store stream alive");
    assert!(
        snap.transcript
            .values()
            .any(|item| item.thread_id == THREAD_MAP_VIEW),
        "inline transcript snapshot loaded for Map view"
    );

    let (t2, q2) = open_inline_interest_pair(
        &store,
        &mut gen_counter,
        &mut inline_t,
        &mut inline_q,
        MISSION_LIVE,
        "thread-events",
    );
    assert_eq!(
        (t2.as_str(), q2.as_str()),
        ("inline-transcript-2", "inline-queue-2")
    );
    let after_switch = store.snapshot();
    assert!(
        after_switch.interest(&t1).is_none(),
        "old inline transcript closed"
    );
    assert!(
        after_switch.interest(&q1).is_none(),
        "old inline queue closed"
    );
    assert!(
        thread_interests_live(&after_switch, &pop_t, &pop_q),
        "detached pop-out interests stay live when inline switches"
    );

    close_inline_interest_pair(&store, &mut inline_t, &mut inline_q);
    sync_mission_interests(&store, MISSION_SEARCH)
        .await
        .expect("mission switch succeeds");
    let after_mission = store.snapshot();
    assert!(inline_t.is_none() && inline_q.is_none());
    assert!(after_mission.interest(&t2).is_none());
    assert!(after_mission.interest(&q2).is_none());
    assert!(
        thread_interests_live(&after_mission, &pop_t, &pop_q),
        "detached pop-out interests stay live across back_to_tree and mission switch"
    );

    close_thread_interest_pair(&store, &pop_t, &pop_q);
    let after_popout_close = store.snapshot();
    assert!(after_popout_close.interest(&pop_t).is_none());
    assert!(after_popout_close.interest(&pop_q).is_none());
    store.close();
}

#[derive(Default)]
struct Journal {
    reads: AtomicUsize,
    /// Answers name no cursor, which the client refuses for good.
    names_no_cursor: AtomicBool,
    held: Mutex<Option<oneshot::Receiver<()>>>,
}

struct JournalClient {
    inner: Arc<dyn AkortClient>,
    journal: Arc<Journal>,
}

macro_rules! forward_extended {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            forward!($method, $req, $resp);
        )*)*
    };
}

macro_rules! forward {
    (get_activity, $req:ident, $resp:ident) => {
        fn get_activity(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.journal.reads.fetch_add(1, Ordering::SeqCst);
            let held = self.journal.held.lock().take();
            let names_no_cursor = self.journal.names_no_cursor.load(Ordering::SeqCst);
            let answer = self.inner.get_activity(request);
            Box::pin(async move {
                if let Some(held) = held {
                    held.await.expect("the test releases it");
                }
                let mut answer = answer.await?;
                if names_no_cursor {
                    answer.at = None;
                }
                Ok(answer)
            })
        }
    };
    ($method:ident, $req:ident, $resp:ident) => {
        fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
            self.inner.$method(request)
        }
    };
}

macro_rules! impl_journal_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for JournalClient {
            $($(
                forward!($method, $req, $resp);
            )*)*

            for_each_extended_unary_rpc!(forward_extended);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                self.inner.sync_events(outbound)
            }
        }
    };
}
for_each_unary_rpc!(impl_journal_client);

/// Waits until the journal's interest is as `is_reached` wants it, and returns its generation.
fn wait_for_journal(
    rt: &tokio::runtime::Runtime,
    store: &AkortStore,
    is_reached: impl Fn(&InterestPhase) -> bool + Send + 'static,
) -> u64 {
    let reached = store.wait_for(move |s| {
        s.interest("activity")
            .is_some_and(|journal| is_reached(&journal.phase))
    });
    let limit = std::time::Duration::from_secs(10);
    let snapshot = rt
        .block_on(async { tokio::time::timeout(limit, reached).await })
        .expect("the journal gets there in time")
        .expect("the store is open");
    snapshot.interest("activity").expect("opened").generation
}

#[gpui::test]
fn a_stopped_journal_load_starts_again_once(cx: &mut TestAppContext) {
    let rt = test_runtime();
    let journal = Arc::new(Journal::default());
    journal.names_no_cursor.store(true, Ordering::SeqCst);
    let (store, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let client = JournalClient {
            inner: connected.client,
            journal: journal.clone(),
        };
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(Arc::new(client), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            None,
            "test",
            mission_id,
            false,
            cx,
        )
    });
    let failed = wait_for_journal(&rt, &store, |phase| {
        matches!(phase, InterestPhase::Failed(_))
    });
    assert!(store.snapshot().activity.load_failed);
    let failed_reads = journal.reads.load(Ordering::SeqCst);

    journal.names_no_cursor.store(false, Ordering::SeqCst);
    let (release, held) = oneshot::channel();
    *journal.held.lock() = Some(held);
    session.update(cx, |s, _| {
        s.reload_activity();
        s.reload_activity();
    });
    let loading = wait_for_journal(&rt, &store, |phase| *phase == InterestPhase::Loading);
    assert_eq!(loading, failed + 1, "a double click starts one load");
    session.update(cx, |s, _| s.reload_activity());
    release.send(()).expect("the load waits for its answer");
    let live = wait_for_journal(&rt, &store, |phase| *phase == InterestPhase::Live);
    assert_eq!(live, loading, "a click while it loads starts nothing");
    assert!(!store.snapshot().activity.load_failed);

    session.update(cx, |s, _| s.reload_activity());
    let after = wait_for_journal(&rt, &store, |phase| *phase == InterestPhase::Live);
    assert_eq!(after, live, "nothing failed");
    assert_eq!(journal.reads.load(Ordering::SeqCst), failed_reads + 1);
}
