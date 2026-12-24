//! Sessions for view tests that need a `DesktopSession` but no running host.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use akort_client::shadow::atlas::ENV_LOCAL;
use akort_client::{AkortStore, BackendMode, DeviceScope, connect};
use gpui::{AppContext as _, Entity, TestAppContext};

use crate::session::{DesktopSession, bootstrap_store};

pub(crate) mod scale;

/// `live` sessions have no shadow controls, so they probe the machine like a real one.
pub(crate) fn test_session(cx: &mut TestAppContext, live: bool) -> Entity<DesktopSession> {
    // No worker threads: the gpui test scheduler rejects wake-ups from other threads.
    let rt = Arc::new(
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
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

/// A fresh directory, removed again on drop.
pub(crate) struct TestDir(PathBuf);

impl TestDir {
    pub(crate) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("akort-gpui-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
