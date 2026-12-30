//! The first load of a host that keeps changing: it finishes, once, and the view ends up equal to the host's rows.

#[path = "busy_host_load/host.rs"]
mod host;

use crate::common::{live_env, scope, until, within};
use akort_client::v1::event::Change;
use akort_client::{AkortStore, InterestPhase, MemoryDeviceStorage};
use host::{EPOCH, Host, INTEREST, deleted, mission, project, status, task};

const OVERSIZED: usize = 5 * 1024 * 1024;

async fn saved_cursor(store: &AkortStore, storage: &MemoryDeviceStorage) -> (String, u64) {
    within(store.flush_cursors()).await.unwrap();
    let saved = storage.state(&scope()).cursors[INTEREST].clone();
    (saved.stream_epoch, saved.cursor)
}

#[tokio::test]
async fn a_host_that_never_goes_quiet_is_loaded_once() {
    let (host, store, storage) = Host::start(true);
    let load = host.next_load().await;
    host.commit(mission("m-1", 2));
    let kept = host.flood();
    let page = host.page();
    host.commit(mission("m-2", 2));
    host.commit(mission("m-late", 1));
    host.drained().await;
    assert_eq!(status(&store.snapshot()).phase, InterestPhase::Loading);
    load.send(page).unwrap();
    for revision in 3..40 {
        host.commit(mission("m-1", revision));
        tokio::task::yield_now().await;
    }
    until(&store, live_env).await;
    for revision in 40..60 {
        host.commit(mission("m-1", revision));
        tokio::task::yield_now().await;
    }
    host.assert_in_step(&store).await;
    assert_eq!(host.subscribes(), [None, Some(kept)]);
    assert_eq!(
        saved_cursor(&store, &storage).await,
        (EPOCH.into(), host.head())
    );
    store.close();
}

#[tokio::test]
async fn changes_in_the_dropped_range_are_in_the_view_whatever_the_pages_held() {
    let (host, store, _) = Host::start(true);
    let load = host.next_load().await;
    host.flood();
    let churn = |edited: &str, removed: &str, brief: &str| {
        for (kind, prefix, row) in [
            ("missions", "m", mission as fn(&str, u64) -> Change),
            ("projects", "p", project),
            ("scheduled_tasks", "t", task),
        ] {
            let id = |n: &str| format!("{prefix}-{n}");
            host.commit(row(&id(edited), 2));
            host.commit(row(&id(edited), 3));
            host.commit(deleted(kind, &id(removed)));
            host.commit(row(&id(brief), 1));
            host.commit(deleted(kind, &id(brief)));
        }
    };
    churn("1", "2", "brief");
    let page = host.page();
    churn("3", "4", "short");
    host.drained().await;
    load.send(page).unwrap();
    host.assert_in_step(&store).await;
    let seen = store.snapshot();
    assert_eq!(seen.missions["m-1"].title, "m-1 at 3");
    assert!(!seen.missions.contains_key("m-4"));
    assert_eq!((seen.projects.len(), seen.scheduled_tasks.len()), (7, 7));
    assert_eq!(host.subscribes().len(), 2);
    store.close();
}

#[tokio::test]
async fn one_delta_larger_than_the_buffer_resumes_from_the_cut() {
    let (host, store, _) = Host::start(false);
    let load = host.next_load().await;
    let (cut, page) = (host.head(), host.page());
    host.world.lock().commit(mission("m-1", 2), OVERSIZED);
    host.commit(deleted("missions", "m-2"));
    host.drained().await;
    load.send(page).unwrap();
    host.assert_in_step(&store).await;
    assert_eq!(host.subscribes(), [None, Some(cut)]);
    store.close();
}

#[tokio::test]
async fn a_disconnect_after_the_hand_over_resumes_without_another_load() {
    let (host, store, storage) = Host::start(true);
    let load = host.next_load().await;
    let kept = host.flood();
    host.drained().await;
    host.world.lock().is_mute = true;
    load.send(host.page()).unwrap();
    host.wait_for_subscribes(2).await;
    let shown = store.snapshot();
    let shown = status(&shown);
    assert_eq!(
        (shown.phase.clone(), shown.applied_cursor, shown.caught_up),
        (InterestPhase::Subscribing, Some(kept), false)
    );
    assert_eq!(
        saved_cursor(&store, &storage).await,
        (EPOCH.into(), kept),
        "never past what was dropped"
    );

    host.disconnect();
    host.commit(deleted("missions", "m-3"));
    host.world.lock().is_mute = false;
    host.assert_in_step(&store).await;
    assert_eq!(host.subscribes(), [None, Some(kept), Some(kept)]);
    store.close();
}

#[tokio::test]
async fn a_disconnect_before_the_pages_arrive_loads_at_a_fresh_cut() {
    let (host, store, _) = Host::start(true);
    let retired = host.next_load().await;
    host.flood();
    host.drained().await;
    host.disconnect();
    let load = host.next_load().await;
    let _ = retired.send(host.page());
    host.commit(mission("m-1", 2));
    load.send(host.page()).unwrap();
    host.assert_in_step(&store).await;
    assert_eq!(host.subscribes(), [None, None]);
    store.close();
}

#[tokio::test]
async fn a_replay_the_log_no_longer_covers_loads_exactly_once_more() {
    let (host, store, _) = Host::start(true);
    let load = host.next_load().await;
    let kept = host.flood();
    let page = host.page();
    host.commit(mission("m-1", 2));
    host.commit(mission("m-lost", 1));
    host.drained().await;
    {
        let mut world = host.world.lock();
        world.log_floor = world.head();
    }
    load.send(page).unwrap();

    let load = host.next_load().await;
    let page = host.page();
    let kept_again = host.flood();
    host.commit(mission("m-late", 1));
    host.drained().await;
    load.send(page).unwrap();
    until(&store, live_env).await;
    for revision in 3..20 {
        host.commit(mission("m-1", revision));
        tokio::task::yield_now().await;
    }
    host.assert_in_step(&store).await;
    let seen = store.snapshot();
    for id in ["m-lost", "m-late"] {
        assert!(seen.missions.contains_key(id), "{id}");
    }
    assert_eq!(
        host.subscribes(),
        [None, Some(kept), None, Some(kept_again)],
        "one gap, one more load"
    );
    store.close();
}

#[tokio::test]
async fn a_host_that_lags_during_the_load_is_still_loaded_once() {
    let (host, store, _) = Host::start(true);
    let load = host.next_load().await;
    host.commit(mission("m-1", 2));
    let kept = host.head();
    let page = host.page();
    host.world.lock().lag();
    host.commit(mission("m-1", 3));
    host.commit(deleted("missions", "m-2"));
    host.drained().await;
    host.world.lock().lags = 3;
    load.send(page).unwrap();
    host.assert_in_step(&store).await;
    let resumes = host.subscribes();
    assert_eq!(
        (resumes.len(), resumes[0], resumes[1]),
        (5, None, Some(kept))
    );
    store.close();
}

#[tokio::test]
async fn a_host_that_lags_in_every_replay_is_still_loaded_once() {
    let (host, store, _) = Host::start(true);
    let load = host.next_load().await;
    let kept = host.flood();
    host.commit(mission("m-1", 2));
    host.commit(deleted("missions", "m-2"));
    host.drained().await;
    host.world.lock().lags = 8;
    load.send(host.page()).unwrap();
    host.assert_in_step(&store).await;
    let resumes = host.subscribes();
    assert_eq!((resumes.len(), resumes[0]), (10, None));
    assert_eq!(resumes[1], Some(kept));
    assert!(
        resumes.is_sorted_by(|a, b| a < b),
        "each resume starts later than the one before: {resumes:?}"
    );
    store.close();
}
