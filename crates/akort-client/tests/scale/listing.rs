//! Every row of a long list loads, and a list that stops early says so.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_client::shadow::atlas::MISSION_LIVE;
use akort_client::{AkortStore, Collection, InterestSpec, Rpc, StoreSnapshot, v1};
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc};

use crate::common::{HookedClient, interest_live, live_env, scope, shadow, target, until, within};

/// The host's largest page (`akort-daemon` `paging::MAX_PAGE_SIZE`).
const HOST_PAGE_MAX: usize = 500;
const HOST_PAGE_DEFAULT: usize = 50;

fn reference(kind: &str, id: String, revision: u64) -> Option<v1::Ref> {
    Some(v1::Ref {
        kind: kind.into(),
        id,
        revision,
        environment_id: String::new(),
    })
}

fn mission_id(index: usize) -> String {
    format!("m-{index:05}")
}

fn mission(index: usize) -> v1::Mission {
    v1::Mission {
        r#ref: reference("missions", mission_id(index), 1),
        title: format!("Mission {index}"),
        ..Default::default()
    }
}

/// Serves `total` rows the way the host pages: default 50, at most 500, resumed by token.
fn serve<T>(
    window: Option<&v1::Window>,
    total: usize,
    row: impl Fn(usize) -> T,
) -> (Vec<T>, Option<v1::PageInfo>) {
    let page = window.and_then(|w| w.page.clone()).unwrap_or_default();
    let size = match page.page_size as usize {
        0 => HOST_PAGE_DEFAULT,
        asked => asked.min(HOST_PAGE_MAX),
    };
    let start = page.page_token.parse().unwrap_or(0).min(total);
    let end = (start + size).min(total);
    let info = v1::PageInfo {
        has_more: end < total,
        next_page_token: if end < total {
            end.to_string()
        } else {
            String::new()
        },
        total_count_hint: Some(total as u64),
    };
    ((start..end).map(row).collect(), Some(info))
}

type Windows = Arc<Mutex<Vec<v1::Window>>>;

/// A host with `total` missions, and every window it was asked for.
fn host_with_missions(total: usize) -> (Arc<HookedClient>, Windows) {
    let hooked = HookedClient::wrap(shadow().0, true);
    let windows = Windows::default();
    let seen = windows.clone();
    hooked.hooks.list_missions.set(move |request| {
        let window = request.window.clone().unwrap_or_default();
        let (rows, page) = serve(Some(&window), total, mission);
        seen.lock().push(window);
        ok(missions(rows, page))
    });
    (hooked, windows)
}

fn missions(rows: Vec<v1::Mission>, page: Option<v1::PageInfo>) -> v1::ListMissionsResponse {
    v1::ListMissionsResponse {
        rows,
        page,
        at: None,
    }
}

fn ok<T: Send + 'static>(response: T) -> Rpc<T> {
    Box::pin(async move { Ok(response) })
}

async fn loaded(hooked: &Arc<HookedClient>) -> (AkortStore, Arc<StoreSnapshot>) {
    let store = AkortStore::new(hooked.clone(), scope());
    store.open_environment_interest();
    store.start();
    let snapshot = until(&store, live_env).await;
    (store, snapshot)
}

fn generation(snapshot: &StoreSnapshot) -> u64 {
    snapshot.interest("environment").unwrap().generation
}

/// Subscribes to the environment again and waits for that load.
async fn reload(store: &AkortStore) {
    let before = generation(&store.snapshot());
    store.open_environment_interest();
    until(store, move |s| live_env(s) && generation(s) > before).await;
}

/// An unrelated interest; once it is live, everything that was ready to run before it has run.
fn queue_probe() -> InterestSpec {
    InterestSpec {
        interest_id: "probe".into(),
        collection: Collection::Queue,
        target: target(),
        filter: String::new(),
        page_size: 0,
    }
}

#[tokio::test]
async fn sixty_missions_all_load() {
    let (hooked, _) = host_with_missions(60);
    let (store, snapshot) = loaded(&hooked).await;
    assert_eq!(snapshot.missions.len(), 60);
    assert!(snapshot.truncated_lists.is_empty());
    store.close();
}

#[tokio::test]
async fn thousands_of_missions_all_load_at_one_cut() {
    for total in [1_000, 5_000] {
        let (hooked, windows) = host_with_missions(total);
        let (store, snapshot) = loaded(&hooked).await;
        assert_eq!(snapshot.missions.len(), total);
        assert!(snapshot.missions.contains_key(&mission_id(total - 1)));
        assert!(snapshot.truncated_lists.is_empty());
        let windows = windows.lock();
        assert_eq!(windows.len(), total / HOST_PAGE_MAX, "asks for full pages");
        assert!(
            windows
                .iter()
                .all(|w| w.at == windows[0].at && w.at.is_some())
        );
        store.close();
    }
}

#[tokio::test]
async fn a_list_over_its_ceiling_is_reported_until_a_later_load_is_complete() {
    const CEILING: usize = 20_000;
    let hooked = HookedClient::wrap(shadow().0, true);
    let total = Arc::new(AtomicUsize::new(CEILING + 1));
    let served = total.clone();
    hooked.hooks.list_missions.set(move |request| {
        let total = served.load(Ordering::SeqCst);
        let (rows, page) = serve(request.window.as_ref(), total, mission);
        ok(missions(rows, page))
    });
    let (store, snapshot) = loaded(&hooked).await;
    assert_eq!(snapshot.missions.len(), CEILING);
    assert_eq!(snapshot.truncated_lists.get("missions"), Some(&CEILING));
    assert_eq!(snapshot.truncated_lists.len(), 1);

    total.store(70, Ordering::SeqCst);
    reload(&store).await;
    assert!(store.snapshot().truncated_lists.is_empty());
    store.close();
}

#[tokio::test]
async fn rows_missing_from_an_incomplete_list_are_kept() {
    let (hooked, _) = host_with_missions(60);
    let (store, _) = loaded(&hooked).await;
    hooked.hooks.list_missions.set(|request| {
        let (rows, _) = serve(request.window.as_ref(), 10, mission);
        let broken = v1::PageInfo {
            has_more: true,
            ..Default::default()
        };
        ok(missions(rows, Some(broken)))
    });
    reload(&store).await;
    let snapshot = store.snapshot();
    assert_eq!(snapshot.missions.len(), 60);
    assert_eq!(snapshot.truncated_lists.get("missions"), Some(&10));
    store.close_interest("environment");
    assert!(store.snapshot().truncated_lists.is_empty());
    store.close();
}

#[tokio::test]
async fn a_load_superseded_between_pages_installs_nothing_and_stops() {
    let (hooked, _) = host_with_missions(0);
    let (entered, mut on_page) = mpsc::unbounded_channel();
    let release = Arc::new(Notify::new());
    let gate = release.clone();
    hooked.hooks.list_missions.set(move |request| {
        let (rows, page) = serve(request.window.as_ref(), 2_000, |i| v1::Mission {
            r#ref: reference("missions", format!("old-{i}"), 1),
            ..Default::default()
        });
        let (entered, gate) = (entered.clone(), gate.clone());
        Box::pin(async move {
            entered.send(()).ok();
            gate.notified().await;
            Ok(missions(rows, page))
        })
    });
    let store = AkortStore::new(hooked.clone(), scope());
    store.open_environment_interest();
    store.start();
    within(on_page.recv()).await.unwrap();
    release.notify_one();
    within(on_page.recv()).await.unwrap();

    hooked.hooks.list_missions.set(|request| {
        let (rows, page) = serve(request.window.as_ref(), 60, mission);
        ok(missions(rows, page))
    });
    store.open_environment_interest();
    let successor = generation(&store.snapshot());
    release.notify_one();
    until(&store, live_env).await;
    assert!(
        within(on_page.recv()).await.is_none(),
        "the old load asked for no further page"
    );
    store.open_interest(queue_probe());
    let snapshot = until(&store, |s| interest_live(s, "probe")).await;
    assert_eq!(snapshot.missions.len(), 60);
    assert!(!snapshot.missions.keys().any(|id| id.starts_with("old-")));
    assert_eq!(
        generation(&snapshot),
        successor,
        "the abandoned load did not restart its successor"
    );
    store.close();
}

#[tokio::test]
async fn a_deep_tree_loads_past_its_page_size() {
    let hooked = HookedClient::wrap(shadow().0, true);
    hooked.hooks.list_subtree.set(|request| {
        let (rows, page) = serve(request.window.as_ref(), 450, |i| v1::Agent {
            r#ref: reference("agents", format!("agent-{i}"), 1),
            ..Default::default()
        });
        ok(v1::ListSubtreeResponse {
            rows,
            page,
            at: None,
        })
    });
    let store = AkortStore::new(hooked.clone(), scope());
    store.open_interest(InterestSpec {
        interest_id: "tree".into(),
        collection: Collection::Agents,
        target: v1::Target {
            mission_id: Some(MISSION_LIVE.into()),
            ..target()
        },
        filter: String::new(),
        page_size: 200,
    });
    store.start();
    let snapshot = until(&store, |s| interest_live(s, "tree")).await;
    assert_eq!(snapshot.agents.len(), 450);
    store.close();
}
