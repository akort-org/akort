use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use akort_client::{BackendMode, ClientError};
use akort_daemon_authz::authz;
use akort_daemon_containment::containment::WorkerPlatform;
use akort_daemon_kernel::ipc::{self, SESSION_TOKEN_FILE};
#[cfg(any(unix, windows))]
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_daemon_runtime::fixture::ids;
#[cfg(any(unix, windows))]
use akort_daemon_workspace::artifacts::{read_artifact_blob, write_artifact_blob};
use akort_proto::v1;

#[cfg(any(unix, windows))]
use crate::common;
use common::{TestDir, clock, open_seeded};
use common::{local, owner, phase, rid};

const READY_DEADLINE: Duration = Duration::from_secs(60);
const OWNER_DEVICE: &str = "desktop-local";
const AGENT_ID: &str = "agent-w1";

/// The Windows owner pipe is one per user SID and `first_pipe_instance`, so spawned daemons never overlap.
static AKORTD_SLOT: Mutex<()> = Mutex::new(());

/// A root short enough for `SUN_LEN` on Unix, removed on drop; daemons get a fresh `state` child inside it.
struct Root(PathBuf);

impl Root {
    fn new() -> Self {
        let id = uuid::Uuid::now_v7().simple().to_string();
        #[cfg(unix)]
        let base = PathBuf::from("/tmp");
        #[cfg(not(unix))]
        let base = std::env::temp_dir();
        let path = base.join(format!("ak-pc-{}", &id[id.len() - 8..]));
        std::fs::create_dir_all(&path).expect("create root dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A spawned `akortd` that is always killed and reaped, even when an assertion panics.
struct Akortd {
    child: Child,
    ready: String,
    _slot: MutexGuard<'static, ()>,
}

impl Akortd {
    fn spawn(state_dir: &Path) -> Self {
        let slot = AKORTD_SLOT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut child = Command::new(env!("CARGO_BIN_EXE_akortd"))
            .env_remove("AKORT_COORD_URL")
            .env("RUST_LOG", "warn")
            .arg("--state-dir")
            .arg(state_dir)
            .arg("--seed-atlas")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn akortd");
        let stdout = child.stdout.take().expect("stdout");
        let stderr = child.stderr.take().expect("stderr");
        let mut daemon = Self {
            child,
            ready: String::new(),
            _slot: slot,
        };
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("akortd: {line}");
            }
        });
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut tx = Some(tx);
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                eprintln!("akortd out: {line}");
                if line.starts_with("akortd ready environment=")
                    && let Some(tx) = tx.take()
                {
                    let _ = tx.send(line);
                }
            }
        });
        daemon.ready = rx
            .recv_timeout(READY_DEADLINE)
            .expect("akortd ready in time");
        daemon.assert_alive("after its ready line");
        daemon
    }

    #[cfg(any(target_os = "macos", windows))]
    fn pid(&self) -> u32 {
        self.child.id()
    }

    fn field(&self, key: &str) -> Option<&str> {
        self.ready
            .split_whitespace()
            .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))
    }

    fn assert_alive(&mut self, when: &str) {
        assert!(
            self.child.try_wait().is_ok_and(|status| status.is_none()),
            "akortd must still be running {when}"
        );
    }
}

impl Drop for Akortd {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn owner_meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(local()),
        expected_revision: 0,
        device_id: OWNER_DEVICE.to_owned(),
    })
}

/// Every name in `dir` that a private write or bridge mint could leave behind.
fn stray_temp_files(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .expect("read state dir")
        .filter_map(|entry| entry.expect("entry").file_name().into_string().ok())
        .filter(|name| name.starts_with(".bridge.token.pending.") || name.contains(".tmp."))
        .collect()
}

#[test]
fn worker_platform_is_the_compiled_target() {
    let expected = if cfg!(target_os = "linux") {
        WorkerPlatform::Linux
    } else if cfg!(target_os = "macos") {
        WorkerPlatform::MacOs
    } else if cfg!(target_os = "windows") {
        WorkerPlatform::Windows
    } else {
        WorkerPlatform::Other
    };
    assert_eq!(WorkerPlatform::current(), expected);
}

#[cfg(target_os = "linux")]
#[test]
fn linux_requires_os_containment_with_or_without_local_trust_opt_in() {
    use akort_daemon_containment::containment::{
        ContainmentDecision, ContainmentPolicy, WorkerSandboxSpec,
        evaluate_worker_containment_policy,
    };
    let root = Root::new();
    let spec = WorkerSandboxSpec::new(AGENT_ID, root.path(), root.path());
    for (label, policy, spec) in [
        ("default", ContainmentPolicy::new(), spec.clone()),
        (
            "policy opt-in",
            ContainmentPolicy::new().with_allow_uncontained_local_workers(true),
            spec.clone(),
        ),
        (
            "spec opt-in",
            ContainmentPolicy::new(),
            spec.with_allow_uncontained_local_workers(true),
        ),
    ] {
        assert_eq!(
            evaluate_worker_containment_policy(WorkerPlatform::current(), &policy, &spec)
                .unwrap_or_else(|error| panic!("{label}: {error}")),
            ContainmentDecision::RequireOsContainment,
            "{label}"
        );
    }
}

#[cfg(not(target_os = "linux"))]
mod local_trust {
    use akort_daemon_containment::containment::{
        ContainmentError, ContainmentMode, ContainmentPolicy, SpawnIo, WorkerSandboxSpec,
        ensure_agent_socket_dir, launch_contained,
    };

    use super::*;

    const MARKER: &str = "ran";
    const TOKEN: &str = "akort-agent:tok-compat:0123456789abcdef0123456789abcdef";

    #[cfg(unix)]
    fn touch_marker() -> (&'static str, Vec<String>) {
        (
            "/bin/sh",
            vec!["-c".into(), "touch \"$AKORT_MARKER\"".into()],
        )
    }

    #[cfg(windows)]
    fn touch_marker() -> (&'static str, Vec<String>) {
        (
            "cmd.exe",
            vec!["/C".into(), "echo ran>%AKORT_MARKER%".into()],
        )
    }

    #[cfg(unix)]
    fn print_token() -> (&'static str, Vec<String>) {
        (
            "/bin/sh",
            vec!["-c".into(), "printf '%s' \"$AKORT_AGENT_TOKEN\"".into()],
        )
    }

    #[cfg(windows)]
    fn print_token() -> (&'static str, Vec<String>) {
        (
            "cmd.exe",
            vec!["/C".into(), "echo %AKORT_AGENT_TOKEN%".into()],
        )
    }

    #[tokio::test]
    async fn default_policy_refuses_and_explicit_local_trust_runs_with_the_agent_token() {
        let root = Root::new();
        let worktree = root.path().join("worktree");
        std::fs::create_dir(&worktree).expect("worktree");
        let sock_dir =
            ensure_agent_socket_dir(&root.path().join("state"), AGENT_ID).expect("sock dir");
        let marker = worktree.join(MARKER);
        let spec = WorkerSandboxSpec::new(AGENT_ID, &worktree, &sock_dir)
            .with_extra_env("AKORT_MARKER", MARKER);
        let (program, args) = touch_marker();

        let refused = launch_contained(
            &ContainmentPolicy::new(),
            &spec,
            program,
            &args,
            SpawnIo::piped(),
        )
        .err()
        .expect("default policy refuses an uncontained launch");
        assert!(
            matches!(refused, ContainmentError::ContainmentUnavailable { .. }),
            "{refused}"
        );
        assert!(
            refused
                .to_string()
                .contains(WorkerPlatform::current().label()),
            "{refused}"
        );
        assert!(!marker.exists(), "the refused program never ran");

        let trusted = ContainmentPolicy::new().with_allow_uncontained_local_workers(true);
        let ran = launch_contained(&trusted, &spec, program, &args, SpawnIo::piped())
            .expect("explicit local trust launches");
        assert_eq!(ran.mode, ContainmentMode::UncontainedOverride);
        let output = ran.child.wait_with_output().await.expect("wait marker");
        assert!(output.status.success(), "{output:?}");
        assert!(
            marker.exists(),
            "positive control: the same program does run"
        );

        let (program, args) = print_token();
        let child = launch_contained(
            &trusted,
            &spec.clone().with_agent_bearer_token(TOKEN),
            program,
            &args,
            SpawnIo::piped(),
        )
        .expect("local trust with agent token");
        assert_eq!(child.mode, ContainmentMode::UncontainedOverride);
        let output = child.child.wait_with_output().await.expect("wait token");
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim_end_matches(['\r', '\n', ' ']),
            TOKEN,
            "the child observes AKORT_AGENT_TOKEN"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn akortd_serves_native_ipc_with_session_auth_and_contained_bridge_files() {
    let root = Root::new();
    let state = root.path().join("state");
    let mut akortd = Akortd::spawn(&state);
    assert!(
        akortd.field("listen").is_none(),
        "no TCP listener without --listen: {}",
        akortd.ready
    );

    let endpoint = ipc::default_local_endpoint(&state).expect("default endpoint");
    let backend = BackendMode::local_ipc(&state).expect("local ipc backend");
    #[cfg(unix)]
    {
        let ipc::LocalEndpoint::UnixSocket(socket) = &endpoint;
        assert_eq!(
            socket,
            &state.join(akort_daemon_kernel::ipc::UNIX_SOCKET_FILE)
        );
        assert_eq!(
            akortd.field("socket"),
            Some(socket.display().to_string().as_str()),
            "{}",
            akortd.ready
        );
        assert_eq!(
            backend,
            BackendMode::Unix {
                path: socket.clone()
            }
        );
    }
    #[cfg(windows)]
    {
        let ipc::LocalEndpoint::NamedPipe(pipe) = &endpoint;
        let sid = ipc::current_user_sid().expect("current sid");
        assert_eq!(pipe, &format!(r"\\.\pipe\akortd-{sid}"));
        assert_eq!(
            akortd.field("pipe"),
            Some(pipe.as_str()),
            "{}",
            akortd.ready
        );
        assert_eq!(backend, BackendMode::NamedPipe { name: pipe.clone() });
    }

    let token_file = state.join(SESSION_TOKEN_FILE);
    let connected = backend
        .clone()
        .connect_with_token_file(Some(&token_file), "owner", OWNER_DEVICE)
        .await
        .expect("connect over native local IPC");
    let listed = connected
        .client
        .list_missions(v1::ListMissionsRequest::default())
        .await
        .expect("authenticated owner RPC over native local IPC");
    assert!(!listed.rows.is_empty(), "seeded missions visible");

    let anonymous = akort_client::connect_with_auth(backend, None)
        .await
        .expect("connect without auth")
        .client
        .list_missions(v1::ListMissionsRequest::default())
        .await;
    assert!(
        matches!(anonymous, Err(ClientError::Unauthorized(_))),
        "native IPC still requires the session token: {:?}",
        anonymous.map(|_| ())
    );

    let bridge = ipc::bridge_token_path(&state);
    let mut previous = String::new();
    for round in 0..2 {
        let minted = connected
            .client
            .mint_bridge_token(
                akort_client::mint_bridge_token_request(owner_meta(), "default", None)
                    .expect("mint request"),
            )
            .await
            .expect("owner mints a bridge token");
        let receipt = minted.receipt.as_ref().expect("receipt");
        assert_eq!(phase(receipt), v1::ReceiptPhase::Completed, "{receipt:?}");
        assert_eq!(minted.token_path, bridge.display().to_string());
        let bearer = std::fs::read_to_string(&bridge).expect("read bridge.token");
        assert!(
            bearer.starts_with(&format!(
                "{}{}:",
                authz::BRIDGE_TOKEN_PREFIX,
                minted.token_id
            )),
            "round {round}: {bearer}"
        );
        assert_ne!(bearer, previous, "round {round} rotates the secret");
        assert_eq!(
            stray_temp_files(&state),
            Vec::<String>::new(),
            "round {round}: no pending or temp files survive the mint"
        );
        previous = bearer;
    }

    drop(connected);
    akortd.assert_alive("after serving local IPC");
}

/// Plants a directory link (Unix symlink, Windows junction) at `link` pointing to `target`.
#[cfg(any(unix, windows))]
fn link_dir(target: &Path, link: &Path) {
    #[cfg(unix)]
    std::os::unix::fs::symlink(target, link).expect("symlink dir");
    #[cfg(windows)]
    {
        let out = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .expect("run mklink /J");
        assert!(
            out.status.success(),
            "mklink /J failed: stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Plants a file symlink; `false` when Windows withholds the symlink privilege.
#[cfg(any(unix, windows))]
fn link_file(target: &Path, link: &Path) -> bool {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link).expect("symlink file");
        true
    }
    #[cfg(windows)]
    {
        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
        match std::os::windows::fs::symlink_file(target, link) {
            Ok(()) => true,
            Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                eprintln!("skipping file symlink check: symlinks need elevation or Developer Mode");
                false
            }
            Err(error) => panic!("plant file symlink: {error}"),
        }
    }
}

/// Every file name at or below `dir`.
#[cfg(any(unix, windows))]
fn names_below(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(dir).expect("read dir").flatten() {
        names.push(entry.file_name().to_string_lossy().into_owned());
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            names.extend(names_below(&entry.path()));
        }
    }
    names.sort();
    names
}

#[cfg(any(unix, windows))]
#[test]
fn artifact_blobs_round_trip_atomically_and_refuse_traversal_and_links() {
    let root = Root::new();
    let state = root.path().join("state");
    std::fs::create_dir(&state).expect("state dir");

    let digest = write_artifact_blob(&state, b"payload").expect("write blob");
    assert_eq!(digest.len(), 64);
    assert_eq!(
        read_artifact_blob(&state, &digest).expect("read"),
        b"payload"
    );
    assert_eq!(
        write_artifact_blob(&state, b"payload").expect("idempotent rewrite"),
        digest
    );
    let mut expected = vec!["sha256".to_owned(), digest.clone()];
    expected.sort();
    assert_eq!(
        names_below(&state.join("artifacts")),
        expected,
        "no temp files survive two writes"
    );

    for bad in [
        "../../secret",
        &digest[..63],
        &digest.to_uppercase(),
        "",
        &format!("{}/{}", &digest[..32], &digest[32..]),
    ] {
        let error = read_artifact_blob(&state, bad).expect_err("malformed digest");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput, "{bad:?}");
    }
    let missing = "0".repeat(64);
    assert_eq!(
        read_artifact_blob(&state, &missing)
            .expect_err("absent blob")
            .kind(),
        std::io::ErrorKind::NotFound
    );
    write_artifact_blob(&state.join("..").join("state"), b"escape")
        .expect_err("parent traversal in the state dir");

    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).expect("outside dir");
    let linked_state = root.path().join("linked-state");
    std::fs::create_dir(&linked_state).expect("linked state dir");
    link_dir(&outside, &linked_state.join("artifacts"));
    write_artifact_blob(&linked_state, b"must not leave the state dir")
        .expect_err("a linked artifacts dir is refused");
    assert_eq!(
        names_below(&outside),
        Vec::<String>::new(),
        "nothing was written through the link"
    );

    let outside_blob = outside.join(&digest);
    std::fs::write(&outside_blob, b"payload").expect("outside blob");
    let planted = root.path().join("planted-state");
    std::fs::create_dir_all(planted.join("artifacts")).expect("planted artifacts");
    link_dir(&outside, &planted.join("artifacts").join("sha256"));
    read_artifact_blob(&planted, &digest).expect_err("a linked sha256 dir is refused");

    let file_link_state = root.path().join("file-link-state");
    let blobs = file_link_state.join("artifacts").join("sha256");
    std::fs::create_dir_all(&blobs).expect("blob dir");
    if link_file(&outside_blob, &blobs.join(&digest)) {
        read_artifact_blob(&file_link_state, &digest).expect_err("a linked blob file is refused");
    }
}

#[cfg(any(unix, windows))]
fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[cfg(any(unix, windows))]
fn project_target() -> v1::Target {
    v1::Target {
        environment_id: ids::ENV_LOCAL.into(),
        project_id: Some(ids::PROJECT_ATLAS.into()),
        ..Default::default()
    }
}

#[cfg(any(unix, windows))]
fn project_meta() -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: rid(),
        target: Some(project_target()),
        expected_revision: 0,
        device_id: owner().device,
    })
}

#[cfg(any(unix, windows))]
fn doc_text(id: &str, body: &str) -> String {
    format!(
        "---\nid: {id}\nkind: domain\ntitle: Title {id}\nsummary: About {id}\nowns_paths: [a/]\ntags: [t]\nlast_verified_commit: \n---\n{body}"
    )
}

/// A seeded daemon whose Atlas project is bound to a fresh git repo at the returned path.
#[cfg(any(unix, windows))]
async fn daemon_with_repo(dir: &TestDir) -> (std::sync::Arc<AkortDaemon>, PathBuf) {
    let daemon = open_seeded(dir, clock());
    let repo = dir.path().join("repo");
    std::fs::create_dir_all(repo.join(".akort").join("docs")).expect("docs dir");
    git(&repo, &["init", "-q"]);
    let bound = daemon
        .submit(
            &owner(),
            v1::SetProjectRepoRequest {
                meta: project_meta(),
                project_id: ids::PROJECT_ATLAS.into(),
                repo_root: repo.to_string_lossy().into_owned(),
            },
        )
        .await
        .expect("bind repo");
    common::assert_accepted(&bound);
    (daemon, repo)
}

#[cfg(any(unix, windows))]
async fn rebuild(daemon: &AkortDaemon) {
    let receipt = daemon
        .submit(
            &owner(),
            v1::DocsRebuildIndexRequest {
                meta: project_meta(),
            },
        )
        .await
        .expect("rebuild index");
    common::assert_accepted(&receipt);
}

#[cfg(any(unix, windows))]
async fn search_docs(daemon: &AkortDaemon, query: &str) -> Vec<String> {
    let request = v1::DocsSearchRequest {
        window: Some(v1::Window {
            target: Some(project_target()),
            ..Default::default()
        }),
        query: query.into(),
        kind: None,
    };
    daemon
        .query_ledger(move |sql| akort_daemon_workspace::docs::search(sql, &request))
        .await
        .expect("search")
        .rows
        .into_iter()
        .map(|hit| hit.doc_id)
        .collect()
}

#[cfg(any(unix, windows))]
async fn read_doc_body(daemon: &AkortDaemon, doc_id: &str) -> Option<String> {
    let request = v1::DocsReadRequest {
        target: Some(project_target()),
        doc_id: doc_id.into(),
        toc_only: false,
        section: None,
    };
    let read = daemon
        .query_ledger(move |sql| akort_daemon_workspace::docs::read(sql, &request))
        .await
        .ok()?;
    match read.content {
        Some(v1::docs_read_response::Content::Body(body)) => Some(body),
        _ => None,
    }
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn repo_docs_index_and_read_but_never_follow_links_out_of_the_repo() {
    let dir = TestDir::new("pc-docs-links");
    let (daemon, repo) = daemon_with_repo(&dir).await;
    let local_docs = repo.join(".akort").join("docs");
    let external_docs = repo.join("docs").join("architecture");
    std::fs::create_dir_all(&external_docs).expect("external docs dir");
    std::fs::write(
        local_docs.join("guide.md"),
        doc_text("guide.compat", "# Guide\nmarmot\n"),
    )
    .expect("guide");
    std::fs::write(
        external_docs.join("overview.md"),
        "# Overview\nHow state is kept.\n## Ledger\nquokka\n",
    )
    .expect("overview");

    let outside = dir.path().join("outside");
    std::fs::create_dir(&outside).expect("outside dir");
    let secret = outside.join("secret.md");
    std::fs::write(&secret, doc_text("leak.secret", "# Secret\npelican\n")).expect("secret");
    link_dir(&outside, &local_docs.join("linked"));
    link_dir(&outside, &external_docs.join("linked"));
    link_file(&secret, &local_docs.join("leak.md"));

    rebuild(&daemon).await;

    assert!(
        read_doc_body(&daemon, "guide.compat")
            .await
            .is_some_and(|body| body.contains("marmot"))
    );
    assert!(
        read_doc_body(&daemon, "arch.overview")
            .await
            .is_some_and(|body| body.contains("quokka"))
    );
    assert_eq!(search_docs(&daemon, "marmot").await.len(), 1);
    assert_eq!(search_docs(&daemon, "quokka").await.len(), 1);
    assert_eq!(
        search_docs(&daemon, "pelican").await,
        Vec::<String>::new(),
        "no doc behind a link is searchable"
    );
    assert!(read_doc_body(&daemon, "leak.secret").await.is_none());
    assert_eq!(
        common::count(
            &daemon,
            "SELECT COUNT(*) FROM project_docs WHERE rel_path LIKE '%linked%' OR rel_path LIKE '%leak%' OR rel_path LIKE '%secret%'"
        ),
        0
    );
    common::shutdown(daemon);
}

#[cfg(any(unix, windows))]
#[tokio::test]
async fn doc_upserts_write_atomically_and_refuse_stream_and_drive_names() {
    let dir = TestDir::new("pc-docs-write");
    let (daemon, repo) = daemon_with_repo(&dir).await;
    let local_docs = repo.join(".akort").join("docs");
    let upsert = |rel: &str, id: &str| {
        let daemon = &daemon;
        let request = v1::DocsUpsertRequest {
            meta: project_meta(),
            rel_path: rel.into(),
            body: doc_text(id, "# Body\nokapi\n").into_bytes(),
            expected_revision: 0,
        };
        async move { daemon.submit(&owner(), request).await }
    };

    let written = upsert("notes/ok.md", "notes.ok").await.expect("upsert");
    common::assert_accepted(&written);
    assert!(
        std::fs::read_to_string(local_docs.join("notes").join("ok.md"))
            .expect("written doc")
            .contains("okapi")
    );
    assert_eq!(
        names_below(&local_docs)
            .into_iter()
            .filter(|name| name.contains(".tmp-"))
            .collect::<Vec<_>>(),
        Vec::<String>::new(),
        "no temp file survives the write"
    );

    for rel in ["ads:stream.md", "notes/c:evil.md", "C:drive.md", "a\\b.md"] {
        let refused = upsert(rel, "notes.bad").await;
        assert!(
            refused.as_ref().map_or(true, |receipt| phase(receipt)
                != v1::ReceiptPhase::Completed),
            "{rel} must be refused: {refused:?}"
        );
    }
    assert_eq!(
        names_below(&local_docs),
        ["notes".to_owned(), "ok.md".to_owned()],
        "refused names leave no file or directory behind"
    );

    let outside = dir.path().join("outside-upsert");
    std::fs::create_dir(&outside).expect("outside dir");
    link_dir(&outside, &local_docs.join("linked"));
    let escaped = upsert("linked/escape.md", "linked.escape").await;
    common::assert_rejected(
        &escaped.expect("a refused upsert still yields a receipt"),
        v1::IssueCode::InvalidArgument,
    );
    assert_eq!(
        names_below(&outside),
        Vec::<String>::new(),
        "nothing was written through the link"
    );
    common::shutdown(daemon);
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;

    /// `lsof` rows for TCP sockets `pid` holds in LISTEN; `lsof` exits 1 when there are none.
    fn tcp_listeners_of(pid: u32) -> Vec<String> {
        let output = Command::new("lsof")
            .args(["-nP", "-a", "-p", &pid.to_string(), "-iTCP", "-sTCP:LISTEN"])
            .output()
            .expect("run lsof");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() || (output.status.code() == Some(1) && stdout.is_empty()),
            "lsof failed: {output:?}"
        );
        stdout
            .lines()
            .skip(1)
            .filter(|line| line.contains("(LISTEN)"))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn akortd_holds_no_loopback_tcp_listener() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
        let port = probe.local_addr().expect("probe addr").port();
        let own = tcp_listeners_of(std::process::id());
        assert!(
            own.iter().any(|row| row.contains(&format!(":{port} "))),
            "positive control: lsof sees this process's listener on {port}: {own:?}"
        );
        drop(probe);

        let root = Root::new();
        let mut akortd = Akortd::spawn(&root.path().join("state"));
        assert!(akortd.field("listen").is_none(), "{}", akortd.ready);
        akortd.assert_alive("before the lsof scan");
        assert_eq!(
            tcp_listeners_of(akortd.pid()),
            Vec::<String>::new(),
            "akortd holds no listening TCP socket"
        );
        akortd.assert_alive("after the lsof scan");
    }
}

#[cfg(windows)]
mod windows {
    use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};

    use super::*;

    fn run(program: &str, args: &[&str]) -> String {
        let output = Command::new(program)
            .args(args)
            .output()
            .unwrap_or_else(|error| panic!("run {program}: {error}"));
        assert!(output.status.success(), "{program} {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    /// Reads the live DACL SDDL of a Windows named pipe directly via Win32 (`Get-Acl` does not support `\\.\pipe\`).
    #[allow(unsafe_code)]
    fn pipe_sddl_of(pipe: &str) -> String {
        use std::ffi::{OsStr, OsString, c_void};
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::ptr::{null, null_mut};

        use windows_sys::Win32::Foundation::{ERROR_SUCCESS, INVALID_HANDLE_VALUE, LocalFree};
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SDDL_REVISION_1,
            SE_KERNEL_OBJECT,
        };
        use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, READ_CONTROL,
        };

        struct LocalMem(*mut c_void);
        impl Drop for LocalMem {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    // SAFETY: pointer was allocated by GetSecurityInfo or ConvertSecurityDescriptorToStringSecurityDescriptorW.
                    unsafe {
                        LocalFree(self.0);
                    }
                }
            }
        }

        let wide: Vec<u16> = OsStr::new(pipe).encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is NUL-terminated; opening with READ_CONTROL queries the live pipe DACL.
        let raw = unsafe {
            CreateFileW(
                wide.as_ptr(),
                READ_CONTROL,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                null(),
                OPEN_EXISTING,
                0,
                null_mut(),
            )
        };
        assert!(
            raw != INVALID_HANDLE_VALUE,
            "CreateFileW({pipe}, READ_CONTROL): {}",
            std::io::Error::last_os_error()
        );
        // SAFETY: `raw` is a valid, freshly opened kernel handle.
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };

        let mut sd: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: `handle` is live and `sd` receives a LocalAlloc'd security descriptor on success.
        let code = unsafe {
            GetSecurityInfo(
                handle.as_raw_handle(),
                SE_KERNEL_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                null_mut(),
                null_mut(),
                &mut sd,
            )
        };
        assert_eq!(code, ERROR_SUCCESS, "GetSecurityInfo({pipe}): win32 {code}");
        let _sd_guard = LocalMem(sd);

        let mut sddl_ptr: *mut u16 = null_mut();
        let mut sddl_len: u32 = 0;
        // SAFETY: `sd` is valid; output string pointer is LocalAlloc'd and freed via LocalMem.
        let ok = unsafe {
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut sddl_ptr,
                &mut sddl_len,
            )
        };
        assert_ne!(
            ok,
            0,
            "ConvertSecurityDescriptorToStringSecurityDescriptorW({pipe}): {}",
            std::io::Error::last_os_error()
        );
        let _sddl_guard = LocalMem(sddl_ptr.cast());
        // SAFETY: Win32 wrote `sddl_len` UTF-16 code units (excluding NUL) at `sddl_ptr`.
        let slice = unsafe { std::slice::from_raw_parts(sddl_ptr, sddl_len as usize) };
        OsString::from_wide(slice)
            .to_string_lossy()
            .trim_end_matches('\0')
            .to_owned()
    }

    fn sddl_of(path: &str) -> String {
        let script = format!("(Get-Acl -LiteralPath '{}').Sddl", path.replace('\'', "''"));
        run(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", &script],
        )
        .trim()
        .to_owned()
    }

    /// Asserts a protected DACL whose every ACE is an allow for `sid` with full access (`GA` or its mapped `FA`).
    fn assert_owner_only_dacl(sddl: &str, sid: &str) {
        let dacl = sddl
            .split_once("D:")
            .unwrap_or_else(|| panic!("no DACL: {sddl}"))
            .1;
        let dacl = dacl.split_once("S:").map_or(dacl, |(dacl, _)| dacl);
        let (flags, aces) = dacl.split_at(dacl.find('(').unwrap_or(dacl.len()));
        assert!(flags.contains('P'), "DACL must be protected: {sddl}");
        let aces: Vec<&str> = aces
            .split(['(', ')'])
            .filter(|ace| !ace.is_empty())
            .collect();
        assert!(!aces.is_empty(), "DACL grants nobody: {sddl}");
        for ace in aces {
            let parts: Vec<&str> = ace.split(';').collect();
            assert_eq!(parts.len(), 6, "{ace} in {sddl}");
            assert_eq!(parts[0], "A", "only allow ACEs: {ace} in {sddl}");
            assert!(
                matches!(parts[2], "GA" | "FA"),
                "full access only: {ace} in {sddl}"
            );
            let trustee_matches = parts[5] == sid || (sid.ends_with("-500") && parts[5] == "LA");
            assert!(trustee_matches, "foreign SID granted: {ace} in {sddl}");
        }
    }

    /// Socket rows `netstat` lists as TCP LISTENING for `pid`, over IPv4 and IPv6.
    fn tcp_listeners_of(pid: u32) -> Vec<String> {
        let pid = pid.to_string();
        run("netstat", &["-ano"])
            .lines()
            .filter(|line| {
                let cols: Vec<&str> = line.split_whitespace().collect();
                cols.len() == 5 && cols[0] == "TCP" && cols[3] == "LISTENING" && cols[4] == pid
            })
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn owner_only_dacl_parser_rejects_foreign_or_unprotected_grants() {
        let me = "S-1-5-21-1-2-3-1001";
        assert_owner_only_dacl(&format!("O:{me}G:{me}D:P(A;;FA;;;{me})"), me);
        assert_owner_only_dacl(&format!("D:PAI(A;OICI;GA;;;{me})"), me);
        for bad in [
            format!("D:(A;;FA;;;{me})"),
            format!("D:P(A;;FA;;;{me})(A;;FA;;;WD)"),
            format!("D:P(A;;FR;;;{me})"),
            format!("D:P(D;;FA;;;{me})"),
            "D:P".to_owned(),
        ] {
            assert!(
                std::panic::catch_unwind(|| assert_owner_only_dacl(&bad, me)).is_err(),
                "{bad} must be rejected"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn akortd_owns_a_current_user_pipe_and_no_tcp_listener() {
        let probe = std::net::TcpListener::bind("127.0.0.1:0").expect("probe listener");
        let port = probe.local_addr().expect("probe addr").port();
        let own = tcp_listeners_of(std::process::id());
        assert!(
            own.iter().any(|row| row.contains(&format!(":{port} "))),
            "positive control: netstat sees this process's listener on {port}: {own:?}"
        );
        drop(probe);

        let sid = ipc::current_user_sid().expect("current sid");
        let pipe = ipc::windows_pipe_name_for_sid(&sid).expect("pipe name");
        let root = Root::new();
        let state = root.path().join("state");
        let mut akortd = Akortd::spawn(&state);
        assert_eq!(
            akortd.field("pipe"),
            Some(pipe.as_str()),
            "{}",
            akortd.ready
        );
        assert!(akortd.field("listen").is_none(), "{}", akortd.ready);
        akortd.assert_alive("before the netstat scan");
        assert_eq!(
            tcp_listeners_of(akortd.pid()),
            Vec::<String>::new(),
            "akortd holds no listening TCP socket"
        );

        assert_owner_only_dacl(&pipe_sddl_of(&pipe), &sid);
        assert!(
            ipc::NamedPipeListener::bind_current_user().is_err(),
            "first_pipe_instance refuses a second owner pipe while akortd serves"
        );
        akortd.assert_alive("after serving the named pipe");
    }

    /// Removes the Everyone grant this test adds, so a failed run never leaves a lax directory behind.
    struct RevokeEveryone(PathBuf);

    impl Drop for RevokeEveryone {
        fn drop(&mut self) {
            let _ = Command::new("icacls")
                .arg(&self.0)
                .args(["/remove:g", "*S-1-1-0"])
                .output();
        }
    }

    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .expect("read dir")
            .filter_map(|entry| entry.expect("entry").file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }

    fn assert_refused(dir: &Path, what: &str) {
        assert!(
            ipc::ensure_private_dir(dir).is_err(),
            "{what}: ensure_private_dir"
        );
        assert!(
            ipc::write_private_file(dir, SESSION_TOKEN_FILE, b"secret").is_err(),
            "{what}: write_private_file"
        );
        assert!(
            AkortDaemon::open(DaemonConfig::new(dir)).is_err(),
            "{what}: AkortDaemon::open"
        );
    }

    fn is_elevated() -> bool {
        run(
            "powershell",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)",
            ],
        )
        .trim()
        .eq_ignore_ascii_case("true")
    }

    #[test]
    fn verified_private_paths_are_owner_only_and_refuse_lax_or_redirected_dirs() {
        const ERROR_PRIVILEGE_NOT_HELD: i32 = 1314;
        let sid = ipc::current_user_sid().expect("current sid");
        let root = Root::new();

        let private = root.path().join("private");
        ipc::ensure_private_dir(&private).expect("create private dir");
        assert_owner_only_dacl(&sddl_of(&private.display().to_string()), &sid);
        ipc::write_private_file(&private, SESSION_TOKEN_FILE, b"first").expect("first write");
        ipc::write_private_file(&private, SESSION_TOKEN_FILE, b"second").expect("overwrite");
        assert_eq!(
            std::fs::read(private.join(SESSION_TOKEN_FILE)).expect("read"),
            b"second"
        );
        assert_eq!(entries(&private), vec![SESSION_TOKEN_FILE.to_owned()]);

        let lax = root.path().join("lax");
        ipc::ensure_private_dir(&lax).expect("create lax dir");
        let _revoke = RevokeEveryone(lax.clone());
        run(
            "icacls",
            &[&lax.display().to_string(), "/grant", "*S-1-1-0:(OI)(CI)(M)"],
        );
        let granted = sddl_of(&lax.display().to_string());
        assert!(
            granted.contains(";;;WD)"),
            "Everyone grant applied: {granted}"
        );
        assert_refused(&lax, "Everyone-writable dir");
        assert_eq!(entries(&lax), Vec::<String>::new(), "nothing written");
        assert_eq!(
            sddl_of(&lax.display().to_string()),
            granted,
            "a lax ACL is refused, never rewritten"
        );

        let target = root.path().join("target");
        ipc::ensure_private_dir(&target).expect("create junction target");
        let junction = root.path().join("junction");
        run(
            "cmd",
            &[
                "/C",
                "mklink",
                "/J",
                &junction.display().to_string(),
                &target.display().to_string(),
            ],
        );
        assert_refused(&junction, "directory junction");
        assert_eq!(
            entries(&target),
            Vec::<String>::new(),
            "nothing lands behind the junction"
        );

        let state = root.path().join("s");
        ipc::ensure_private_dir(&state).expect("create state dir");
        let canary = root.path().join("canary");
        std::fs::write(&canary, b"precious canary").expect("canary");
        let lock = state.join(akort_daemon_kernel::ipc::LOCK_FILE);
        match std::os::windows::fs::symlink_file(&canary, &lock) {
            Err(error) if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD) => {
                assert!(
                    !is_elevated(),
                    "an elevated runner must be able to plant the symlink: {error}"
                );
                eprintln!(
                    "skipping symlinked-lock check: symlinks need elevation or Developer Mode"
                );
            }
            Err(error) => panic!("plant lock symlink: {error}"),
            Ok(()) => {
                assert!(
                    AkortDaemon::open(DaemonConfig::new(&state)).is_err(),
                    "a planted lock symlink is refused"
                );
                assert_eq!(
                    std::fs::read(&canary).expect("read canary"),
                    b"precious canary"
                );
                assert!(
                    std::fs::symlink_metadata(&lock)
                        .expect("lock link")
                        .file_type()
                        .is_symlink()
                );
            }
        }
    }
}
