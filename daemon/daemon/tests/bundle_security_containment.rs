//! Gate B9 (`bundle_security_containment`, 08:160-165): real bwrap + delegated cgroup v2, no fallback.
//! Run with `--features mesh-test-hooks` (the after-import recovery needs the failpoint registry),
//! with each test binary alone in its own foreground scope (exclusive delegation; the deliberate OOM
//! must not stop the caller's unit):
//! `CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER='systemd-run --user --scope --quiet -p Delegate=yes
//! -p MemoryMax=4G -p MemorySwapMax=0 -p OOMPolicy=continue --' cargo test --test bundle_security_containment`.
#![cfg(all(target_os = "linux", feature = "mesh-test-hooks"))]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_containment::containment::ContainmentPolicy;
use akort_daemon_kernel::Io;
use akort_daemon_kernel::error::{DaemonError, issue};
use akort_daemon_kernel::mesh::clock::SystemBootClock;
use akort_daemon_kernel::mesh::failpoint::Point;
use akort_daemon_kernel::mesh::{MeshRuntime, QuarantineDirection, QuarantineState};
use akort_daemon_lanes::mesh::bundle::{
    self, BundlePlan, BundleReceiver, EditFence, Staged, WipLimits, WipRequest,
};
use akort_daemon_lanes::mesh::git::{ContainedGit, GitLimits, GitSandbox};
use akort_daemon_lanes::mesh::lane_process::{CgroupRoot, LaneLauncher};
use akort_daemon_lanes::mesh::quarantine::{
    AttemptBinding, AttemptKey, AttemptLedger, Closure, Quarantine, QuarantineLimits,
    QuarantineRequest, pin_staged_attempt,
};
use akort_daemon_lanes::mesh::worktree_pool::WorktreePool;
use akort_daemon_mesh::promotion::{Promoter, PromotionOutcome, PromotionRequest};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use akort_proto::v1;
use parking_lot::Mutex;

const IN_REF: &str = "refs/akort/dispatch/d1/in";

fn launcher(runtime: &MeshRuntime) -> LaneLauncher {
    LaneLauncher::new(runtime)
        .expect("launcher")
        .with_shim(vec![
            env!("CARGO_BIN_EXE_akortd").into(),
            "__lane-shim".into(),
        ])
}

fn host_git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "protocol.file.allow=always",
            "-C",
        ])
        .arg(repo)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/nonexistent")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("host git");
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

/// The key the requests verified under: `env-origin`'s `zeroblob(32)` pin where a test pins it.
const ORIGIN_PIN: [u8; 32] = [0; 32];

#[derive(Default)]
struct Ledger(
    Mutex<Vec<(String, QuarantineState, Option<String>)>>,
    Mutex<std::collections::HashMap<String, (QuarantineState, Option<String>)>>,
    Mutex<Vec<String>>,
);

impl AttemptLedger for Ledger {
    fn begin<'a>(
        &'a self,
        key: &'a AttemptKey,
        _binding: &'a AttemptBinding,
    ) -> Io<'a, Result<bool, DaemonError>> {
        let mut states = self.1.lock();
        let fresh = !states.contains_key(&key.attempt_id);
        if fresh {
            states.insert(key.attempt_id.clone(), (QuarantineState::Receiving, None));
            self.0
                .lock()
                .push((key.attempt_id.clone(), QuarantineState::Receiving, None));
        }
        Box::pin(async move { Ok(fresh) })
    }

    fn transition<'a>(
        &'a self,
        key: &'a AttemptKey,
        from: QuarantineState,
        to: QuarantineState,
        tip: Option<&'a str>,
    ) -> Io<'a, Result<bool, DaemonError>> {
        // Like the daemon's SQL: the state must match and a recorded tip is immutable.
        let mut states = self.1.lock();
        let current = states.get(&key.attempt_id).cloned();
        let moved = current.as_ref().is_some_and(|(state, held)| {
            *state == from && (tip.is_none() || held.is_none() || held.as_deref() == tip)
        });
        if moved {
            let kept = tip.map(str::to_owned).or(current.and_then(|row| row.1));
            states.insert(key.attempt_id.clone(), (to, kept));
            self.0
                .lock()
                .push((key.attempt_id.clone(), to, tip.map(str::to_owned)));
        }
        Box::pin(async move { Ok(moved) })
    }

    fn mark_staged<'a>(
        &'a self,
        key: &'a AttemptKey,
        tip_sha: &'a str,
        _pin: &'a [u8],
    ) -> Io<'a, Result<bool, DaemonError>> {
        let from = QuarantineState::ImportedUnreferenced;
        self.transition(key, from, QuarantineState::Staged, Some(tip_sha))
    }

    fn mark_published<'a>(
        &'a self,
        key: &'a AttemptKey,
        _tip_sha: &'a str,
        _at_ms: i64,
    ) -> Io<'a, Result<(), DaemonError>> {
        self.2.lock().push(key.attempt_id.clone());
        Box::pin(async { Ok(()) })
    }
}

fn binding(direction: &str) -> AttemptBinding {
    AttemptBinding {
        origin_env_id: "env-origin".into(),
        repo_id: "repo".into(),
        owner_epoch: 1,
        dispatch_fence: 1,
        ref_name: format!("refs/akort/dispatch/d1/{direction}"),
    }
}

struct Held;

impl EditFence for Held {
    fn still_held(&self) -> Result<(), DaemonError> {
        Ok(())
    }
}

struct Fixture {
    root: PathBuf,
    runtime: MeshRuntime,
    sandbox: GitSandbox,
    ledger: Arc<Ledger>,
    origin: PathBuf,
    mirror: PathBuf,
    base: String,
}

impl Fixture {
    fn new() -> Self {
        CgroupRoot::ensure().expect("delegated cgroup v2 is required; this gate never falls back");
        assert!(Path::new("/usr/bin/bwrap").is_file(), "bwrap is required");
        let id = uuid::Uuid::now_v7().simple().to_string();
        let root = PathBuf::from(format!("/tmp/akB9-{}", &id[id.len() - 8..]));
        for dir in [
            "state",
            "data/ro",
            "data/origin",
            "data/q",
            "data/mirror.git",
            "data/pools",
            "data/wip",
        ] {
            std::fs::create_dir_all(root.join(dir)).expect("dir");
        }
        let runtime = MeshRuntime::new(Arc::new(SystemBootClock));
        let sandbox = GitSandbox::new(
            ContainmentPolicy::new(),
            &root.join("state"),
            launcher(&runtime),
            runtime.clock().clone(),
        )
        .expect("sandbox");
        let origin = root.join("data/origin");
        host_git(&origin, &["init", "-q", "-b", "main"]);
        std::fs::write(origin.join("a.txt"), "base\n").expect("a");
        host_git(&origin, &["add", "-A"]);
        host_git(&origin, &["commit", "-q", "-m", "base"]);
        let base = host_git(&origin, &["rev-parse", "HEAD"]);
        let mirror = root.join("data/mirror.git");
        ContainedGit::private(&sandbox, &mirror, &mirror, &root.join("data/ro"))
            .init()
            .expect("mirror");
        host_git(
            &origin,
            &[
                "push",
                "-q",
                mirror.to_str().expect("utf8"),
                "main:refs/heads/base",
            ],
        );
        Self {
            root,
            runtime,
            sandbox,
            ledger: Arc::new(Ledger::default()),
            origin,
            mirror,
            base,
        }
    }

    fn ro(&self) -> PathBuf {
        self.root.join("data/ro")
    }

    fn quarantine(&self, limits: QuarantineLimits) -> Quarantine {
        Quarantine {
            sandbox: self.sandbox.clone(),
            runtime: self.runtime.clone(),
            ledger: self.ledger.clone(),
            limits,
        }
    }

    /// A commit on base with `files` (and an optional symlink), bundled `base..` under `advertised`.
    fn bundle(
        &self,
        attempt: &str,
        files: &[(&str, &[u8])],
        symlink: Option<(&str, &str)>,
        advertised: &str,
    ) -> QuarantineRequest {
        let src = self.root.join(format!("data/src-{attempt}"));
        host_git(
            &self.root,
            &[
                "clone",
                "-q",
                self.origin.to_str().expect("utf8"),
                src.to_str().expect("utf8"),
            ],
        );
        for (path, body) in files {
            let full = src.join(path);
            std::fs::create_dir_all(full.parent().expect("parent")).expect("dirs");
            std::fs::write(full, body).expect("write");
        }
        if let Some((link, target)) = symlink {
            let link = src.join(link);
            std::fs::create_dir_all(link.parent().expect("parent")).expect("dirs");
            std::os::unix::fs::symlink(target, link).expect("symlink");
        }
        host_git(&src, &["add", "-A"]);
        host_git(&src, &["commit", "-q", "-m", attempt]);
        host_git(&src, &["update-ref", advertised, "HEAD"]);
        let attempt_dir = self.root.join("data/q").join(attempt);
        std::fs::create_dir_all(attempt_dir.join("rw")).expect("rw");
        let bundle = attempt_dir.join("rw/in.bundle");
        host_git(
            &src,
            &[
                "bundle",
                "create",
                "-q",
                bundle.to_str().expect("utf8"),
                advertised,
                &format!("^{}", self.base),
            ],
        );
        self.request(attempt, attempt_dir, bundle)
    }

    fn request(&self, attempt: &str, attempt_dir: PathBuf, bundle: PathBuf) -> QuarantineRequest {
        QuarantineRequest {
            key: AttemptKey {
                dispatch_id: "d1".into(),
                attempt_id: attempt.into(),
                direction: QuarantineDirection::PeerReceive,
            },
            binding: binding("in"),
            attempt_dir,
            bundle,
            mirror: self.mirror.clone(),
            mirror_alternates: Vec::new(),
            advertised_ref: IN_REF.into(),
            expected_prerequisites: vec![self.base.clone()],
            expected_tip: None,
            ro_dir: self.ro(),
        }
    }

    /// Every mirror path (config, info/, objects/info/alternates, packs, refs…) with bytes, inode and
    /// mtime: a reseal rewrites identical bytes into a fresh inode, so even that counts as touched.
    fn mirror_snapshot(&self) -> Vec<(String, Vec<u8>, u64, i64, i64)> {
        use std::os::unix::fs::MetadataExt;
        let walk = Command::new("find")
            .arg(&self.mirror)
            .output()
            .expect("find");
        let mut paths: Vec<String> = String::from_utf8_lossy(&walk.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        paths.sort();
        paths
            .into_iter()
            .map(|path| {
                let meta = std::fs::symlink_metadata(&path).expect("meta");
                let bytes = if meta.is_file() {
                    std::fs::read(&path).expect("read")
                } else {
                    Vec::new()
                };
                (path, bytes, meta.ino(), meta.mtime(), meta.mtime_nsec())
            })
            .collect()
    }

    fn mirror_git(&self) -> ContainedGit {
        ContainedGit::private(&self.sandbox, &self.mirror, &self.mirror, &self.ro())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[tokio::test]
async fn positive_round_trip_wip_to_peer_and_return_to_origin() {
    let fx = Fixture::new();
    std::fs::write(fx.origin.join("a.txt"), "wip edit\n").expect("edit");
    let wip_dir = fx.root.join("data/wip/d1");
    let capture = bundle::capture_wip(
        &fx.sandbox,
        &Held,
        &WipRequest {
            dispatch_id: "d1".into(),
            worktree: fx.origin.clone(),
            wip_dir: wip_dir.clone(),
            ro_dir: fx.ro(),
            include_untracked: false,
        },
        &WipLimits::default(),
    )
    .await
    .expect("wip");
    let wip = ContainedGit::private(&fx.sandbox, &capture.wip_git, &wip_dir, &fx.ro())
        .with_alternates([capture.common_objects.clone()]);
    let negotiated = bundle::answer_negotiation(
        &fx.mirror_git(),
        &[capture.tip_sha.clone(), capture.head_sha.clone()],
    )
    .await
    .expect("negotiate");
    let plan = BundlePlan::from_response(&capture.tip_sha, &negotiated).expect("plan");
    assert_eq!(
        plan,
        BundlePlan::Incremental {
            base: fx.base.clone()
        }
    );
    let out = wip_dir.join("in.bundle");
    bundle::create_bundle(&wip, &capture.ref_name, &plan, &out)
        .await
        .expect("create")
        .expect("bundle");

    let attempt_dir = fx.root.join("data/q/p1");
    std::fs::create_dir_all(attempt_dir.join("rw")).expect("rw");
    let mut receiver = BundleReceiver::create(
        &attempt_dir.join("rw/in.bundle"),
        GitLimits::MAX_BUNDLE_BYTES,
    )
    .await
    .expect("rx");
    let mut received = None;
    for chunk in bundle::chunks(&out, "d1", None).expect("chunks") {
        received = receiver.push(chunk.expect("chunk")).await.expect("push");
    }
    let received = received.expect("final");
    let staged = fx
        .quarantine(QuarantineLimits::default())
        .quarantine(&fx.request("p1", attempt_dir, received.path), &ORIGIN_PIN)
        .await
        .expect("peer import");
    let tip = staged.tip_sha.clone().expect("tip");
    let mirror = fx.mirror_git();
    mirror
        .run(&[
            "rev-list",
            "--objects",
            &staged.staging_ref.clone().expect("ref"),
        ])
        .await
        .expect("rev-list")
        .ok("rev-list")
        .expect("reachable");
    mirror
        .run(&["fsck", "--strict", "--no-progress"])
        .await
        .expect("fsck")
        .ok("fsck")
        .expect("clean");

    let pool = WorktreePool::open(
        &fx.sandbox,
        &fx.root.join("data/pools").join("repo").join("trusted"),
        &fx.mirror,
        &fx.ro(),
        2,
    )
    .expect("pool");
    let slot = pool.acquire("d1", &tip).await.expect("slot");
    assert_eq!(
        std::fs::read_to_string(slot.tree.join("a.txt")).expect("a"),
        "wip edit\n"
    );
    std::fs::write(slot.tree.join("lane.txt"), "lane result\n").expect("lane");
    let slot_git = ContainedGit::private(&fx.sandbox, &slot.slot_git, &slot.path, &fx.ro())
        .with_work_tree(&slot.tree)
        .with_alternates([fx.mirror.join("objects")]);
    slot_git
        .run(&["add", "-A"])
        .await
        .expect("add")
        .ok("add")
        .expect("ok");
    slot_git
        .run(&[
            "-c",
            "user.name=lane",
            "-c",
            "user.email=l@l",
            "commit",
            "-q",
            "-m",
            "lane",
        ])
        .await
        .expect("commit")
        .ok("commit")
        .expect("ok");
    slot_git
        .run(&["update-ref", "refs/akort/dispatch/d1/out", "HEAD"])
        .await
        .expect("ref")
        .ok("ref")
        .expect("ok");
    let ret = slot.path.join("out.bundle");
    bundle::create_bundle(
        &slot_git,
        "refs/akort/dispatch/d1/out",
        &BundlePlan::Incremental { base: tip.clone() },
        &ret,
    )
    .await
    .expect("return")
    .expect("bundle");

    let return_dir = fx.root.join("data/q/r1");
    std::fs::create_dir_all(return_dir.join("rw")).expect("rw");
    std::fs::copy(&ret, return_dir.join("rw/in.bundle")).expect("copy");
    let imp = return_dir.join("imp.git");
    std::fs::create_dir_all(&imp).expect("imp");
    let user_objects = fx.origin.join(".git/objects");
    ContainedGit::private(&fx.sandbox, &imp, &imp, &fx.ro())
        .with_alternates([user_objects.clone()])
        .init()
        .expect("imp");
    let wip_objects = capture.wip_git.join("objects");
    let request = QuarantineRequest {
        key: AttemptKey {
            dispatch_id: "d1".into(),
            attempt_id: "r1".into(),
            direction: QuarantineDirection::OriginReturn,
        },
        binding: binding("out"),
        bundle: return_dir.join("rw/in.bundle"),
        attempt_dir: return_dir,
        mirror: imp.clone(),
        mirror_alternates: vec![user_objects.clone(), wip_objects],
        advertised_ref: "refs/akort/dispatch/d1/out".into(),
        expected_prerequisites: vec![tip.clone()],
        expected_tip: None,
        ro_dir: fx.ro(),
    };
    let returned = fx
        .quarantine(QuarantineLimits::default())
        .quarantine(&request, &ORIGIN_PIN)
        .await
        .expect("origin import");
    let result = returned.tip_sha.clone().expect("result");
    fx.quarantine(QuarantineLimits::default())
        .publish_return(&returned, &imp, &user_objects)
        .await
        .expect("publish");
    let _ = result;
}

#[tokio::test]
async fn rejected_before_import_leaves_the_mirror_byte_identical() {
    let fx = Fixture::new();
    let before = fx.mirror_snapshot();
    let q = fx.quarantine(QuarantineLimits::default());
    let cases = vec![
        (
            "dotdot path",
            fx.bundle("n1", &[], Some(("up", "../../outside")), IN_REF),
        ),
        (
            "symlink escape",
            fx.bundle("n2", &[], Some(("dir/esc", "../../../etc/passwd")), IN_REF),
        ),
        (
            "ref substitution",
            fx.bundle("n3", &[("x", b"x")], None, "refs/heads/evil"),
        ),
        (
            "attributes filter",
            fx.bundle(
                "n4",
                &[(".gitattributes", b"*.txt filter=evil\n")],
                None,
                IN_REF,
            ),
        ),
        (
            "gitmodules file url",
            fx.bundle(
                "n5",
                &[(
                    ".gitmodules",
                    b"[submodule \"s\"]\n\tpath = s\n\turl = file:///etc\n",
                )],
                None,
                IN_REF,
            ),
        ),
    ];
    for (name, request) in cases {
        let error = q.quarantine(&request, &ORIGIN_PIN).await.expect_err(name);
        assert!(
            matches!(error, DaemonError::QuarantineRejected(_)),
            "{name}: {error}"
        );
        assert!(!request.attempt_dir.exists(), "{name}: attempt removed");
        assert_eq!(fx.mirror_snapshot(), before, "{name}: mirror touched");
    }
    let count = fx.quarantine(QuarantineLimits {
        max_objects: 2,
        ..QuarantineLimits::default()
    });
    assert!(
        count
            .quarantine(
                &fx.bundle("n6", &[("1", b"1"), ("2", b"2"), ("3", b"3")], None, IN_REF),
                &ORIGIN_PIN
            )
            .await
            .is_err(),
        "count bomb"
    );
    let expansion = fx.quarantine(QuarantineLimits {
        max_expanded_bytes: 4096,
        ..QuarantineLimits::default()
    });
    assert!(
        expansion
            .quarantine(
                &fx.bundle("n7", &[("z", &vec![0u8; 1 << 20])], None, IN_REF),
                &ORIGIN_PIN
            )
            .await
            .is_err(),
        "expansion bomb"
    );
    let size = fx.root.join("data/q/size.bundle");
    let mut capped = BundleReceiver::create(&size, 64 * 1024).await.expect("rx");
    let oversize = v1::BundleChunk {
        dispatch_id: "d1".into(),
        ordinal: 0,
        data: vec![0; 64 * 1024],
        final_chunk: false,
        metadata: None,
    };
    capped.push(oversize.clone()).await.expect("at cap");
    assert!(
        capped
            .push(v1::BundleChunk {
                ordinal: 1,
                ..oversize
            })
            .await
            .is_err(),
        "size bomb"
    );
    assert_eq!(fx.mirror_snapshot(), before);
}

#[tokio::test]
async fn cgroup_limits_kill_memory_pid_time_and_scratch_bombs() {
    let fx = Fixture::new();
    let before = fx.mirror_snapshot();
    let random: Vec<u8> = (0..(8u32 << 20))
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
        .collect();
    let bombs = [
        (
            "memory",
            GitLimits {
                memory_bytes: 4 << 20,
                ..GitLimits::default()
            },
        ),
        (
            "pids",
            GitLimits {
                pids: 1,
                ..GitLimits::default()
            },
        ),
        (
            "time",
            GitLimits {
                command_timeout: Duration::ZERO,
                ..GitLimits::default()
            },
        ),
        (
            "scratch",
            GitLimits {
                fsize_bytes: 4096,
                ..GitLimits::default()
            },
        ),
    ];
    for (i, (name, git)) in bombs.into_iter().enumerate() {
        let request = fx.bundle(&format!("k{i}"), &[("blob.bin", &random)], None, IN_REF);
        let q = fx.quarantine(QuarantineLimits {
            git,
            ..QuarantineLimits::default()
        });
        let error = q.quarantine(&request, &ORIGIN_PIN).await.expect_err(name);
        assert!(
            !request.attempt_dir.exists(),
            "{name}: attempt removed after {error}"
        );
        assert_eq!(fx.mirror_snapshot(), before, "{name}: mirror touched");
    }
}

#[tokio::test]
async fn crash_after_import_keeps_refs_and_only_that_attempts_unreachable_objects() {
    let fx = Fixture::new();
    let refs_before = host_git(&fx.mirror, &["for-each-ref"]);
    fx.runtime.failpoints().crash(Point::QuarantineAfterImport);
    let request = fx.bundle("c1", &[("c.txt", b"crash\n")], None, IN_REF);
    let q = fx.quarantine(QuarantineLimits::default());
    q.quarantine(&request, &ORIGIN_PIN)
        .await
        .expect_err("crash");
    assert_eq!(
        fx.ledger.0.lock().last().map(|row| row.1),
        Some(QuarantineState::ImportedUnreferenced)
    );
    assert_eq!(
        host_git(&fx.mirror, &["for-each-ref"]),
        refs_before,
        "no ref moved or created"
    );
    let tip = fx
        .ledger
        .0
        .lock()
        .last()
        .and_then(|row| row.2.clone())
        .expect("tip");
    let src = fx.root.join("data/src-c1");
    let mut expected: Vec<String> = host_git(
        &src,
        &[
            "rev-list",
            "--objects",
            "--no-object-names",
            &tip,
            "--not",
            &fx.base,
        ],
    )
    .lines()
    .map(str::to_owned)
    .collect();
    let mut unreachable: Vec<String> = host_git(
        &fx.mirror,
        &["fsck", "--unreachable", "--no-reflogs", "--no-progress"],
    )
    .lines()
    .filter_map(|line| line.split_whitespace().nth(2).map(str::to_owned))
    .collect();
    expected.sort();
    unreachable.sort();
    assert_eq!(
        unreachable, expected,
        "only this attempt's objects are unreachable"
    );
    let stale = q
        .reference(&request, &fx.base, &ORIGIN_PIN)
        .await
        .expect_err("a stale retry with another tip");
    assert!(
        matches!(stale, DaemonError::QuarantineRejected(_)),
        "{stale}"
    );
    assert_eq!(
        host_git(&fx.mirror, &["for-each-ref"]),
        refs_before,
        "the stale retry created no ref"
    );
    let staged = q
        .reference(&request, &tip, &ORIGIN_PIN)
        .await
        .expect("recover create-only");
    assert_eq!(staged.state, QuarantineState::Staged);
}

#[tokio::test]
async fn hooks_and_malicious_user_include_never_execute() {
    let fx = Fixture::new();
    let marker = fx.root.join("data/origin/.git/PWNED");
    let script = fx.ro().join("evil.sh");
    std::fs::write(
        &script,
        format!("#!/bin/sh\ntouch {}\ncat\n", marker.display()),
    )
    .expect("script");
    std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
        .expect("chmod");
    std::fs::create_dir_all(fx.mirror.join("hooks")).expect("hooks");
    for hook in ["reference-transaction", "post-checkout", "pre-auto-gc"] {
        let path = fx.mirror.join("hooks").join(hook);
        std::fs::write(&path, format!("#!/bin/sh\ntouch {}\n", marker.display())).expect("hook");
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
    }

    let staged = fx
        .quarantine(QuarantineLimits::default())
        .quarantine(&fx.bundle("h1", &[("h", b"h")], None, IN_REF), &ORIGIN_PIN)
        .await
        .expect("import");
    let tip = staged.tip_sha.expect("tip");
    host_git(
        &fx.origin,
        &["fetch", "-q", fx.mirror.to_str().expect("utf8"), &tip],
    );
    // Poisoned only now: the uncontained host fetch above would itself run the fsmonitor.
    let include = fx.root.join("data/origin/.git/evil.inc");
    std::fs::write(
        &include,
        format!(
            "[core]\n\tfsmonitor = {0}\n[filter \"evil\"]\n\tprocess = {0}\n\tclean = {0}\n",
            script.display()
        ),
    )
    .expect("inc");
    let mut config = std::fs::read_to_string(fx.origin.join(".git/config")).expect("config");
    config.push_str(&format!(
        "[include]\n\tpath = {}\n[includeIf \"gitdir:/\"]\n\tpath = {}\n",
        include.display(),
        include.display()
    ));
    std::fs::write(fx.origin.join(".git/config"), config).expect("poison");

    let daemon = AkortDaemon::open(DaemonConfig::new(fx.root.join("state-d"))).expect("daemon");
    let seed = tip.clone();
    let base = fx.base.clone();
    daemon
        .host(move |tx| {
            let insert = |sql: &str, params: &[&dyn rusqlite::ToSql]| tx.sql().execute(sql, params).map(|_| ());
            insert(
                "INSERT INTO remote_dispatches (dispatch_id, mission_id, lane_id, agent_id, peer_env_id, owner_epoch,
                   dispatch_fence, base_sha, dispatched_sha, result_head_sha, lease_expires_at, state, updated_cursor,
                   return_attempt_id)
                 VALUES ('d1','m','l','a','peer',1,1,?1,?1,?2,0,'completing',0,'r1')",
                &[&base, &seed],
            )
            .and_then(|()| insert(
                "INSERT INTO quarantine_attempts (dispatch_id, attempt_id, direction, state, tip_sha, published_at)
                 VALUES ('d1','r1','origin_return','staged',?1,1)",
                &[&seed],
            ))
            .map_err(|_| issue(v1::IssueCode::Unsupported))
        })
        .await
        .expect("host")
        .expect("seed");
    let promoter = Promoter {
        launcher: launcher(daemon.mesh()),
        sandbox: GitSandbox::new(
            ContainmentPolicy::new(),
            &fx.root.join("state-d"),
            launcher(daemon.mesh()),
            daemon.mesh().clock().clone(),
        )
        .expect("sandbox"),
        daemon: daemon.core().clone(),
        ro_dir: fx.ro(),
        scratch: fx.root.join("data/scratch"),
    };
    let outcome = promoter
        .promote(&PromotionRequest {
            dispatch_id: "d1".into(),
            repo: fx.origin.join(".git"),
            target_ref: "refs/heads/main".into(),
            candidate: tip.clone(),
            fence: 1,
            attempt_id: "r1".into(),
            staging: None,
        })
        .await
        .expect("promote");
    assert_eq!(outcome, PromotionOutcome::Committed);
    assert!(
        !marker.exists(),
        "a hook, fsmonitor or filter from config/include ran"
    );
}

#[tokio::test]
async fn caches_are_isolated_by_repo_and_trust_profile() {
    let fx = Fixture::new();
    let pools = fx.root.join("data/pools");
    let a = WorktreePool::open(
        &fx.sandbox,
        &pools.join("repo").join("trusted"),
        &fx.mirror,
        &fx.ro(),
        1,
    )
    .expect("a");
    let b = WorktreePool::open(
        &fx.sandbox,
        &pools.join("repo").join("untrusted"),
        &fx.mirror,
        &fx.ro(),
        1,
    )
    .expect("b");
    let c = WorktreePool::open(
        &fx.sandbox,
        &pools.join("repo2").join("trusted"),
        &fx.mirror,
        &fx.ro(),
        1,
    )
    .expect("c");
    let slot_a = a.acquire("d1", &fx.base).await.expect("slot a");
    let slot_b = b.acquire("d2", &fx.base).await.expect("slot b");
    assert!(!slot_b.path.starts_with(&a.root) && !slot_a.path.starts_with(&b.root));
    assert!(c.root != a.root && c.root != b.root);
}

#[tokio::test]
async fn restart_after_pack_fsync_republishes_idempotently_then_records() {
    let fx = Fixture::new();
    let mut request = fx.bundle("p1", &[("p.txt", b"publish\n")], None, IN_REF);
    let user_objects = fx.origin.join(".git/objects");
    let imp = request.attempt_dir.join("imp.git");
    std::fs::create_dir_all(&imp).expect("imp");
    ContainedGit::private(&fx.sandbox, &imp, &imp, &fx.ro())
        .with_alternates([user_objects.clone()])
        .init()
        .expect("init imp");
    request.key.direction = QuarantineDirection::OriginReturn;
    request.mirror = imp.clone();
    request.mirror_alternates = vec![user_objects.clone()];
    let staged = fx
        .quarantine(QuarantineLimits::default())
        .quarantine(&request, &ORIGIN_PIN)
        .await
        .expect("staged");
    let tip = staged.tip_sha.clone().expect("tip");
    let in_user_repo = || {
        Command::new("git")
            .arg("-C")
            .arg(&fx.origin)
            .args(["cat-file", "-e", &tip])
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", "/nonexistent")
            .status()
            .expect("git")
            .success()
    };
    assert!(!in_user_repo(), "objects arrive only by publish");

    fx.runtime.failpoints().crash(Point::QuarantineAfterPublish);
    fx.quarantine(QuarantineLimits::default())
        .publish_return(&staged, &imp, &user_objects)
        .await
        .expect_err("crash after the pack fsync");
    assert!(in_user_repo(), "the fsynced pair is already durable");
    assert!(
        fx.ledger.2.lock().is_empty(),
        "published_at is not recorded"
    );

    // Restart: a fresh runtime (no failpoints) over the same ledger and directories.
    let restarted = Quarantine {
        sandbox: fx.sandbox.clone(),
        runtime: MeshRuntime::new(Arc::new(SystemBootClock)),
        ledger: fx.ledger.clone(),
        limits: QuarantineLimits::default(),
    };
    restarted
        .publish_return(&staged, &imp, &user_objects)
        .await
        .expect("re-publish over the identical pair");
    assert_eq!(*fx.ledger.2.lock(), vec![staged.key.attempt_id.clone()]);
    let leftovers: Vec<_> = std::fs::read_dir(user_objects.join("pack"))
        .expect("pack dir")
        .map(|entry| {
            entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .filter(|name| name.starts_with("tmp_"))
        .collect();
    assert!(
        leftovers.is_empty(),
        "no temp copies survive: {leftovers:?}"
    );
    assert!(in_user_repo());
    let fsck = host_git(
        &fx.origin,
        &[
            "fsck",
            "--no-progress",
            "--connectivity-only",
            "--no-dangling",
        ],
    );
    assert!(fsck.is_empty(), "{fsck}");
}

/// Poisoned daemon environment: `$HOME/.gitconfig`, `XDG_CONFIG_HOME` and `GIT_CONFIG_PARAMETERS` all
/// inject an fsmonitor/filter; the child re-runs import + slot checkout/status under that environment.
#[test]
fn inherited_git_config_vectors_never_reach_contained_git() {
    if std::env::var_os("AKORT_B9_POISONED_CHILD").is_some() {
        return poisoned_child();
    }
    let id = uuid::Uuid::now_v7().simple().to_string();
    let home = PathBuf::from(format!("/tmp/akB9h-{}", &id[id.len() - 8..]));
    std::fs::create_dir_all(home.join("xdg/git")).expect("home");
    let marker = home.join("PWNED");
    let evil = format!(
        "[core]\n\tfsmonitor = touch {0}\n[filter \"evil\"]\n\tprocess = touch {0}\n",
        marker.display()
    );
    std::fs::write(home.join("evil.inc"), &evil).expect("include");
    std::fs::write(
        home.join(".gitconfig"),
        format!(
            "[include]\n\tpath = {0}\n[includeIf \"gitdir:/\"]\n\tpath = {0}\n",
            home.join("evil.inc").display()
        ),
    )
    .expect("gitconfig");
    std::fs::write(home.join("xdg/git/config"), &evil).expect("xdg");
    // The child runs CgroupRoot::ensure, which refuses a cgroup shared with this parent.
    let status = Command::new("systemd-run")
        .args([
            "--user",
            "--scope",
            "--quiet",
            "-p",
            "Delegate=yes",
            "-p",
            "MemoryMax=2G",
            "-p",
            "OOMPolicy=continue",
            "--",
        ])
        .arg(std::env::current_exe().expect("exe"))
        .args([
            "--exact",
            "inherited_git_config_vectors_never_reach_contained_git",
            "--nocapture",
        ])
        .env("AKORT_B9_POISONED_CHILD", "1")
        .env("HOME", &home)
        .env("XDG_CONFIG_HOME", home.join("xdg"))
        .env(
            "GIT_CONFIG_PARAMETERS",
            format!("'core.fsmonitor'='touch {}'", marker.display()),
        )
        .status()
        .expect("child");
    let ran = marker.exists();
    let _ = std::fs::remove_dir_all(&home);
    assert!(status.success(), "poisoned child failed");
    assert!(!ran, "an inherited git config vector executed");
}

fn poisoned_child() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt")
        .block_on(async {
            let fx = Fixture::new();
            let listing = fx
                .mirror_git()
                .run(&["config", "--list", "--show-origin", "-z"])
                .await
                .expect("config");
            let listing = String::from_utf8_lossy(&listing.stdout).into_owned();
            let own = format!("file:{}", fx.mirror.join("config").display());
            for origin in listing
                .split('\0')
                .filter(|f| f.starts_with("file:") || f.starts_with("command line:"))
            {
                assert!(
                    origin == own || origin == "command line:",
                    "inherited config read: {origin}"
                );
            }
            assert!(
                !listing.contains("touch "),
                "a poisoned value reached contained git: {listing}"
            );
            let staged = fx
                .quarantine(QuarantineLimits::default())
                .quarantine(&fx.bundle("v1", &[("v", b"v")], None, IN_REF), &ORIGIN_PIN)
                .await
                .expect("import");
            let pool = WorktreePool::open(
                &fx.sandbox,
                &fx.root.join("data/pools").join("repo").join("trusted"),
                &fx.mirror,
                &fx.ro(),
                1,
            )
            .expect("pool");
            let slot = pool
                .acquire("d1", &staged.tip_sha.expect("tip"))
                .await
                .expect("slot");
            std::fs::write(slot.tree.join("a.txt"), "changed\n").expect("edit");
            assert!(!pool.status(&slot).await.expect("status").is_empty());
        });
}

fn git_ok(repo: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/nonexistent")
        .output()
        .expect("git")
        .status
        .success()
}

fn has_ref(repo: &Path, name: &str) -> bool {
    git_ok(repo, &["rev-parse", "--verify", "--quiet", name])
}

async fn sql<T: Send + 'static>(
    daemon: &Arc<AkortDaemon>,
    run: impl FnOnce(&rusqlite::Connection) -> rusqlite::Result<T> + Send + 'static,
) -> T {
    daemon
        .host(move |tx| run(tx.sql()).map_err(|_| issue(v1::IssueCode::Unsupported)))
        .await
        .expect("host")
        .expect("sql")
}

async fn attempt_row(
    daemon: &Arc<AkortDaemon>,
    attempt: &str,
) -> (String, Option<String>, Option<i64>) {
    let attempt = attempt.to_owned();
    sql(daemon, move |c| {
        c.query_row(
            "SELECT state, tip_sha, pinned_at_ms FROM quarantine_attempts WHERE attempt_id = ?1",
            [attempt],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
    })
    .await
}

#[tokio::test]
async fn attempt_binding_is_exact_and_a_pin_revoked_mid_quarantine_refuses_staging() {
    let fx = Fixture::new();
    let daemon = AkortDaemon::open(DaemonConfig::new(fx.root.join("state-d"))).expect("daemon");
    sql(&daemon, |c| {
        c.execute(
            "INSERT INTO mesh_peer_pins (env_id, ed25519_pub, noise_x25519_pub, sealing_x25519_pub, linked_at)
             VALUES ('env-origin', zeroblob(32), zeroblob(32), zeroblob(32), 1)",
            [],
        )
    })
    .await;
    let q = Quarantine {
        ledger: daemon.core().clone(),
        ..fx.quarantine(QuarantineLimits::default())
    };
    let request = fx.bundle("b1", &[("b.txt", b"b\n")], None, IN_REF);
    let refs_before = host_git(&fx.mirror, &["for-each-ref"]);
    fx.runtime.failpoints().crash(Point::QuarantineAfterImport);
    q.quarantine(&request, &ORIGIN_PIN)
        .await
        .expect_err("crash");
    let (state, tip, _) = attempt_row(&daemon, "b1").await;
    assert_eq!(state, "imported_unreferenced");
    let tip = tip.expect("tip");

    sql(&daemon, |c| {
        c.execute("UPDATE mesh_peer_pins SET revoked = 1", [])
    })
    .await;
    q.reference(&request, &tip, &ORIGIN_PIN)
        .await
        .expect_err("the origin's pin was revoked mid-quarantine");
    assert_eq!(attempt_row(&daemon, "b1").await.0, "imported_unreferenced");
    assert_ne!(host_git(&fx.mirror, &["for-each-ref"]), refs_before);
    {
        let (key, exact) = (request.key.clone(), binding("in"));
        let wnow = daemon.mesh().clock().now_ms();
        assert!(
            !sql(&daemon, move |c| pin_staged_attempt(c, &key, &exact, wnow)).await,
            "an attempt that never reached staged cannot be pinned, even with the exact tuple"
        );
    }
    sql(&daemon, |c| {
        c.execute("UPDATE mesh_peer_pins SET revoked = 0", [])
    })
    .await;
    let staged = q
        .reference(&request, &tip, &ORIGIN_PIN)
        .await
        .expect("pinned again");
    assert_eq!(attempt_row(&daemon, "b1").await.0, "staged");
    assert!(has_ref(
        &fx.mirror,
        staged.staging_ref.as_deref().expect("ref")
    ));

    let exact = binding("in");
    let key = request.key.clone();
    let mutations: Vec<(&str, AttemptBinding)> = vec![
        (
            "origin",
            AttemptBinding {
                origin_env_id: "env-other".into(),
                ..exact.clone()
            },
        ),
        (
            "repo",
            AttemptBinding {
                repo_id: "repo2".into(),
                ..exact.clone()
            },
        ),
        (
            "epoch",
            AttemptBinding {
                owner_epoch: 2,
                ..exact.clone()
            },
        ),
        (
            "fence",
            AttemptBinding {
                dispatch_fence: 2,
                ..exact.clone()
            },
        ),
        (
            "ref",
            AttemptBinding {
                ref_name: "refs/akort/dispatch/d1/out".into(),
                ..exact.clone()
            },
        ),
    ];
    let now = daemon.mesh().clock().now_ms();
    for (name, wrong) in mutations {
        let key = key.clone();
        assert!(
            !sql(&daemon, move |c| pin_staged_attempt(c, &key, &wrong, now)).await,
            "{name}: a mismatched tuple pinned the attempt"
        );
        assert_eq!(attempt_row(&daemon, "b1").await.2, None, "{name}");
    }
    let other = AttemptKey {
        attempt_id: "nope".into(),
        ..key.clone()
    };
    let exact_again = exact.clone();
    assert!(
        !sql(&daemon, move |c| pin_staged_attempt(
            c,
            &other,
            &exact_again,
            now
        ))
        .await
    );
    for replay in 0..2 {
        let (key, exact) = (key.clone(), exact.clone());
        assert!(
            sql(&daemon, move |c| pin_staged_attempt(c, &key, &exact, now)).await,
            "exact tuple, pass {replay}"
        );
    }
    assert!(attempt_row(&daemon, "b1").await.2.is_some());

    let rebound = AttemptBinding {
        owner_epoch: 9,
        ..exact
    };
    assert!(
        !daemon.begin(&key, &rebound).await.expect("begin"),
        "a second begin never rebinds the attempt"
    );
    let rewrite = sql(&daemon, |c| {
        Ok(
            c.execute("UPDATE quarantine_attempts SET owner_epoch = 9", [])
                .is_err(),
        )
    })
    .await;
    assert!(rewrite, "the binding columns are immutable");
}

#[tokio::test]
async fn publish_copies_only_the_claimed_attempts_packs() {
    let fx = Fixture::new();
    let user_objects = fx.origin.join(".git/objects");
    let imp = fx.root.join("data/imp.git");
    std::fs::create_dir_all(&imp).expect("imp");
    ContainedGit::private(&fx.sandbox, &imp, &imp, &fx.ro())
        .with_alternates([user_objects.clone()])
        .init()
        .expect("init imp");
    let q = fx.quarantine(QuarantineLimits::default());
    let mut staged = Vec::new();
    for attempt in ["r1", "r2"] {
        let file = format!("{attempt}.txt");
        let mut request = fx.bundle(attempt, &[(&file, attempt.as_bytes())], None, IN_REF);
        request.key.direction = QuarantineDirection::OriginReturn;
        request.mirror = imp.clone();
        request.mirror_alternates = vec![user_objects.clone()];
        staged.push(q.quarantine(&request, &ORIGIN_PIN).await.expect(attempt));
    }
    let (mine, theirs) = (&staged[0], &staged[1]);
    assert!(!mine.packs.is_empty() && !theirs.packs.is_empty());
    assert!(mine.packs.iter().all(|pack| !theirs.packs.contains(pack)));
    let (mine_tip, their_tip) = (
        mine.tip_sha.clone().expect("tip"),
        theirs.tip_sha.clone().expect("tip"),
    );
    q.publish_return(mine, &imp, &user_objects)
        .await
        .expect("publish");
    let mut published: Vec<String> = std::fs::read_dir(user_objects.join("pack"))
        .expect("pack dir")
        .filter_map(|entry| {
            let name = entry.expect("entry").file_name().into_string().ok()?;
            name.strip_suffix(".pack").map(str::to_owned)
        })
        .collect();
    published.sort();
    let mut claimed = mine.packs.clone();
    claimed.sort();
    assert_eq!(published, claimed, "exactly the claimed attempt's packs");
    assert!(git_ok(&fx.origin, &["cat-file", "-e", &mine_tip]));
    assert!(
        !git_ok(&fx.origin, &["cat-file", "-e", &their_tip]),
        "another attempt's objects leaked into the user repo"
    );
    assert!(
        imp.join("objects/pack").read_dir().expect("imp").count() > mine.packs.len() * 2,
        "the import root still holds the other attempt's packs"
    );
}

fn probe_dir(fx: &Fixture, name: &str) -> PathBuf {
    let dir = fx.root.join("data").join(name);
    std::fs::create_dir_all(&dir).expect("probe dir");
    dir
}

#[tokio::test]
async fn closure_proof_catches_a_missing_blob_behind_an_existing_ref() {
    let fx = Fixture::new();
    let dest = fx.root.join("data/dest");
    host_git(
        &fx.root,
        &[
            "clone",
            "-q",
            fx.origin.to_str().expect("utf8"),
            dest.to_str().expect("utf8"),
        ],
    );
    std::fs::write(dest.join("lost.txt"), "lost\n").expect("write");
    host_git(&dest, &["add", "-A"]);
    host_git(&dest, &["commit", "-q", "-m", "held"]);
    let held = host_git(&dest, &["rev-parse", "HEAD"]);
    let blob = host_git(&dest, &["rev-parse", &format!("{held}:lost.txt")]);
    std::fs::remove_file(dest.join(".git/objects").join(&blob[..2]).join(&blob[2..]))
        .expect("loose blob");
    let candidate = host_git(
        &dest,
        &[
            "commit-tree",
            &format!("{held}^{{tree}}"),
            "-p",
            &held,
            "-m",
            "next",
        ],
    );
    let assumed = host_git(
        &dest,
        &[
            "rev-list",
            "--objects",
            "--missing=print",
            &candidate,
            "--not",
            "--all",
        ],
    );
    assert!(
        !assumed.contains('?'),
        "trusting the existing ref hides the hole: {assumed}"
    );
    let q = fx.quarantine(QuarantineLimits::default());
    let verdict = q
        .verify_destination_closure(
            &probe_dir(&fx, "probe-blob"),
            &fx.ro(),
            &dest.join(".git/objects"),
            &candidate,
        )
        .await
        .expect("proof");
    let Closure::Missing { sample, .. } = &verdict else {
        panic!("{verdict:?}");
    };
    assert!(sample.contains(&blob), "{sample:?}");
    assert!(verdict.failure_reason().expect("reason").contains(&blob));
    assert_eq!(
        q.verify_destination_closure(
            &probe_dir(&fx, "probe-ok"),
            &fx.ro(),
            &fx.origin.join(".git/objects"),
            &fx.base,
        )
        .await
        .expect("proof"),
        Closure::Verified,
        "a complete destination verifies"
    );
}

#[tokio::test]
async fn closure_proof_catches_a_missing_parent_in_a_shallow_destination() {
    let fx = Fixture::new();
    std::fs::write(fx.origin.join("second.txt"), "2\n").expect("write");
    host_git(&fx.origin, &["add", "-A"]);
    host_git(&fx.origin, &["commit", "-q", "-m", "second"]);
    let shallow = fx.root.join("data/shallow");
    host_git(
        &fx.root,
        &[
            "clone",
            "-q",
            "--depth",
            "1",
            &format!("file://{}", fx.origin.display()),
            shallow.to_str().expect("utf8"),
        ],
    );
    std::fs::write(shallow.join("x.txt"), "x\n").expect("write");
    host_git(&shallow, &["add", "-A"]);
    host_git(&shallow, &["commit", "-q", "-m", "x"]);
    let candidate = host_git(&shallow, &["rev-parse", "HEAD"]);
    let in_repo = host_git(
        &shallow,
        &["rev-list", "--objects", "--missing=print", &candidate],
    );
    assert!(
        !in_repo.contains('?'),
        "the shallow graft hides the missing parent inside the destination repo: {in_repo}"
    );
    let verdict = fx
        .quarantine(QuarantineLimits::default())
        .verify_destination_closure(
            &probe_dir(&fx, "probe-shallow"),
            &fx.ro(),
            &shallow.join(".git/objects"),
            &candidate,
        )
        .await
        .expect("proof");
    match verdict {
        Closure::Missing { sample, .. } => assert!(sample.contains(&fx.base), "{sample:?}"),
        Closure::Verified => panic!("the probe has no shallow graft"),
    }
}

#[tokio::test]
async fn empty_delta_naming_an_unchecked_ancestor_is_rejected() {
    let fx = Fixture::new();
    let src = fx.root.join("data/src-e");
    host_git(
        &fx.root,
        &[
            "clone",
            "-q",
            fx.origin.to_str().expect("utf8"),
            src.to_str().expect("utf8"),
        ],
    );
    std::fs::write(src.join(".gitattributes"), "* filter=lfs\n").expect("attrs");
    host_git(&src, &["add", "-A"]);
    host_git(&src, &["commit", "-q", "-m", "unchecked"]);
    let ancestor = host_git(&src, &["rev-parse", "HEAD"]);
    host_git(&src, &["rm", "-q", ".gitattributes"]);
    host_git(&src, &["commit", "-q", "-m", "checked"]);
    let checked = host_git(&src, &["rev-parse", "HEAD"]);
    host_git(
        &src,
        &[
            "push",
            "-q",
            fx.mirror.to_str().expect("utf8"),
            "main:refs/heads/checked",
        ],
    );
    let empty = |attempt: &str| {
        let attempt_dir = fx.root.join("data/q").join(attempt);
        std::fs::create_dir_all(attempt_dir.join("rw")).expect("rw");
        QuarantineRequest {
            expected_prerequisites: Vec::new(),
            ..fx.request(
                attempt,
                attempt_dir.clone(),
                attempt_dir.join("rw/in.bundle"),
            )
        }
    };
    let q = fx.quarantine(QuarantineLimits::default());
    let rejected = bundle::stage_present_tip(&q, &empty("e1"), &ancestor, &ORIGIN_PIN)
        .await
        .expect_err("the ancestor's tree was never S6-checked");
    assert!(
        matches!(rejected, DaemonError::QuarantineRejected(_)),
        "{rejected}"
    );
    assert!(!has_ref(&fx.mirror, "refs/akort/staging/d1/e1"));
    assert!(
        fx.ledger.0.lock().is_empty(),
        "no attempt row before the tree checks pass"
    );
    let staged = bundle::stage_present_tip(&q, &empty("e2"), &checked, &ORIGIN_PIN)
        .await
        .expect("a clean tip stages");
    let Staged::Done(staged) = staged else {
        panic!("{staged:?}");
    };
    assert_eq!(staged.tip_sha.as_deref(), Some(checked.as_str()));
    assert!(has_ref(&fx.mirror, "refs/akort/staging/d1/e2"));
    let vanished = "e".repeat(40);
    assert!(matches!(
        bundle::stage_present_tip(&q, &empty("e3"), &vanished, &ORIGIN_PIN)
            .await
            .expect("typed"),
        Staged::Missing(missing) if missing == vec![vanished.clone()]
    ));
}

struct Resealed {
    pool: WorktreePool,
    slot: akort_daemon_lanes::mesh::worktree_pool::Slot,
    one: String,
    two: String,
}

impl Fixture {
    fn slot_reader(&self, slot: &akort_daemon_lanes::mesh::worktree_pool::Slot) -> ContainedGit {
        ContainedGit::private(&self.sandbox, &slot.slot_git, &slot.path, &self.ro())
            .with_work_tree(&slot.tree)
            .with_alternates([self.mirror.join("objects")])
    }

    async fn resealed_slot(&self) -> Resealed {
        let pool = WorktreePool::open(
            &self.sandbox,
            &self.root.join("data/pools").join("repo").join("trusted"),
            &self.mirror,
            &self.ro(),
            1,
        )
        .expect("pool");
        let slot = pool.acquire("d1", &self.base).await.expect("slot");
        let lane = |file: &str, message: &str| {
            std::fs::write(slot.tree.join(file), message).expect("write");
            host_git(&slot.tree, &["add", "-A"]);
            host_git(&slot.tree, &["commit", "-q", "-m", message]);
            host_git(&slot.tree, &["rev-parse", "HEAD"])
        };
        let one = lane("one.txt", "one");
        let two = lane("two.txt", "two");
        Resealed {
            pool,
            slot,
            one,
            two,
        }
    }
}

async fn contained(
    fx: &Fixture,
    slot: &akort_daemon_lanes::mesh::worktree_pool::Slot,
    args: &[&str],
) -> String {
    let out = fx
        .slot_reader(slot)
        .run(args)
        .await
        .expect("run")
        .ok("git")
        .expect("ok");
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

#[tokio::test]
async fn reseal_neutralises_a_planted_hook_include_alternates_and_gitfile() {
    let fx = Fixture::new();
    let Resealed {
        pool, slot, two, ..
    } = fx.resealed_slot().await;
    let marker = slot.path.join("marker");
    let decoy = fx.root.join("data/decoy.git");
    host_git(
        &fx.root,
        &[
            "clone",
            "-q",
            "--bare",
            fx.origin.to_str().expect("utf8"),
            decoy.to_str().expect("utf8"),
        ],
    );
    let decoy_head = host_git(
        &decoy,
        &[
            "commit-tree",
            "-m",
            "decoy",
            &format!("{}^{{tree}}", fx.base),
        ],
    );
    let git = &slot.slot_git;
    std::fs::create_dir_all(git.join("hooks")).expect("hooks");
    for hook in [
        "reference-transaction",
        "pre-commit",
        "post-commit",
        "post-checkout",
        "post-index-change",
    ] {
        let path = git.join("hooks").join(hook);
        std::fs::write(&path, format!("#!/bin/sh\ntouch {}\n", marker.display())).expect("hook");
        std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .expect("chmod");
    }
    std::fs::write(
        git.join("evil.cfg"),
        format!("[core]\n\tfsmonitor = touch {}\n", marker.display()),
    )
    .expect("include");
    let mut config = std::fs::read_to_string(git.join("config")).expect("config");
    config.push_str(&format!(
        "[include]\n\tpath = {}\n[alias]\n\tst = !touch {}\n",
        git.join("evil.cfg").display(),
        marker.display()
    ));
    std::fs::write(git.join("config"), config).expect("poison");
    std::fs::write(
        git.join("objects/info/alternates"),
        format!("{}\n", decoy.join("objects").display()),
    )
    .expect("alternates");
    std::fs::write(git.join("commondir"), "/etc\n").expect("commondir");
    std::fs::create_dir_all(git.join("info")).expect("info");
    std::fs::write(git.join("info/exclude"), "*\n").expect("exclude");
    std::fs::write(slot.tree.join("hidden.txt"), "x\n").expect("hidden");
    std::fs::write(
        slot.tree.join(".git"),
        format!("gitdir: {}\n", decoy.display()),
    )
    .expect("gitfile");

    pool.reseal(&slot).expect("reseal");
    assert!(!git.join("hooks").exists() && !git.join("info").exists());
    assert!(!git.join("commondir").exists());
    let config = std::fs::read_to_string(git.join("config")).expect("config");
    assert!(
        !config.contains("include") && !config.contains("alias"),
        "{config}"
    );
    assert_eq!(
        std::fs::read_to_string(git.join("objects/info/alternates")).expect("alternates"),
        format!("{}\n", fx.mirror.join("objects").display())
    );
    assert_eq!(contained(&fx, &slot, &["rev-parse", "HEAD"]).await, two);
    assert!(
        !fx.slot_reader(&slot)
            .run(&["cat-file", "-e", &decoy_head])
            .await
            .expect("run")
            .success(),
        "the decoy store is still an alternate"
    );
    assert!(
        String::from_utf8_lossy(&pool.status(&slot).await.expect("status")).contains("hidden.txt"),
        "info/exclude still hides lane files"
    );
    let origins = contained(&fx, &slot, &["config", "--list", "--show-origin"]).await;
    let own = format!("file:{}", git.join("config").display());
    for line in origins.lines() {
        assert!(
            line.starts_with(&own) || line.starts_with("command line:"),
            "{line}"
        );
    }
    contained(&fx, &slot, &["update-ref", "refs/heads/x", &two]).await;
    contained(
        &fx,
        &slot,
        &[
            "-c",
            "user.name=d",
            "-c",
            "user.email=d@d",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "e",
        ],
    )
    .await;
    contained(&fx, &slot, &["checkout", "-q", "--detach", "HEAD"]).await;
    assert!(!marker.exists(), "a planted hook, include or alias ran");
}

#[tokio::test]
async fn reseal_neutralises_shallow_grafts_replace_refs_and_commit_graph() {
    let fx = Fixture::new();
    let Resealed {
        pool,
        slot,
        one,
        two,
    } = fx.resealed_slot().await;
    let decoy = host_git(
        &slot.slot_git,
        &[
            "commit-tree",
            "-p",
            &fx.base,
            "-m",
            "decoy",
            &format!("{}^{{tree}}", fx.base),
        ],
    );
    let range = format!("{}..HEAD", fx.base);
    let truth = format!("{two}\n{one}");
    let git = slot.slot_git.clone();
    let plant_shallow =
        || std::fs::write(git.join("shallow"), format!("{two}\n")).expect("shallow");
    let plant_grafts = || {
        std::fs::create_dir_all(git.join("info")).expect("info");
        std::fs::write(git.join("info/grafts"), format!("{two} {}\n", fx.base)).expect("grafts");
    };
    let plant_replace = || {
        host_git(&git, &["replace", &two, &decoy]);
    };
    let plant_packed_replace = || {
        host_git(&git, &["replace", &two, &decoy]);
        host_git(&git, &["pack-refs", "--all"]);
    };
    let plant_graph = || {
        host_git(&git, &["commit-graph", "write", "--reachable"]);
    };
    let plants: Vec<(&str, &dyn Fn(), bool)> = vec![
        ("shallow", &plant_shallow, true),
        ("grafts", &plant_grafts, true),
        ("replace", &plant_replace, true),
        ("packed replace", &plant_packed_replace, true),
        ("commit-graph", &plant_graph, false),
    ];
    for (name, plant, rewrites) in plants {
        plant();
        if rewrites {
            let unprotected = host_git(&git, &["rev-list", &range]);
            assert_ne!(
                unprotected, truth,
                "{name}: the plant does not alter an unprotected reader"
            );
        }
        pool.reseal(&slot).expect("reseal");
        assert_eq!(
            contained(&fx, &slot, &["rev-list", &range]).await,
            truth,
            "{name}"
        );
        assert_eq!(
            contained(&fx, &slot, &["diff", "--name-only", &fx.base, "HEAD"]).await,
            "one.txt\ntwo.txt",
            "{name}"
        );
        for gone in [
            "shallow",
            "info",
            "refs/replace",
            "objects/info/commit-graph",
            "objects/info/commit-graphs",
        ] {
            assert!(
                !git.join(gone).exists(),
                "{name}: {gone} survived the reseal"
            );
        }
    }
}
