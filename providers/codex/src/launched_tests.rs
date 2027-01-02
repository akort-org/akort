//! Hosts started from a real process: what they are started on, when they are replaced and when they end.

use super::*;
use crate::test_support::short_root;
use crate::tests::uncontained;
use crate::tool_result_tests::{Recorder, Seen, attempt, claimed, item_event, reported};
use akort_daemon_kernel::test_support::{TempDir, key};
use std::os::unix::fs::PermissionsExt;

const LIMIT: Duration = Duration::from_secs(30);
const MOCK: &str = include_str!(
    "../../../daemon/daemon/tests/provider_adapters_e2e/fixtures/codex/mock-app-server.py"
);

struct Rig {
    dir: TempDir,
    config: CodexConfig,
    app: CodexAppServer,
}

impl Rig {
    fn new() -> Self {
        let dir = short_root();
        for name in ["s", "wt", "git"] {
            std::fs::create_dir(dir.0.join(name)).unwrap();
        }
        let binary = dir.0.join("mock-app-server.py");
        std::fs::write(&binary, MOCK).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = CodexConfig {
            binary,
            state_dir: dir.0.join("s/codex"),
            containment: uncontained(),
            ..CodexConfig::default()
        };
        let app = CodexAppServer::new(Arc::new(ProcfsHost), config.clone());
        Self { dir, config, app }
    }

    /// Another daemon on the same state, with nothing in memory.
    fn restarted(&self) -> CodexAppServer {
        CodexAppServer::new(Arc::new(ProcfsHost), self.config.clone())
    }

    fn spec(&self, fence: Option<&str>) -> LaunchSpec {
        LaunchSpec {
            cwd: self.dir.0.join("wt"),
            env: fence
                .map(|fence| (ENV_CHECKOUT_FENCE.to_owned(), fence.to_owned()))
                .into_iter()
                .collect(),
            account: Some(STAMP),
            ..LaunchSpec::default()
        }
    }

    async fn open(&self, spec: &LaunchSpec) -> (SessionBinding, SessionLaunch) {
        let key = key("a1", "codex", "acct");
        let prepared = bounded(self.app.prepare(&key, spec)).await.unwrap();
        let binding = SessionBinding::fresh(prepared);
        let launch = bounded(self.app.spawn(&key, spec, &binding)).await.unwrap();
        (binding, launch)
    }

    /// A host nothing reserved, as one left over from a hibernated session.
    async fn leftover(&self, spec: &LaunchSpec) -> String {
        let launcher = self.app.supervisor.launcher();
        let slot = host_slot("acct", "a1");
        let context = launcher
            .host_context(&key("a1", "codex", "acct"), spec)
            .unwrap();
        launcher.contexts.lock().insert(slot.clone(), context);
        let started = bounded(self.app.supervisor.ensure(&slot)).await.unwrap();
        started.control_channel_uri.clone()
    }

    /// Makes `uri`'s record that of a host which an older akortd started: it kept off only `names`, or had no such field.
    fn rewrite_as_older(&self, uri: &str, names: Option<&[&str]>) {
        let meta = self.app.supervisor.launcher().locate(uri).unwrap().meta;
        let bytes = std::fs::read(meta.join(HOST_FILE)).unwrap();
        let mut record: Value = serde_json::from_slice(&bytes).unwrap();
        let started = record.as_object_mut().unwrap().remove("kept_off");
        let all = [
            "agents.enabled",
            "features.goals",
            "tools.experimental_request_user_input.enabled",
            "trusted projects",
        ];
        assert_eq!(started, Some(json!(all)));
        if let Some(names) = names {
            record["kept_off"] = json!(names);
        }
        write_durably(&meta, HOST_FILE, record.to_string().as_bytes()).unwrap();
    }

    async fn prepared(&self, spec: &LaunchSpec) -> Result<String, PoolError> {
        let key = key("a1", "codex", "acct");
        let prepared = bounded(self.app.prepare(&key, spec)).await?;
        Ok(prepared.control_channel_uri.unwrap())
    }

    /// An exited host counts as running until its parent reaps it, so its exit is watched and the reaping awaited.
    async fn gone(&self, uri: &str) -> bool {
        let launcher = self.app.supervisor.launcher();
        let record = launcher.recorded_host(uri).unwrap();
        let proof = HostProof {
            host: launcher.host.clone(),
            pid: record.pid,
            start_identity: record.start_identity.clone(),
            grace: Duration::from_millis(200),
        };
        if !proof.exited().await {
            return false;
        }
        bounded(async {
            while !launcher.host_exited(&record) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        true
    }
}

impl Drop for Rig {
    /// Hosts outlive their adapter, so a failed test must not leave one.
    fn drop(&mut self) {
        for entry in std::fs::read_dir(&self.config.state_dir)
            .into_iter()
            .flatten()
            .flatten()
        {
            if let Ok(record) = CodexLauncher::record_of(&entry.path()) {
                let leader = SessionLaunch {
                    pid: Some(record.pid),
                    start_identity: Some(record.start_identity),
                    external_session_id: String::new(),
                    control_channel_uri: None,
                    session_bind_token: String::new(),
                    process_group_token: None,
                };
                let _ = terminate_verified(&ProcfsHost, &leader);
            }
        }
    }
}

const STAMP: AccountStamp = AccountStamp {
    generation: 3,
    credential_epoch: 2,
};

async fn bounded<T>(work: impl Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, work).await.expect("in time")
}

#[tokio::test]
async fn terminate_ends_the_host_only_with_its_last_session_and_the_unbind_stays_proven() {
    let rig = Rig::new();
    let key = key("a1", "codex", "acct");
    let (first, a) = rig.open(&rig.spec(None)).await;
    let (second, b) = rig.open(&rig.spec(None)).await;
    let uri = a.control_channel_uri.clone().unwrap();
    assert_eq!(b.control_channel_uri.as_ref(), Some(&uri));

    let ended = bounded(rig.app.terminate(&a)).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(!rig.gone(&uri).await, "another session is open");
    let ended = bounded(rig.app.terminate(&b)).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(rig.gone(&uri).await);

    let restarted = rig.restarted();
    for binding in [&first, &second] {
        assert_eq!(
            bounded(restarted.reattach(&key, binding)).await,
            Err(ReattachRefused::Absent)
        );
    }
    assert_eq!(
        bounded(restarted.terminate(&b)).await,
        Ok(TerminateOutcome::NotRunning),
        "a repeat reads the record of the retired host"
    );
    let launcher = restarted.supervisor.launcher();
    assert_eq!(launcher.proven_gone(&uri).await, Ok(true));
}

#[tokio::test]
async fn a_detached_terminate_ends_the_host_and_a_live_one_is_not_proven_gone() {
    let rig = Rig::new();
    let (_, launch) = rig.open(&rig.spec(None)).await;
    let uri = launch.control_channel_uri.clone().unwrap();
    let restarted = rig.restarted();
    let launcher = restarted.supervisor.launcher();
    assert_eq!(launcher.proven_gone(&uri).await, Ok(false));
    let ended = bounded(restarted.terminate(&launch)).await;
    assert_eq!(ended, Ok(TerminateOutcome::NotRunning));
    assert!(rig.gone(&uri).await);
    std::fs::remove_file(launcher.locate(&uri).unwrap().meta.join(HOST_FILE)).unwrap();
    assert!(launcher.proven_gone(&uri).await.is_err());
}

#[tokio::test]
async fn a_failed_resume_spawns_on_the_same_binding_and_terminate_then_ends_the_host() {
    let rig = Rig::new();
    let key = key("a1", "codex", "acct");
    let spec = rig.spec(None);
    let prepared = bounded(rig.app.prepare(&key, &spec)).await.unwrap();
    let binding = SessionBinding::fresh(prepared);
    let missing = bounded(rig.app.resume(&key, &spec, "no-such-thread", &binding)).await;
    assert!(
        matches!(missing, Err(PoolError::ResumeUnsupported(_))),
        "{missing:?}"
    );
    let launch = bounded(rig.app.spawn(&key, &spec, &binding)).await.unwrap();
    let slot = host_slot("acct", "a1");
    rig.app
        .supervisor
        .reserve_binding(&slot, &binding, &spec.ticket)
        .await
        .unwrap();
    let uri = launch.control_channel_uri.clone().unwrap();
    let meta = rig.app.supervisor.launcher().locate(&uri).unwrap().meta;
    let record = Bindings(&meta).open_record(&binding).unwrap();
    assert_eq!(record.thread_id, Some(launch.external_session_id.clone()));
    bounded(rig.app.terminate(&launch)).await.unwrap();
    assert!(rig.gone(&uri).await);
}

#[tokio::test]
async fn an_idle_host_started_on_other_folders_is_replaced_and_a_busy_one_refuses() {
    let rig = Rig::new();
    let old = rig.leftover(&rig.spec(None)).await;
    assert_eq!(rig.prepared(&rig.spec(None)).await, Ok(old.clone()));
    drop(rig);

    let rig = Rig::new();
    let old = rig.leftover(&rig.spec(None)).await;
    let worktree = rig.dir.0.join("wt");
    // Moved aside rather than deleted, so its inode is not reused.
    std::fs::rename(&worktree, rig.dir.0.join("old")).unwrap();
    std::fs::create_dir(&worktree).unwrap();
    let (_, launch) = rig.open(&rig.spec(None)).await;
    let new = launch.control_channel_uri.clone().unwrap();
    assert_ne!(new, old);
    assert!(rig.gone(&old).await);

    let refused = rig.prepared(&rig.spec(Some("a1:2"))).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains("a1:2")),
        "{refused:?}"
    );
    assert!(!rig.gone(&new).await);
    bounded(rig.app.terminate(&launch)).await.unwrap();
    let fenced = rig.prepared(&rig.spec(Some("a1:2"))).await.unwrap();
    assert_ne!(fenced, new);
}

#[test]
fn a_folder_is_named_to_codex_exactly_or_the_launch_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let named = |name: &[u8]| {
        let folder = Path::new("/gone").join(OsStr::from_bytes(name));
        crate::session::project::nothing_trusted(&folder)
    };
    for (name, written) in [
        ("a b.c=d", r#""/gone/a b.c=d""#),
        ("a\"b\\c", r#""/gone/a\"b\\c""#),
        ("a\nb\u{7f}", r#""/gone/a\nb\u007f""#),
        ("ä", r#""/gone/ä""#),
    ] {
        let off = r#"={trust_level="untrusted"}"#;
        let all = format!(r#"projects={{"/"{off},"/gone"{off},{written}{off}}}"#);
        assert_eq!(named(name.as_bytes()), Ok(all), "{name:?}");
    }
    for name in [&b"a\xff"[..], b"is marked as untrusted"] {
        let refused = named(name);
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(why)) if why.contains("Rename the folder")),
            "{refused:?}"
        );
    }
    println!("variants: 6");
}

#[test]
fn each_setting_is_confirmed_only_by_its_own_answer() {
    let answer = |agents: Value, goals: Value, source: Value| {
        json!({
            "config": { "agents": { "enabled": agents }, "features": { "goals": goals } },
            "origins": { "tools.experimental_request_user_input.enabled": { "name": { "type": source } } },
        })
    };
    let (off, flags) = (json!(false), json!("sessionFlags"));
    let question = "tools.experimental_request_user_input.enabled";
    let cases = [
        (answer(off.clone(), off.clone(), flags.clone()), vec![]),
        (
            answer(off.clone(), off.clone(), off.clone()),
            vec![question],
        ),
        (
            answer(off.clone(), off.clone(), json!("user")),
            vec![question],
        ),
        (
            answer(flags.clone(), off.clone(), flags.clone()),
            vec!["agents.enabled"],
        ),
        (
            answer(off.clone(), flags.clone(), flags),
            vec!["features.goals"],
        ),
        (
            Value::Null,
            vec!["agents.enabled", "features.goals", question],
        ),
    ];
    for (config, expected) in cases {
        assert_eq!(launcher::unconfirmed(&config), expected, "{config}");
    }
    println!("variants: 6");
}

#[tokio::test]
async fn a_host_started_with_other_settings_takes_no_further_turn_and_is_replaced() {
    for names in [
        None,
        Some(&["agents.enabled", "features.goals"][..]),
        Some(&["agents.enabled", "features.goals", "trusted projects"][..]),
    ] {
        let rig = Rig::new();
        let spec = rig.spec(None);
        let (_, launch) = rig.open(&spec).await;
        let uri = launch.control_channel_uri.clone().unwrap();
        assert_eq!(rig.restarted().launched_account(&launch), Some(STAMP));
        rig.rewrite_as_older(&uri, names);
        assert_eq!(
            rig.restarted().launched_account(&launch),
            None,
            "without an account the next message relaunches the session: {names:?}"
        );
        bounded(rig.app.terminate(&launch)).await.unwrap();
        assert!(rig.gone(&uri).await);

        let old = rig.leftover(&spec).await;
        rig.rewrite_as_older(&old, names);
        let new = rig.prepared(&spec).await.unwrap();
        assert_ne!(new, old, "{names:?}");
        assert!(rig.gone(&old).await);
    }
    println!("variants: 3");
}

#[tokio::test]
async fn attachments_and_account_are_answered_from_the_host_record_after_a_restart() {
    let rig = Rig::new();
    let (_, launch) = rig.open(&rig.spec(None)).await;
    let newer = LaunchSpec {
        account: Some(AccountStamp {
            credential_epoch: 9,
            ..STAMP
        }),
        ..rig.spec(None)
    };
    let (_, joined) = rig.open(&newer).await;
    let restarted = rig.restarted();
    for app in [&rig.app, &restarted] {
        for launch in [&launch, &joined] {
            assert_eq!(app.attachments_readable(launch), Ok(()), "no sandbox");
            assert_eq!(
                app.launched_account(launch),
                Some(STAMP),
                "the host's process still runs on the login it was started with"
            );
        }
    }
    let uri = launch.control_channel_uri.as_deref().unwrap();
    let meta = restarted.supervisor.launcher().locate(uri).unwrap().meta;
    let host_file = meta.join(HOST_FILE);
    let whole = std::fs::read(&host_file).unwrap();
    std::fs::remove_file(&host_file).unwrap();
    assert_eq!(
        restarted.attachments_readable(&launch),
        Err(NOT_READABLE.into())
    );
    assert_eq!(restarted.launched_account(&launch), None);
    std::fs::write(&host_file, whole).unwrap();
}

#[test]
fn a_bad_checkout_folder_refuses_the_launch_and_names_the_variable() {
    let rig = Rig::new();
    let launcher = rig.app.supervisor.launcher();
    let context = |value: String| {
        let mut spec = rig.spec(None);
        spec.env.insert(ENV_CHECKOUT_RW_DIRS.to_owned(), value);
        launcher.host_context(&key("a1", "codex", "acct"), &spec)
    };
    let list = |path: &Path| json!([path]).to_string();
    for bad in [
        "not json".to_owned(),
        "{}".to_owned(),
        json!(["relative"]).to_string(),
        list(&rig.dir.0.join("missing")),
        list(&rig.dir.0.join("s")),
        list(&rig.dir.0),
    ] {
        let refused = context(bad.clone()).map(drop);
        assert!(
            matches!(&refused, Err(PoolError::LaunchRefused(reason)) if reason.contains(ENV_CHECKOUT_RW_DIRS)),
            "{bad}: {refused:?}"
        );
    }
    let git = rig.dir.0.join("git");
    let good = context(list(&git)).unwrap();
    let (state, home) = (rig.dir.0.join("s"), rig.dir.0.join("home"));
    std::fs::create_dir(&home).unwrap();
    let sandbox = launcher
        .sandbox(&good, &state, &rig.dir.0.join("sock"), &home)
        .unwrap();
    assert!(sandbox.allowed_rw_paths.contains(&git));
}

#[tokio::test]
async fn git_works_in_a_linked_worktree_inside_the_real_sandbox() {
    let policy = ContainmentPolicy::new();
    if let Err(reason) = akort_daemon_containment::containment::probe_containment_available(&policy)
    {
        akort_daemon_kernel::test_support::without_rig(format!(
            "no sandbox on this host: {reason}"
        ));
        return;
    }
    let mut rig = Rig::new();
    rig.config.binary = PathBuf::from("/bin/sh");
    rig.config.containment = policy.clone();
    let app = rig.restarted();
    let (main, linked) = (rig.dir.0.join("git"), rig.dir.0.join("linked"));
    let git = |args: &[&str]| {
        let done = std::process::Command::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .arg("-C")
            .arg(&main)
            .args(args)
            .output()
            .unwrap();
        assert!(done.status.success(), "{args:?}: {done:?}");
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "first"]);
    git(&["worktree", "add", "-q", linked.to_str().unwrap()]);

    let mut spec = rig.spec(None);
    spec.cwd = linked.clone();
    let dirs = json!([main.join(".git")]).to_string();
    spec.env.insert(ENV_CHECKOUT_RW_DIRS.to_owned(), dirs);
    let launcher = app.supervisor.launcher();
    let state = std::fs::canonicalize(rig.dir.0.join("s")).unwrap();
    let agent_home = ensure_agent_home_dir(&state, "a1").unwrap();
    let (socket_dir, home) = (agent_home.join("sock"), agent_home.join("codex"));
    for dir in [&socket_dir, &home] {
        std::fs::DirBuilder::new().mode(0o700).create(dir).unwrap();
    }
    let context = launcher
        .host_context(&key("a1", "codex", "acct"), &spec)
        .unwrap();
    let sandbox = launcher
        .sandbox(&context, &state, &socket_dir, &home)
        .unwrap();
    let script = "set -e; cd \"$1\"; git status; echo new > file; git add file; \
        git -c user.name=t -c user.email=t@example.invalid commit -q -m second; git log --oneline > log";
    let args = ["-c", script, "sh", linked.to_str().unwrap()];
    let errors = rig.dir.0.join("errors");
    let io = SpawnIo {
        stdin: Stdio::null(),
        stdout: Stdio::null(),
        stderr: std::fs::File::create(&errors).unwrap().into(),
    };
    let launched = spawn_contained(&policy, &sandbox, Path::new("/bin/sh"), &args, io).unwrap();
    let mut launched = bounded(launched.ready_async()).await.unwrap();
    let status = bounded(launched.child.wait()).await.unwrap();
    let errors = std::fs::read_to_string(errors).unwrap();
    assert!(status.success(), "{status:?}: {errors}");
    let log = std::fs::read_to_string(linked.join("log")).unwrap();
    assert!(log.contains("second") && log.contains("first"), "{log}");
}

/// The fields of every warning, one line each.
#[derive(Clone, Default)]
struct Warnings(Arc<Mutex<Vec<String>>>);

struct Fields(String);

impl tracing::field::Visit for Fields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push_str(&format!("{field}={value:?} "));
    }
}

impl tracing::Subscriber for Warnings {
    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        *metadata.level() == tracing::Level::WARN
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        self.0.lock().push(fields.0);
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

/// One session, what its observer hears, and the warnings of codex's own turns.
struct Talk {
    rig: Rig,
    launch: SessionLaunch,
    seen: mpsc::UnboundedReceiver<(String, Seen)>,
    warnings: Warnings,
    _second: tracing::Dispatch,
    _default: tracing::subscriber::DefaultGuard,
}

impl Talk {
    async fn new() -> Self {
        let warnings = Warnings::default();
        // With one live dispatcher, a parallel test without a subscriber could cache the callsite as disabled.
        let _second = tracing::Dispatch::new(warnings.clone());
        let _default = tracing::subscriber::set_default(warnings.clone());
        let mut rig = Rig::new();
        let (heard, seen) = mpsc::unbounded_channel();
        rig.app = rig.restarted().with_observer(Arc::new(Recorder(heard)));
        let (_, launch) = rig.open(&rig.spec(None)).await;
        Self {
            rig,
            launch,
            seen,
            warnings,
            _second,
            _default,
        }
    }

    /// Sends `text` and returns all that the chat shows until its turn is settled.
    async fn say(&mut self, name: &str, text: &str) -> String {
        let turn = TurnRequest {
            attempt: attempt(name),
            thread_id: "thread".into(),
            text: text.into(),
            replay: None,
        };
        bounded(self.rig.app.deliver_turn(&self.launch, &turn))
            .await
            .unwrap();
        let mut shown = String::new();
        loop {
            let (intent_key, seen) = bounded(self.seen.recv()).await.unwrap();
            assert_eq!(intent_key, name, "{seen:?}");
            match seen {
                Seen::Text(text) => shown.push_str(&text),
                Seen::Settled(outcome) => {
                    assert_eq!(outcome, TurnOutcome::Completed);
                    return shown;
                }
                _ => {}
            }
        }
    }

    fn own_turns(&self) -> u32 {
        let sessions = self.rig.app.sessions.lock();
        let session = &sessions[&self.launch.session_bind_token];
        session.core.own_turns.load(Ordering::Relaxed)
    }

    fn warned(&self) -> Vec<String> {
        let lines = self.warnings.0.lock().clone();
        lines
            .into_iter()
            .filter(|line| line.contains("codex_turn_nobody_asked_for"))
            .collect()
    }
}

#[tokio::test]
async fn turns_that_codex_starts_by_itself_are_warned_of_and_never_shown() {
    let mut talk = Talk::new().await;
    assert_eq!(talk.say("first", "busy one").await, "busy#0 one#1 ");
    assert_eq!(talk.say("second", "and two").await, "and#0 two#1 ");
    assert_eq!(talk.own_turns(), 5);
    let warned = talk.warned();
    assert_eq!(warned.len(), 3, "the first, then each doubling: {warned:?}");
    for (line, turns) in warned.iter().zip([1, 2, 4]) {
        let conversation = format!("conversation={} ", talk.launch.external_session_id);
        for part in [
            "agent_id=a1 ",
            &conversation,
            &format!("turns={turns} "),
            "tokens=14 ",
        ] {
            assert!(line.contains(part), "{part}: {line}");
        }
        assert!(!line.contains("nobody asked"), "no text: {line}");
    }
    assert!(talk.seen.try_recv().is_err(), "nothing else is shown");
}

#[tokio::test]
async fn our_turn_whose_answer_comes_after_its_end_is_not_counted_as_codexs_own() {
    let mut talk = Talk::new().await;
    assert_eq!(talk.say("first", "late one").await, "late#0 one#1 ");
    assert_eq!((talk.own_turns(), talk.warned()), (0, Vec::new()));
}

#[tokio::test]
async fn forgetting_unfinished_messages_is_warned_of_and_no_word_of_codexs_is_logged() {
    let warnings = Warnings::default();
    let _second = tracing::Dispatch::new(warnings.clone());
    let _default = tracing::subscriber::set_default(warnings.clone());
    let message = |id: u32| json!({ "type": "agentMessage", "id": id.to_string(), "text": "private", "delivery": "private" });
    let mut events = vec![claimed("t1", "one", ClaimOrigin::Delivered)];
    events.extend((0..1025).map(|id| item_event("item/started", "t1", message(id))));
    events.push(item_event("item/completed", "t1", message(1024)));
    assert_eq!(reported(events).await.len(), 1);
    let lines = warnings.0.lock().clone();
    let of = |code: &str| lines.iter().filter(|line| line.contains(code)).count();
    assert_eq!(of("codex_messages_forgotten"), 1, "{lines:?}");
    assert_eq!(of("count=1024 "), 1, "{lines:?}");
    assert_eq!(of("kind=\"other\""), 1, "{lines:?}");
    assert_eq!(of("private"), 0, "{lines:?}");
}

/// Known limit: what codex had written in its own turn before our message joined it is shown too.
#[tokio::test]
async fn a_message_of_ours_that_joins_codexs_own_turn_is_answered_and_not_counted() {
    let mut talk = Talk::new().await;
    assert_eq!(talk.say("first", "linger one").await, "linger#0 one#1 ");
    let shown = talk.say("second", "it joins").await;
    assert!(shown.starts_with("nobody asked"), "{shown:?}");
    assert!(shown.ends_with("it#0 joins#1 "), "{shown:?}");
    assert_eq!((talk.own_turns(), talk.warned()), (0, Vec::new()));
}
