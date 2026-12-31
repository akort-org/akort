//! What a launch gets of its account, and where its agent may connect because of it.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use parking_lot::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};
use zeroize::Zeroizing;

use super::*;
use crate::Io;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::mcp::{ExternalMcpPool, McpTokenAuthority};
use crate::pool::{
    Prepared, ReattachRefused, Reattached, RuntimeAdapter, RuntimeClass, SessionBinding,
    SessionLaunch, TerminateOutcome, UpstreamGrant, in_process_launch,
};
use crate::routing::accounts::{
    SourceBinding, advance_credential_epoch, credential_state_at, register_source,
};

const LIMIT: Duration = Duration::from_secs(20);
const RECORDED: AccountStamp = AccountStamp {
    generation: 70,
    credential_epoch: 71,
};

type Resolved = Result<Option<Arc<UpstreamGrant>>, String>;

/// Answers what the test set for an account, `None` for any other, and counts the questions.
#[derive(Default)]
struct Upstreams {
    answers: Mutex<BTreeMap<String, Resolved>>,
    asked: Mutex<usize>,
}

impl Upstreams {
    fn set(&self, account: &str, answer: Resolved) {
        self.answers.lock().insert(account.to_owned(), answer);
    }
}

impl UpstreamSource for Upstreams {
    fn resolve<'a>(&'a self, account_key: &'a str) -> Io<'a, Resolved> {
        *self.asked.lock() += 1;
        let answer = self.answers.lock().get(account_key).cloned();
        Box::pin(async move { answer.unwrap_or(Ok(None)) })
    }
}

type Seen = (
    &'static str,
    Option<Arc<UpstreamGrant>>,
    Option<AccountStamp>,
);

/// Records what each step of a launch was given; a resume always falls back to a spawn.
struct Probe {
    adapter_key: &'static str,
    seen: Mutex<Vec<Seen>>,
}

impl Probe {
    fn record(&self, step: &'static str, spec: &LaunchSpec) {
        self.seen
            .lock()
            .push((step, spec.upstream.clone(), spec.account));
    }
}

impl RuntimeAdapter for Probe {
    fn adapter_key(&self) -> &'static str {
        self.adapter_key
    }

    fn runtime_class(&self) -> RuntimeClass {
        RuntimeClass::InProcess
    }

    fn prepare<'a>(
        &'a self,
        _key: &'a SessionKey,
        spec: &'a LaunchSpec,
    ) -> Io<'a, Result<Prepared, PoolError>> {
        self.record("prepare", spec);
        Box::pin(async { Ok(Prepared::default()) })
    }

    fn spawn<'a>(
        &'a self,
        _key: &'a SessionKey,
        spec: &'a LaunchSpec,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.record("spawn", spec);
        Box::pin(async move { Ok(in_process_launch("ext".into(), binding)) })
    }

    fn resume<'a>(
        &'a self,
        _key: &'a SessionKey,
        spec: &'a LaunchSpec,
        _external_session_id: &'a str,
        _binding: &'a SessionBinding,
    ) -> Io<'a, Result<SessionLaunch, PoolError>> {
        self.record("resume", spec);
        Box::pin(async { Err(PoolError::ResumeUnsupported("probe".into())) })
    }

    fn reattach<'a>(
        &'a self,
        _key: &'a SessionKey,
        binding: &'a SessionBinding,
    ) -> Io<'a, Result<Reattached, ReattachRefused>> {
        Box::pin(async move {
            Ok(Reattached {
                launch: in_process_launch("ext".into(), binding),
                session_gen: binding.session_gen,
            })
        })
    }

    fn terminate<'a>(
        &'a self,
        _launch: &'a SessionLaunch,
    ) -> Io<'a, Result<TerminateOutcome, PoolError>> {
        Box::pin(async { Ok(TerminateOutcome::NotRunning) })
    }

    fn launched_account(&self, _launch: &SessionLaunch) -> Option<AccountStamp> {
        Some(RECORDED)
    }
}

struct Rig {
    daemon: Arc<AkortDaemon>,
    upstreams: Arc<Upstreams>,
    sockets: Arc<AgentSockets>,
    probe: Arc<Probe>,
    adapter: WithAgentSockets,
    _dir: TempDir,
}

impl Rig {
    /// Accounts `one` and `two` have source rows; every other account has none.
    async fn new(adapter_key: &'static str, policy: EgressPolicy) -> Self {
        let id = uuid::Uuid::now_v7().to_string();
        // Short root keeps agent-sockets/<agent>/*.sock under SUN_LEN.
        let dir = TempDir(PathBuf::from(format!("/tmp/akl-{}", &id[id.len() - 10..])));
        std::fs::create_dir_all(&dir.0).unwrap();
        let daemon =
            AkortDaemon::open(DaemonConfig::new(dir.0.join("state")).with_clock(ts::clock()))
                .unwrap();
        daemon
            .host(|tx| {
                for account in ["one", "two"] {
                    register_source(tx, "claude", account, account, 0, SourceBinding::OwnHome)
                        .expect("source");
                }
                Ok(())
            })
            .await
            .expect("host")
            .expect("accounts");
        let gateway = McpGateway::new(
            daemon.clone(),
            McpTokenAuthority::new().unwrap(),
            ExternalMcpPool::new(),
        );
        let upstreams = Arc::new(Upstreams::default());
        let sockets = AgentSockets::with_upstreams(
            daemon.state_dir().to_path_buf(),
            gateway,
            Some(policy),
            upstreams.clone(),
        );
        let probe = Arc::new(Probe {
            adapter_key,
            seen: Mutex::default(),
        });
        let adapter = WithAgentSockets::new(probe.clone(), sockets.clone());
        Self {
            daemon,
            upstreams,
            sockets,
            probe,
            adapter,
            _dir: dir,
        }
    }

    fn stamp(&self, account: &str) -> AccountStamp {
        let state = credential_state_at(self.daemon.state_dir(), account)
            .expect("readable")
            .expect("row");
        AccountStamp {
            generation: state.generation,
            credential_epoch: state.epoch,
        }
    }

    fn grant(
        &self,
        account: &str,
        base_url: String,
        loopback: Option<SocketAddr>,
    ) -> UpstreamGrant {
        UpstreamGrant {
            account_key: account.to_owned(),
            generation: self.stamp(account).generation,
            base_url,
            client_key: Zeroizing::new(format!("key-of-{account}")),
            loopback,
        }
    }

    /// Lets `account` run through the loopback proxy at `address`.
    fn proxy(&self, account: &str, address: SocketAddr) -> Arc<UpstreamGrant> {
        let grant = Arc::new(self.grant(account, format!("http://{address}"), Some(address)));
        self.upstreams.set(account, Ok(Some(grant.clone())));
        grant
    }

    fn agent_dir(&self, agent: &str) -> PathBuf {
        self.daemon.state_dir().join("agent-sockets").join(agent)
    }

    async fn connect(&self, agent: &str) -> UnixStream {
        let socket = self.agent_dir(agent).join(EGRESS_SOCKET_FILE);
        tokio::time::timeout(LIMIT, UnixStream::connect(socket))
            .await
            .expect("in time")
            .expect("egress.sock accepts")
    }

    /// The status the agent's egress answers for a request to `to`.
    async fn status(&self, agent: &str, to: SocketAddr) -> u16 {
        let mut stream = self.connect(agent).await;
        let request =
            format!("GET http://{to}/ HTTP/1.1\r\nHost: {to}\r\nConnection: close\r\n\r\n");
        let mut answer = String::new();
        tokio::time::timeout(LIMIT, async {
            stream.write_all(request.as_bytes()).await.unwrap();
            stream.read_to_string(&mut answer).await.unwrap();
        })
        .await
        .expect("answered in time");
        answer
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or_else(|| panic!("no status in {answer:?}"))
    }

    async fn finish(self) {
        tokio::time::timeout(LIMIT, self.sockets.shutdown())
            .await
            .expect("stopped in time");
        self.daemon.shutdown();
    }
}

/// A server on its own loopback port that answers every request with 200.
async fn server() -> SocketAddr {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0u8; 4096];
                let _ = stream.read(&mut request).await;
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                    )
                    .await;
            });
        }
    });
    address
}

fn key(agent: &str, account: &str) -> SessionKey {
    ts::key(agent, "claude", account)
}

fn binding() -> SessionBinding {
    SessionBinding::fresh(Prepared::default())
}

fn refusal<T: std::fmt::Debug>(outcome: Result<T, PoolError>) -> String {
    match outcome {
        Err(PoolError::LaunchRefused(reason)) => reason,
        other => panic!("not refused: {other:?}"),
    }
}

/// T10.
#[tokio::test]
async fn only_the_granted_agent_reaches_exactly_the_granted_port() {
    let rig = Rig::new("probe", EgressPolicy::new()).await;
    let (trusted, other) = (server().await, server().await);
    rig.proxy("one", trusted);
    let (a, b) = (key("a", "one"), key("b", "two"));
    rig.adapter
        .prepare(&a, &LaunchSpec::default())
        .await
        .unwrap();
    rig.adapter
        .prepare(&b, &LaunchSpec::default())
        .await
        .unwrap();

    assert_eq!(rig.status("a", trusted).await, 200);
    assert_eq!(rig.status("a", other).await, 403, "another port");
    assert_eq!(rig.status("b", trusted).await, 403, "another agent");
    rig.finish().await;
}

#[tokio::test]
async fn a_changed_address_closes_and_rebinds_the_agents_egress_before_the_launch() {
    let rig = Rig::new("probe", EgressPolicy::new()).await;
    let (old, new) = (server().await, server().await);
    let a = key("a", "one");
    rig.proxy("one", old);
    let first = LaunchSpec::default();
    rig.adapter.prepare(&a, &first).await.unwrap();
    assert_eq!(rig.status("a", old).await, 200);
    let mut open = rig.connect("a").await;

    rig.proxy("one", new);
    let second = LaunchSpec::default();
    rig.adapter.prepare(&a, &second).await.unwrap();
    let mut rest = Vec::new();
    // Closed either way: an end of file or a reset.
    let _ = tokio::time::timeout(LIMIT, open.read_to_end(&mut rest))
        .await
        .expect("the old egress closed its connections");
    assert_eq!(rig.status("a", new).await, 200);
    assert_eq!(rig.status("a", old).await, 403);

    let late = rig.adapter.spawn(&a, &first, &binding()).await;
    assert!(refusal(late).contains("another launch of agent a"));
    rig.adapter.spawn(&a, &second, &binding()).await.unwrap();
    assert_eq!(
        rig.status("a", new).await,
        200,
        "the late launch took nothing"
    );

    rig.upstreams.set("one", Ok(None));
    rig.adapter
        .prepare(&a, &LaunchSpec::default())
        .await
        .unwrap();
    assert_eq!(rig.status("a", new).await, 403, "trust ends with the proxy");
    rig.finish().await;
}

#[tokio::test]
async fn every_step_of_a_launch_gets_one_grant_and_two_launches_never_mix() {
    let rig = Rig::new("probe", EgressPolicy::new()).await;
    let address = server().await;
    let a = key("a", "one");
    let old = rig.proxy("one", address);
    let first = LaunchSpec::default();
    rig.adapter.prepare(&a, &first).await.unwrap();

    let mut rotated = rig.grant("one", format!("http://{address}"), Some(address));
    rotated.client_key = Zeroizing::new("rotated".into());
    let rotated = Arc::new(rotated);
    rig.upstreams.set("one", Ok(Some(rotated.clone())));
    let second = LaunchSpec::default();
    rig.adapter.prepare(&a, &second).await.unwrap();

    // The daemon changes the spec between the steps; the ticket still names the attempt.
    let mut joined = first.clone();
    joined.env.insert("ADDED".into(), "later".into());
    let _ = rig.adapter.resume(&a, &joined, "ext", &binding()).await;
    rig.adapter.spawn(&a, &joined, &binding()).await.unwrap();
    rig.adapter.spawn(&a, &second, &binding()).await.unwrap();

    let stamp = Some(rig.stamp("one"));
    let expected = [
        ("prepare", &old),
        ("prepare", &rotated),
        ("resume", &old),
        ("spawn", &old),
        ("spawn", &rotated),
    ];
    let seen = std::mem::take(&mut *rig.probe.seen.lock());
    assert_eq!(seen.len(), expected.len());
    for ((step, upstream, account), (wanted_step, wanted)) in seen.iter().zip(expected) {
        assert_eq!((*step, *account), (wanted_step, stamp));
        let upstream = upstream.as_ref().expect("a grant");
        assert!(Arc::ptr_eq(upstream, wanted), "{step}: another grant");
    }
    assert_eq!(*rig.upstreams.asked.lock(), 2, "once per launch");

    assert_eq!(rig.sockets.launches.len(), 2);
    drop((first, joined));
    assert_eq!(rig.sockets.launches.len(), 1, "dropped with its attempt");
    drop(second);
    assert_eq!(rig.sockets.launches.len(), 0);
    rig.finish().await;
}

#[tokio::test]
async fn a_launch_carries_the_account_numbers_of_its_first_step() {
    let rig = Rig::new("probe", EgressPolicy::new()).await;
    let a = key("a", "one");
    let before = rig.stamp("one");
    let first = LaunchSpec::default();
    rig.adapter.prepare(&a, &first).await.unwrap();
    rig.daemon
        .host(|tx| {
            advance_credential_epoch(tx.sql, "one").expect("epoch");
            Ok(())
        })
        .await
        .expect("host")
        .expect("advanced");
    let after = rig.stamp("one");
    assert_eq!(after.credential_epoch, before.credential_epoch + 1);

    let _ = rig.adapter.resume(&a, &first, "ext", &binding()).await;
    rig.adapter.spawn(&a, &first, &binding()).await.unwrap();
    let unprepared = LaunchSpec::default();
    rig.adapter
        .spawn(&a, &unprepared, &binding())
        .await
        .unwrap();
    let no_row = LaunchSpec::default();
    rig.adapter
        .prepare(&key("a", "unregistered"), &no_row)
        .await
        .unwrap();

    assert_eq!(
        *rig.probe.seen.lock(),
        vec![
            ("prepare", None, Some(before)),
            ("resume", None, Some(before)),
            ("spawn", None, Some(before)),
            ("spawn", None, Some(after)),
            ("prepare", None, None),
        ]
    );
    rig.finish().await;
}

#[tokio::test]
async fn a_launch_is_refused_without_a_grant_that_fits_its_account() {
    let rig = Rig::new("probe", EgressPolicy::new()).await;
    let a = key("a", "one");
    let address: SocketAddr = "127.0.0.1:9".parse().unwrap();
    let grant = |account: &str| rig.grant(account, format!("http://{address}"), Some(address));

    let mut newer = grant("one");
    newer.generation += 1;
    for (answer, reason) in [
        (Err("account one is turned off".to_owned()), "turned off"),
        (Ok(Some(Arc::new(newer))), "account one changed"),
        (Ok(Some(Arc::new(grant("two")))), "cannot serve account one"),
    ] {
        rig.upstreams.set("one", answer);
        let shown = refusal(rig.adapter.prepare(&a, &LaunchSpec::default()).await);
        assert!(shown.contains(reason), "{shown}");
    }
    assert!(rig.probe.seen.lock().is_empty(), "nothing was launched");
    assert_eq!(rig.sockets.launches.len(), 0);
    rig.finish().await;
}

#[tokio::test]
async fn an_https_proxy_on_a_private_address_needs_the_trusted_egress_flag() {
    let address: SocketAddr = "10.1.2.3:8443".parse().unwrap();
    let closed = Rig::new("probe", EgressPolicy::new()).await;
    let a = key("a", "one");
    let grant = Arc::new(closed.grant("one", format!("https://{address}"), None));
    closed.upstreams.set("one", Ok(Some(grant.clone())));
    let shown = refusal(closed.adapter.prepare(&a, &LaunchSpec::default()).await);
    assert!(shown.contains("--egress-trusted 10.1.2.3:8443"), "{shown}");
    assert!(!shown.contains("key-of-one"), "{shown}");
    closed.finish().await;

    let open = Rig::new("probe", EgressPolicy::new().with_trusted_upstream(address)).await;
    open.upstreams.set("one", Ok(Some(grant)));
    open.adapter
        .prepare(&a, &LaunchSpec::default())
        .await
        .expect("the operator allowed it");
    open.finish().await;
}

#[test]
fn only_a_granted_loopback_proxy_gets_the_long_wait_for_headers() {
    let operator: SocketAddr = "10.0.0.1:443".parse().unwrap();
    let granted: SocketAddr = "127.0.0.1:8317".parse().unwrap();
    let base = EgressPolicy::new().with_trusted_upstream(operator);
    let plain = egress::policy_for(&base, None);
    assert_eq!(plain.request_timeout, base.request_timeout);
    assert_eq!(plain.trusted_upstreams, [operator].into());
    let proxied = egress::policy_for(&base, Some(granted));
    assert_eq!(proxied.request_timeout, Duration::from_secs(600));
    assert_eq!(proxied.trusted_upstreams, [operator, granted].into());
}

#[tokio::test]
async fn ensure_keeps_a_private_attachments_folder_beside_live_listeners() {
    let rig = Rig::new("probe", EgressPolicy::new()).await;
    let folder = rig.agent_dir("a").join("attachments");
    let mode = || std::fs::metadata(&folder).unwrap().permissions().mode() & 0o7777;
    let set = |mode| {
        std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    rig.sockets.ensure("a").await.unwrap();
    assert_eq!(mode(), 0o700);
    std::fs::remove_dir(&folder).unwrap();
    rig.sockets.ensure("a").await.unwrap();
    assert_eq!(mode(), 0o700, "made again while the listeners live");
    set(0o500);
    rig.sockets.ensure("a").await.unwrap();
    assert_eq!(mode(), 0o700);
    set(0o755);
    let shown = refusal(rig.sockets.ensure("a").await);
    assert!(shown.contains("attachments of agent a"), "{shown}");
    set(0o700);
    rig.finish().await;
}

#[tokio::test]
async fn a_session_reattached_without_its_proxy_names_no_account_numbers() {
    let rig = Rig::new("probe", EgressPolicy::new()).await;
    let address = server().await;
    let (a, bound) = (key("a", "one"), binding());

    rig.upstreams.set("one", Err("the vault is locked".into()));
    let launch = rig.adapter.reattach(&a, &bound).await.unwrap().launch;
    assert_eq!(rig.adapter.launched_account(&launch), None);
    assert_eq!(rig.status("a", address).await, 403);
    rig.adapter.terminate(&launch).await.unwrap();
    assert_eq!(rig.adapter.launched_account(&launch), Some(RECORDED));

    // After a restart nothing is bound, so a reattach opens the way to the proxy again.
    rig.proxy("one", address);
    let b = key("b", "one");
    let launch = rig.adapter.reattach(&b, &bound).await.unwrap().launch;
    assert_eq!(rig.adapter.launched_account(&launch), Some(RECORDED));
    assert_eq!(rig.status("b", address).await, 200);

    // A newer launch owns the agent's egress: an older session may not take it back.
    let c = key("c", "two");
    rig.adapter
        .prepare(&c, &LaunchSpec::default())
        .await
        .unwrap();
    let older = rig.adapter.reattach(&key("c", "one"), &binding()).await;
    let launch = older.unwrap().launch;
    assert_eq!(rig.adapter.launched_account(&launch), None);
    assert_eq!(rig.status("c", address).await, 403);
    rig.finish().await;
}

/// The `code` of every event.
#[derive(Clone, Default)]
struct Codes(Arc<Mutex<Vec<String>>>);

impl tracing::Subscriber for Codes {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        event.record(&mut CodeField(&self.0));
    }
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
}

struct CodeField<'a>(&'a Mutex<Vec<String>>);

impl tracing::field::Visit for CodeField<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "code" {
            self.0.lock().push(value.to_owned());
        }
    }

    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

/// How often one launch of `agent` that falls back from resume to spawn logs its full access.
async fn full_access_logs(rig: &Rig, agent: &str) -> usize {
    let codes = Codes::default();
    // While only one dispatcher exists, a parallel test's thread without it would mute these callsites for all.
    let _second = tracing::Dispatch::new(Codes::default());
    let _default = tracing::subscriber::set_default(codes.clone());
    let (key, spec) = (key(agent, "one"), LaunchSpec::default());
    rig.adapter.prepare(&key, &spec).await.unwrap();
    let _ = rig.adapter.resume(&key, &spec, "ext", &binding()).await;
    rig.adapter.spawn(&key, &spec, &binding()).await.unwrap();
    let codes = codes.0.lock();
    codes
        .iter()
        .filter(|code| *code == "antigravity_unsandboxed_full_access")
        .count()
}

async fn set_mode(rig: &Rig, agent: &'static str, mode: akort_proto::v1::RuntimeMode) {
    ts::seed_agent(&rig.daemon, agent, akort_proto::v1::AgentState::Running).await;
    rig.daemon
        .host(move |tx| {
            let mode = crate::state::ScopedMode {
                mode: mode as i32,
                scope: akort_proto::v1::PermissionScope::Agent as i32,
            };
            tx.internal()
                .agents
                .entry(agent.to_owned())
                .or_default()
                .runtime_mode = Some(mode);
            Ok(())
        })
        .await
        .expect("host")
        .expect("mode set");
}

#[tokio::test]
async fn an_antigravity_launch_in_full_access_is_logged_once() {
    use akort_proto::v1::RuntimeMode::{ApprovalRequired, FullAccess};

    let rig = Rig::new("antigravity", EgressPolicy::new()).await;
    set_mode(&rig, "open", FullAccess).await;
    set_mode(&rig, "asks", ApprovalRequired).await;
    assert_eq!(full_access_logs(&rig, "open").await, 1);
    assert_eq!(full_access_logs(&rig, "asks").await, 0);
    assert_eq!(
        full_access_logs(&rig, "unset").await,
        1,
        "no mode asks nothing"
    );
    rig.finish().await;

    let other = Rig::new("claude", EgressPolicy::new()).await;
    assert_eq!(full_access_logs(&other, "unset").await, 0);
    other.finish().await;
}
