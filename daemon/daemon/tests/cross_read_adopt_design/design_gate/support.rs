// SPDX-License-Identifier: AGPL-3.0-only
//! A daemon over a workspace with designs, and the gate steps the tests take one by one.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_kernel::error::Rejection;
use akort_daemon_plan_engine::plan_engine::launch_ready;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
use akort_daemon_workspace::artifacts::staged::stage_artifact_blob;
use akort_daemon_workspace::design::gate::{
    AdmittedDesignAttachment, NativeBindingMeta, VerifiedDesign, attach_design_command,
};
use akort_daemon_workspace::design::source::RootedFs;
use akort_daemon_workspace::docs::{REPO_BINDING_KIND, bind_repo, bound_root};
use akort_daemon_workspace::harness::workspace::WorkspaceResolver;
use akort_design_host::{CapturedDesign, Companions, capture};
use akort_proto::v1;

use super::super::adopt_gate::{
    approve, gate_target, host, open_seeded_with_workspace, snapshot, ui_lane,
};
use crate::common::*;

/// A design the attach tests share, and what an edit makes of it.
pub(super) const PATH: &str = "design/screens/map.akd";
pub(super) const FILES: [(&str, &str); 2] = [
    ("design/akdesign.toml", "name = \"demo\"\n"),
    (PATH, "artboard \"Map\" id=\"home\" w=100 h=100 {\n}\n"),
];
pub(super) const EDITED: &str = "artboard \"Mop\" id=\"home\" w=100 h=100 {\n}\n";

pub(super) struct Workspace {
    pub(super) daemon: Arc<AkortDaemon>,
    pub(super) root: PathBuf,
    pub(super) dir: TestDir,
}

impl Workspace {
    pub(super) fn new(name: &str, files: &[(&str, &str)]) -> Self {
        let dir = TestDir::new(name);
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).expect("workspace");
        // A symlinked temp dir such as `/var` on macOS would be refused as a root.
        #[cfg(unix)]
        let root = std::fs::canonicalize(root).expect("canonical workspace");
        let daemon = open_seeded_with_workspace(&dir, &root);
        let workspace = Self { daemon, root, dir };
        for (path, content) in files {
            workspace.write(path, content);
        }
        workspace
    }

    /// Restarts the daemon on the same state, with the project's workspace at `root` or not configured.
    pub(super) fn restart(&mut self, root: Option<&Path>) {
        self.daemon.shutdown();
        let workspaces = root.map(|root| ("atlas-app+atlas-api".to_owned(), root.to_path_buf()));
        let resolver = WorkspaceResolver::new(workspaces).expect("resolver");
        let config = akort_daemon_runtime::daemon::DaemonConfig::new(self.dir.path().join("state"))
            .with_clock(clock())
            .with_workspaces(Arc::new(resolver));
        self.daemon = AkortDaemon::open(config).expect("reopen daemon");
    }

    pub(super) async fn bind_repo(&self, root: &Path) {
        let root = root.to_str().expect("utf-8").to_owned();
        host(&self.daemon, move |tx| {
            bind_repo(tx, ids::PROJECT_ATLAS, REPO_BINDING_KIND, &root, None)
        })
        .await
        .expect("bind repo");
    }

    pub(super) fn write(&self, path: &str, content: &str) {
        let path = self.root.join(path);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("folder");
        std::fs::write(path, content).expect("write");
    }

    pub(super) fn state_dir(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    /// What lies in the artifact store, by kind and sorted.
    pub(super) fn stored(&self) -> Vec<&'static str> {
        let folder = self.state_dir().join("artifacts").join("sha256");
        let entries = match std::fs::read_dir(folder) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => panic!("read the store: {error}"),
        };
        let mut kinds: Vec<_> = entries
            .map(|entry| {
                let name = entry.expect("entry").file_name();
                match name.to_str().expect("utf-8 name") {
                    name if name.starts_with(".claim-") => "claim",
                    name if name.starts_with(".stage-") => "data",
                    name if name.starts_with('.') => "temp",
                    _ => "blob",
                }
            })
            .collect();
        kinds.sort_unstable();
        kinds
    }

    /// Counts how often an attach opens the workspace from now on.
    pub(super) fn count_captures(&self) -> Arc<AtomicUsize> {
        let captures = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&captures);
        self.daemon.on_design_capture(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        captures
    }

    pub(super) fn attached(&self) -> i64 {
        count(&self.daemon, "SELECT COUNT(*) FROM design_approvals")
    }

    pub(super) fn receipts(&self) -> i64 {
        count(
            &self.daemon,
            "SELECT COUNT(*) FROM receipts WHERE method = 'AttachDesignRequest'",
        )
    }

    pub(super) fn capture(&self, path: &str) -> CapturedDesign {
        let fs = RootedFs::open(&self.root).expect("open workspace");
        capture(&fs, path, Companions::default()).expect("capture")
    }

    /// The writer's half of an attach: `captured` was admitted, and the files may have changed since.
    pub(super) async fn commit_attach(
        &self,
        lane: &str,
        path: &str,
        captured: &CapturedDesign,
    ) -> Result<(), Rejection> {
        let request = attach_request(lane, path, &captured.bundle.digest());
        let root = self.root.clone();
        let witness = captured.witness.clone();
        let bundle = captured.bundle.encode();
        let blob = stage_artifact_blob(&self.state_dir(), &bundle).expect("stage");
        host(&self.daemon, move |tx| {
            let binding = NativeBindingMeta {
                project_id: ids::PROJECT_ATLAS.to_owned(),
                root,
                repo_root: bound_root(tx.sql, ids::PROJECT_ATLAS).expect("bound root"),
                witness,
            };
            let admitted = AdmittedDesignAttachment {
                agent_id: None,
                fence: None,
                result: Ok(VerifiedDesign::Local {
                    binding: Box::new(binding),
                    blob,
                    bundle_bytes: bundle.len() as u64,
                }),
            };
            attach_design_command(tx, &request, admitted).map(|_| ())
        })
        .await
    }

    /// Approves the first attached revision of `lane`.
    pub(super) async fn approve(
        &self,
        lane: &str,
        captured: &CapturedDesign,
    ) -> Result<(), Rejection> {
        approve(&self.daemon, owner(), lane, 1, &captured.bundle.digest()).await
    }

    pub(super) async fn approved_lane(&self, lane: &str, path: &str, captured: &CapturedDesign) {
        ui_lane(&self.daemon, lane).await;
        self.commit_attach(lane, path, captured)
            .await
            .expect("attach");
        self.approve(lane, captured).await.expect("approve");
    }

    /// Runs everything that is ready, or `only` one lane; returns the nodes over the check budget.
    pub(super) async fn launch(&self, only: Option<&str>) -> Vec<String> {
        let request = run_request(only);
        host(&self.daemon, move |tx| {
            launch_ready(tx, &request).map(|(_, over_budget)| over_budget)
        })
        .await
        .expect("launch")
    }

    pub(super) fn is_running(&self, lane: &str) -> bool {
        snapshot(&self.daemon, lane).1
    }

    pub(super) async fn gate_state(&self, lane: &str) -> v1::DesignGateState {
        let gate = self
            .daemon
            .read_design_gate(&owner(), gate_target(lane))
            .await
            .expect("design gate");
        v1::DesignGateState::try_from(gate.state.expect("state")).expect("known state")
    }
}

pub(super) fn attach_request(lane: &str, path: &str, digest: &str) -> v1::AttachDesignRequest {
    v1::AttachDesignRequest {
        meta: meta(node(lane), 0),
        source: Some(v1::attach_design_request::Source::Path(path.to_owned())),
        content_digest: digest.to_owned(),
    }
}

pub(super) fn run_request(only: Option<&str>) -> v1::RunReadyRequest {
    v1::RunReadyRequest {
        meta: meta(mission(ids::MISSION_LIVE), 0),
        selection_ref: only.map(|lane| v1::Ref {
            kind: "plan_nodes".to_owned(),
            id: lane.to_owned(),
            ..Default::default()
        }),
    }
}
