//! Sessions for view tests that need a `DesktopSession` but no running host.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, InterestPhase, connect};
use gpui::{AppContext as _, Entity, TestAppContext};

use crate::session::{DesktopSession, bootstrap_store};

#[doc(hidden)]
pub mod scale;

/// A runtime that works only inside `block_on`: the gpui test scheduler rejects wake-ups from other threads.
#[doc(hidden)]
pub fn test_runtime() -> Arc<tokio::runtime::Runtime> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    Arc::new(runtime.expect("tokio runtime"))
}

/// `live` sessions have no shadow controls, so they probe the machine like a real one.
#[doc(hidden)]
pub fn test_session(cx: &mut TestAppContext, live: bool) -> Entity<DesktopSession> {
    let rt = test_runtime();
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.expect("shadow connects");
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.expect("store bootstraps");
        (store, connected.shadow, mission_id)
    });
    let shadow = shadow.filter(|_| !live);
    cx.new(|cx| DesktopSession::new(rt, store, shadow, "test", mission_id, false, cx))
}

/// A session with the shadow controls, together with its runtime and store.
#[doc(hidden)]
pub fn shadow_session(
    cx: &mut TestAppContext,
) -> (
    Arc<tokio::runtime::Runtime>,
    AkortStore,
    Entity<DesktopSession>,
) {
    let rt = test_runtime();
    let (store, shadow, mission_id) = rt.block_on(async {
        let connected = connect(BackendMode::Shadow).await.unwrap();
        let scope = DeviceScope {
            environment_id: ENV_LOCAL.to_owned(),
            principal_id: "owner-test".to_owned(),
            device_id: "desktop-local".to_owned(),
        };
        let store = AkortStore::new(connected.client.clone(), scope);
        let mission_id = bootstrap_store(&store).await.unwrap();
        (store, connected.shadow, mission_id)
    });
    let session = cx.new(|cx| {
        DesktopSession::new(
            rt.clone(),
            store.clone(),
            shadow,
            "shadow",
            mission_id,
            false,
            cx,
        )
    });
    (rt, store, session)
}

/// Lets the host work until `pred` holds.
#[doc(hidden)]
pub fn wait_until(
    cx: &mut TestAppContext,
    rt: &tokio::runtime::Runtime,
    session: &Entity<DesktopSession>,
    pred: impl Fn(&DesktopSession) -> bool,
) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let mut pass = 0u32;
    while !session.read_with(cx, |s, _| pred(s)) {
        assert!(std::time::Instant::now() < deadline, "condition not met");
        rt.block_on(async {
            for _ in 0..8 {
                tokio::task::yield_now().await;
            }
            if pass >= 32 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        });
        cx.run_until_parked();
        pass = pass.saturating_add(1);
    }
}

/// The session has the store's newest snapshot, and everything it opened there has loaded.
#[doc(hidden)]
pub fn interests_live(session: &DesktopSession) -> bool {
    let interests = &session.snapshot.interests;
    session.snapshot.revision == session.store.snapshot().revision
        && !interests.is_empty()
        && interests.iter().all(|i| i.phase == InterestPhase::Live)
}

/// Transcript interests the store really has open.
#[doc(hidden)]
pub fn open_transcripts(store: &AkortStore) -> usize {
    let snapshot = store.snapshot();
    let ids = snapshot.interests.iter().map(|status| &status.interest_id);
    ids.filter(|id| id.contains("transcript")).count()
}

/// A fresh directory, removed again on drop.
#[doc(hidden)]
pub struct TestDir(PathBuf);

impl TestDir {
    #[doc(hidden)]
    pub fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("akort-gpui-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    #[doc(hidden)]
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
