//! What a host says about its providers reaches the snapshot whole, bounded and in the order it was asked for.

use std::collections::VecDeque;
use std::sync::Arc;

use parking_lot::Mutex;
use prost::Message;
use tokio::sync::oneshot;
use tokio_stream::wrappers::ReceiverStream;

use super::helpers::{account_source, reference};
use crate::client::{AkortClient, Inbound, Rpc};
use crate::command::Command;
use crate::outbox::DeviceScope;
use crate::store::provider_rows::admit_scan;
use crate::store::{AkortStore, ProviderListing};
use crate::sync::{Collection, InterestSpec, SyncAction};
use crate::{ClientError, for_each_unary_rpc, v1};

type Page = v1::ListAccountSourcesResponse;
type Answer = Result<Page, ClientError>;

/// Answers account source pages from a script, in call order, and every other list with an empty page.
#[derive(Default)]
struct Host {
    answers: Mutex<VecDeque<oneshot::Receiver<Answer>>>,
    asked: Mutex<Vec<v1::ListAccountSourcesRequest>>,
}

impl Host {
    fn call<R: Message + Default + 'static>(&self, method: &str, request: Vec<u8>) -> Rpc<R> {
        if method != "list_account_sources" {
            return Box::pin(async { Ok(R::default()) });
        }
        let request = v1::ListAccountSourcesRequest::decode(request.as_slice()).unwrap();
        self.asked.lock().push(request);
        let answer = self.answers.lock().pop_front().expect("a scripted answer");
        Box::pin(async move {
            let page = answer.await.expect("answered")?;
            Ok(R::decode(page.encode_to_vec().as_slice()).unwrap())
        })
    }

    /// The next call waits until the returned sender answers it.
    fn hold(&self) -> oneshot::Sender<Answer> {
        let (tx, rx) = oneshot::channel();
        self.answers.lock().push_back(rx);
        tx
    }

    fn answer(&self, answer: Answer) {
        self.hold().send(answer).unwrap();
    }
}

struct HostClient(Arc<Host>);

macro_rules! impl_host_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for HostClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.0.call(stringify!($method), request.encode_to_vec())
                }
            )*)*

            fn sync_events(&self, _outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                Box::pin(async { Err(ClientError::Closed) })
            }
        }
    };
}
for_each_unary_rpc!(impl_host_client);

fn store() -> (AkortStore, Arc<Host>) {
    let host = Arc::new(Host::default());
    let scope = DeviceScope {
        environment_id: "env-local".into(),
        principal_id: "owner".into(),
        device_id: "dev".into(),
    };
    let store = AkortStore::new(Arc::new(HostClient(host.clone())), scope);
    (store, host)
}

fn provider(key: &str) -> v1::ProviderDescriptor {
    v1::ProviderDescriptor {
        provider_key: key.into(),
        harness_key: key.into(),
        label: key.into(),
        badge: Some(v1::ProviderBadge {
            letters: "Pr".into(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn page(providers: Vec<v1::ProviderDescriptor>) -> Page {
    Page {
        rows: vec![account_source("src-1", 1, 0)],
        providers,
        ..Default::default()
    }
}

fn more(mut page: Page) -> Page {
    page.page = Some(v1::PageInfo {
        has_more: true,
        next_page_token: "next".into(),
        ..Default::default()
    });
    page
}

fn not_served() -> ClientError {
    ClientError::IncompatibleProtocol("not served".into())
}

fn no_providers() -> ClientError {
    ClientError::IncompatibleProtocol("the host listed no providers".into())
}

fn denied() -> ClientError {
    ClientError::Unauthorized("owner only".into())
}

fn keys(store: &AkortStore) -> Vec<String> {
    let snapshot = store.snapshot();
    let rows = snapshot.provider_listing.providers().iter();
    rows.map(|row| row.provider_key.clone()).collect()
}

/// The listing that `rows` become, through the call a user makes.
async fn listing_of(rows: Vec<v1::ProviderDescriptor>) -> ProviderListing {
    let (store, host) = store();
    host.answer(Ok(page(rows)));
    store.refresh_account_sources().await.unwrap();
    store.snapshot().provider_listing.clone()
}

/// Loads the environment snapshot of an opened interest.
async fn load(store: &AkortStore) {
    let actions = {
        let mut state = store.inner.state.lock();
        state.table.subscribe(InterestSpec {
            interest_id: "routing".into(),
            collection: Collection::Routing,
            target: v1::Target::default(),
            filter: String::new(),
            page_size: 0,
        });
        let generation = state.table.generation("routing").unwrap();
        let ready = v1::SubscribeReady {
            interest_id: "routing".into(),
            generation,
            snapshot_cursor: 1,
            stream_epoch: "epoch-1".into(),
        };
        state.table.on_frame(v1::ServerFrame {
            frame: Some(v1::server_frame::Frame::Ready(ready)),
        })
    };
    let [
        SyncAction::LoadSnapshot {
            interest_id,
            generation,
            cut,
        },
    ] = &actions[..]
    else {
        panic!("expected one load, got {actions:?}");
    };
    let inner = store.inner.clone();
    inner
        .load_snapshot(interest_id.clone(), *generation, *cut)
        .await;
}

#[tokio::test]
async fn a_provider_listing_is_unloaded_until_a_refresh_brings_it() {
    let (store, host) = store();
    assert_eq!(store.snapshot().provider_listing, ProviderListing::Unloaded);
    host.answer(Ok(page(vec![provider("claude"), provider("codex")])));
    store.refresh_account_sources().await.unwrap();
    assert_eq!(keys(&store), ["claude", "codex"], "in the host's order");
    assert_eq!(store.snapshot().account_sources.len(), 1);
    assert!(!host.asked.lock()[0].scan_local_logins);
}

#[tokio::test]
async fn a_first_page_without_providers_fails_the_refresh() {
    let (store, host) = store();
    host.answer(Ok(page(vec![])));
    assert_eq!(store.refresh_account_sources().await, Err(no_providers()));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.provider_listing, ProviderListing::Unloaded);
    assert!(snapshot.account_sources.is_empty());
}

#[tokio::test]
async fn refused_provider_refreshes_show_why_and_still_fail() {
    for (error, shown) in [
        (not_served(), ProviderListing::Unloaded),
        (denied(), ProviderListing::Denied),
        (ClientError::Closed, ProviderListing::Unloaded),
    ] {
        let (store, host) = store();
        host.answer(Err(error.clone()));
        assert_eq!(store.refresh_account_sources().await, Err(error));
        assert_eq!(store.snapshot().provider_listing, shown);
    }
}

#[tokio::test]
async fn the_provider_listing_comes_with_the_snapshot_load() {
    let ready = ProviderListing::Ready {
        providers: vec![provider("claude")].into(),
        dropped: 0,
    };
    for (answer, shown, accounts) in [
        (Ok(page(vec![provider("claude")])), ready, 1),
        (Ok(page(vec![])), ProviderListing::Unloaded, 0),
        (Err(not_served()), ProviderListing::Unloaded, 0),
        (Err(denied()), ProviderListing::Denied, 0),
        (Err(ClientError::Closed), ProviderListing::Unloaded, 0),
    ] {
        let (store, host) = store();
        host.answer(answer);
        load(&store).await;
        let snapshot = store.snapshot();
        assert_eq!(snapshot.provider_listing, shown);
        assert_eq!(snapshot.account_sources.len(), accounts);
    }
}

#[tokio::test]
async fn malformed_providers_are_counted_and_never_look_like_a_missing_list() {
    let with = |change: fn(&mut v1::ProviderDescriptor)| {
        let mut row = provider("claude");
        change(&mut row);
        row
    };
    let badge = |change: fn(&mut v1::ProviderBadge)| {
        let mut row = provider("claude");
        change(row.badge.as_mut().unwrap());
        row
    };
    let malformed = vec![
        with(|row| row.provider_key.clear()),
        with(|row| row.provider_key = "Claude".into()),
        with(|row| row.provider_key = "a".repeat(65)),
        with(|row| row.harness_key = "a/b".into()),
        with(|row| row.label = "a".repeat(257)),
        with(|row| row.account_label = "a".repeat(257)),
        with(|row| row.subscription = "a".repeat(257)),
        with(|row| row.terminal_command = "a".repeat(257)),
        with(|row| row.badge = None),
        badge(|badge| badge.letters = "C".into()),
        badge(|badge| badge.letters = "Cla".into()),
        badge(|badge| badge.fill_rgb = 0x100_0000),
        badge(|badge| badge.edge_rgb = 0x100_0000),
        badge(|badge| badge.text_rgb = 0x100_0000),
    ];
    let dropped = malformed.len();
    let listing = listing_of(malformed).await;
    let providers = Arc::from([]);
    assert_eq!(listing, ProviderListing::Ready { providers, dropped });
}

#[tokio::test]
async fn provider_rows_at_their_limits_are_kept() {
    let mut row = provider(&"a".repeat(64));
    row.label = "é".repeat(128);
    row.login_blocker = "b".repeat(1024);
    row.badge = Some(v1::ProviderBadge {
        letters: "éÖ".into(),
        fill_rgb: 0xFF_FFFF,
        edge_rgb: 0xFF_FFFF,
        text_rgb: 0xFF_FFFF,
    });
    let listing = listing_of(vec![row.clone()]).await;
    assert_eq!(listing.providers(), [row]);
}

#[tokio::test]
async fn a_long_provider_login_blocker_is_cut_between_characters_and_the_row_kept() {
    let mut row = provider("claude");
    row.login_blocker = format!("{}é tail", "a".repeat(1023));
    let listing = listing_of(vec![row]).await;
    let ProviderListing::Ready { providers, dropped } = listing else {
        panic!("expected providers");
    };
    assert_eq!(dropped, 0);
    assert_eq!(providers[0].login_blocker, "a".repeat(1023));
}

#[tokio::test]
async fn duplicate_and_surplus_providers_are_dropped() {
    let mut rows = vec![provider("local-v1"), provider("local_v1")];
    rows.extend((0..40).map(|n| provider(&format!("p{n}"))));
    let ProviderListing::Ready { providers, dropped } = listing_of(rows).await else {
        panic!("expected providers");
    };
    assert_eq!((providers.len(), dropped), (32, 10));
    assert_eq!(providers[31].provider_key, "p30");
}

#[tokio::test]
async fn a_provider_is_found_by_either_key_and_either_local_spelling() {
    let mut local = provider("local_v1");
    local.harness_key = "local-v1".into();
    let mut served = provider("served");
    served.harness_key = "claude-code".into();
    let listing = listing_of(vec![served, local, provider("claude-code")]).await;
    let found = |key: &str| listing.find(key).map(|row| row.provider_key.as_str());
    assert_eq!(found("local-v1"), Some("local_v1"));
    assert_eq!(found("local_v1"), Some("local_v1"));
    assert_eq!(found("served"), Some("served"));
    assert_eq!(
        found("claude-code"),
        Some("claude-code"),
        "its own key wins"
    );
    assert_eq!(found("other"), None);
    assert_eq!(ProviderListing::Denied.find("served"), None);

    let listing = listing_of(vec![provider("local-v1")]).await;
    assert!(listing.find("local_v1").is_some() && listing.find("local-v1").is_some());
}

#[tokio::test]
async fn a_later_page_never_clears_the_providers() {
    let (store, host) = store();
    host.answer(Ok(more(page(vec![provider("claude")]))));
    host.answer(Ok(page(vec![])));
    store.refresh_account_sources().await.unwrap();
    assert_eq!(keys(&store), ["claude"]);

    for answer in [Ok(page(vec![])), Err(not_served()), Err(denied())] {
        host.answer(answer.clone());
        let listed = store.refresh_account_sources_from("next").await;
        assert_eq!(listed.is_ok(), answer.is_ok());
        assert_eq!(keys(&store), ["claude"]);
    }

    host.answer(Ok(more(page(vec![provider("codex")]))));
    host.answer(Err(denied()));
    assert_eq!(store.refresh_account_sources().await, Err(denied()));
    assert_eq!(keys(&store), ["codex"], "the first page has answered");
}

#[tokio::test]
async fn a_stale_reply_never_replaces_newer_providers() {
    for (stale, is_accepted) in [
        (Ok(page(vec![provider("old")])), true),
        (Ok(page(vec![])), false),
        (Err(denied()), false),
    ] {
        let (store, host) = store();
        let held = host.hold();
        let older = tokio::spawn(store.refresh_account_sources());
        tokio::task::yield_now().await;
        assert_eq!(host.asked.lock().len(), 1, "the older call is in flight");
        host.answer(Ok(page(vec![provider("new")])));
        store.scan_local_logins().await.unwrap();
        held.send(stale).unwrap();
        assert_eq!(older.await.unwrap().is_ok(), is_accepted);
        assert_eq!(keys(&store), ["new"]);
        let accounts = store.snapshot().account_sources.len();
        assert_eq!(accounts, usize::from(is_accepted), "a scan outdates no row");
    }
}

fn login(n: usize) -> v1::DetectedLogin {
    v1::DetectedLogin {
        provider_key: "claude".into(),
        source_path: format!("/home/user/.claude-{n}"),
        keys: vec![v1::DetectedLoginKey {
            key: format!("key-{n}"),
            strength: None,
        }],
    }
}

fn issue(reason: &str) -> v1::LocalLoginIssue {
    v1::LocalLoginIssue {
        provider_key: "claude".into(),
        source_path: "/home/user/.claude".into(),
        reason: reason.into(),
        uncopyable: false,
    }
}

#[tokio::test]
async fn a_provider_scan_brings_logins_and_descriptors_but_no_account_rows() {
    let (store, host) = store();
    let scan = v1::LocalLoginScan {
        logins: vec![login(1)],
        issues: vec![issue("unreadable")],
    };
    let mut answer = more(page(vec![provider("claude")]));
    answer.local_logins = Some(scan.clone());
    host.answer(Ok(answer));
    assert_eq!(store.scan_local_logins().await, Ok(Some(scan)));
    assert_eq!(keys(&store), ["claude"]);
    assert!(store.snapshot().account_sources.is_empty());
    let asked = host.asked.lock();
    assert_eq!(asked.len(), 1, "only the first page");
    assert!(asked[0].scan_local_logins);
    let window = asked[0].window.as_ref().unwrap();
    assert!(window.page.as_ref().unwrap().page_token.is_empty());
}

#[tokio::test]
async fn a_provider_scan_the_host_did_not_run_is_none() {
    let ready = Ok(page(vec![provider("claude")]));
    for (answer, expected) in [
        (ready, None),
        (Err(denied()), Some(ProviderListing::Denied)),
    ] {
        let (store, host) = store();
        host.answer(answer);
        assert_eq!(store.scan_local_logins().await, Ok(None));
        match expected {
            Some(listing) => assert_eq!(store.snapshot().provider_listing, listing),
            None => assert_eq!(keys(&store), ["claude"]),
        }
    }
    let mut empty = page(vec![]);
    empty.local_logins = Some(v1::LocalLoginScan::default());
    for (answer, error) in [
        (Ok(empty), no_providers()),
        (Err(not_served()), not_served()),
        (Err(ClientError::Closed), ClientError::Closed),
    ] {
        let (store, host) = store();
        host.answer(answer);
        assert_eq!(store.scan_local_logins().await, Err(error));
        assert_eq!(store.snapshot().provider_listing, ProviderListing::Unloaded);
    }
}

#[test]
fn a_provider_scan_within_its_bounds_is_unchanged() {
    let mut full = login(0);
    full.source_path = format!("/{}", "a".repeat(4095));
    full.keys = vec![full.keys[0].clone(); 16];
    let mut logins = vec![full];
    logins.extend((1..64).map(login));
    let mut issues = vec![issue(&"r".repeat(512)); 63];
    issues.push(v1::LocalLoginIssue {
        reason: "9 more were left out".into(),
        ..Default::default()
    });
    let scan = v1::LocalLoginScan { logins, issues };
    assert_eq!(admit_scan(scan.clone()), scan);
}

#[test]
fn a_provider_scan_over_its_bounds_says_how_much_is_missing() {
    let mut bad_key = login(1);
    bad_key.provider_key = "Not A Key".into();
    let mut long_path = login(2);
    long_path.source_path = "a".repeat(4097);
    let mut many_keys = login(3);
    many_keys.keys = vec![many_keys.keys[0].clone(); 17];
    let mut logins = vec![bad_key, long_path, many_keys];
    logins.extend((4..70).map(login));
    let mut bad_issue = issue("x");
    bad_issue.source_path = "a".repeat(4097);
    let long_reason = issue(&format!("{}é", "r".repeat(511)));
    let issues = vec![bad_issue, long_reason];

    let scan = admit_scan(v1::LocalLoginScan { logins, issues });
    assert_eq!(scan.logins.len(), 64);
    assert_eq!(scan.logins[0].keys.len(), 16);
    let [cut, missing] = &scan.issues[..] else {
        panic!("expected two issues, got {:?}", scan.issues);
    };
    assert_eq!(cut.reason, "r".repeat(511));
    // Two malformed logins, one with surplus keys, three over the limit, two issues.
    assert!(missing.reason.starts_with("8 "), "{}", missing.reason);
}

#[test]
fn a_provider_scan_keeps_the_summary_of_the_host_when_it_drops_issues() {
    let mut issues: Vec<_> = (0..69).map(|n| issue(&format!("issue {n}"))).collect();
    issues.push(issue("the host left out 5"));
    let logins = Vec::new();
    let scan = admit_scan(v1::LocalLoginScan { logins, issues });
    assert_eq!(scan.issues.len(), 64);
    assert_eq!(scan.issues[61].reason, "issue 61");
    assert_eq!(scan.issues[62].reason, "the host left out 5");
    assert!(scan.issues[63].reason.starts_with("7 "));
}

#[test]
fn an_import_source_path_is_checked_but_its_provider_is_left_to_the_daemon() {
    for harness_key in akort_proto::ACCOUNT_PROVIDERS {
        let source = v1::AccountSource {
            r#ref: reference("account_source", "acct", 1),
            kind: Some(v1::AccountSourceKind::Local as i32),
            refresh_owner: Some(v1::AccountRefreshOwner::LocalHarness as i32),
            harness_key: harness_key.into(),
            upstream_identity: "upstream".into(),
            generation: 1,
            ..Default::default()
        };
        let add = |path: &str| {
            let meta = Some(v1::CommandMeta::default());
            Command::add_account_source_with_import(meta, source.clone(), Some(path.into()))
        };
        add("/home/user/.cli").unwrap();
        assert!(add("relative").is_err() && add("/home/../etc").is_err());
    }
}
