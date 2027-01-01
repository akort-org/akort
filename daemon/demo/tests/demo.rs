//! The demo host starts and stops everywhere, and its faults reach a client.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

use akort_client_core::{AkortClient, AkortStore, DeviceScope, InterestPhase, v1};
use akort_client_grpc::{GrpcAuth, GrpcTransport};
use akort_daemon_runtime::DaemonState;
use akort_daemon_runtime::daemon::test_support::TempDir;
use akort_demo::{DEVICE, DemoHost, FaultClient, ids};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

const LIMIT: Duration = Duration::from_secs(20);

async fn within<T>(work: impl Future<Output = T>) -> T {
    let done = tokio::time::timeout(LIMIT, work).await;
    done.expect("no result in time")
}

/// Runs blocking work on a thread of its own and fails if it takes longer than [`LIMIT`] in all.
fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (send, result) = channel();
    std::thread::spawn(move || {
        let _ = send.send(work());
    });
    result.recv_timeout(LIMIT).expect("no result in time")
}

fn target(project_id: Option<&str>) -> Option<v1::Target> {
    Some(v1::Target {
        environment_id: ids::ENV_LOCAL.to_owned(),
        project_id: project_id.map(str::to_owned),
        ..Default::default()
    })
}

fn new_project(id: &str) -> v1::UpsertProjectRequest {
    v1::UpsertProjectRequest {
        meta: Some(v1::CommandMeta {
            client_request_id: akort_proto::new_request_id(),
            target: target(Some(id)),
            expected_revision: 0,
            device_id: DEVICE.to_owned(),
        }),
        name: id.to_owned(),
        ..Default::default()
    }
}

fn all_projects() -> v1::ListProjectRecordsRequest {
    v1::ListProjectRecordsRequest {
        window: Some(v1::Window {
            target: target(None),
            ..Default::default()
        }),
        archive_filter: None,
    }
}

async fn project_ids(client: &dyn AkortClient) -> Vec<String> {
    let listed = within(client.list_project_records(all_projects())).await;
    ids_of(listed.expect("list the projects"))
}

fn ids_of(listed: v1::ListProjectRecordsResponse) -> Vec<String> {
    let refs = listed.rows.into_iter().filter_map(|row| row.r#ref);
    refs.map(|row| row.id).collect()
}

/// A store that is live on the host, so its event stream is open.
async fn live_store(client: Arc<dyn AkortClient>) -> AkortStore {
    let scope = DeviceScope {
        environment_id: ids::ENV_LOCAL.to_owned(),
        principal_id: "principal-owner".to_owned(),
        device_id: DEVICE.to_owned(),
    };
    let store = AkortStore::new(client, scope);
    store.open_environment_interest();
    store.start();
    let live = store.wait_for(|snapshot| {
        let environment = snapshot.interest("environment");
        environment.is_some_and(|interest| interest.phase == InterestPhase::Live)
    });
    within(live).await.expect("the store goes live");
    store
}

#[tokio::test]
async fn start_and_stop_inside_a_tokio_test() {
    let host = DemoHost::start();
    let store = live_store(host.client()).await;
    assert!(store.snapshot().projects.contains_key(ids::PROJECT_ATLAS));
    store.close();
    host.stop();
}

#[test]
fn start_from_a_plain_thread() {
    let host = DemoHost::start();
    let client = host.client();
    let env = host.change(|tx| Ok(tx.make_ref("projects", ids::PROJECT_ATLAS, 1)));
    assert_eq!(env.environment_id, ids::ENV_LOCAL);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("a runtime for the call");
    let projects = runtime.block_on(project_ids(&*client));
    assert!(projects.contains(&ids::PROJECT_ATLAS.to_owned()));
    host.stop();
}

#[test]
fn two_hosts_do_not_share_an_epoch() {
    let (first, second) = (DemoHost::start(), DemoHost::start());
    assert_ne!(first.endpoint, second.endpoint);
    assert_ne!(first.daemon.stream_epoch(), second.daemon.stream_epoch());
}

/// Connects as an HTTP/2 client that never answers the server's goodbye.
fn silent_connection(endpoint: &str) -> TcpStream {
    const SETTINGS: u8 = 4;
    const ACK: u8 = 1;
    let address = endpoint.strip_prefix("grpc://").expect("a plain endpoint");
    let mut connection = TcpStream::connect(address).expect("connect");
    let preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let empty_settings = [0, 0, 0, SETTINGS, 0, 0, 0, 0, 0];
    connection.write_all(preface).expect("send the preface");
    let sent = connection.write_all(&empty_settings);
    sent.expect("send the settings");
    loop {
        let mut head = [0; 9];
        connection.read_exact(&mut head).expect("a frame");
        let length = u32::from_be_bytes([0, head[0], head[1], head[2]]);
        let mut body = vec![0; length as usize];
        connection.read_exact(&mut body).expect("its body");
        if head[3] == SETTINGS && head[4] & ACK == ACK {
            return connection;
        }
    }
}

#[tokio::test]
async fn a_connection_that_never_ends_does_not_delay_the_stop() {
    let host = DemoHost::start();
    let endpoint = host.endpoint.clone();
    let _raw = bounded(move || silent_connection(&endpoint));
    let owner = GrpcAuth::owner(DEVICE, host.daemon.owner_session_token());
    let client = GrpcTransport::lazy_with_auth(&host.endpoint, Some(owner));
    let client = Arc::new(client.expect("a valid endpoint"));
    let store = live_store(client).await;
    let asked = Instant::now();
    host.stop();
    let waited = asked.elapsed();
    assert!(waited < Duration::from_secs(5), "{waited:?}");
    store.close();
}

#[tokio::test]
async fn an_acknowledged_write_is_there_after_a_restart() {
    let folder = TempDir::new("demo-restart");
    let open = || DemoHost::open(&folder.0, "127.0.0.1:0".parse().unwrap()).expect("open");
    let host = open();
    let written = within(host.client().upsert_project(new_project("proj-kept"))).await;
    let completed = Some(v1::ReceiptPhase::Completed as i32);
    assert_eq!(written.expect("acknowledged").phase, completed);
    host.stop();
    let host = open();
    let projects = project_ids(&*host.client()).await;
    assert!(projects.contains(&"proj-kept".to_owned()), "{projects:?}");
}

#[tokio::test]
async fn a_dropped_host_frees_its_port_and_folder() {
    let host = DemoHost::start();
    let folder = host.daemon.state_dir().to_owned();
    let address = host.endpoint.strip_prefix("grpc://").unwrap().to_owned();
    assert!(folder.exists());
    let store = live_store(host.client()).await;
    drop(host);
    assert!(!folder.exists(), "{folder:?} is left");
    TcpListener::bind(&address).expect("the port is free");
    store.close();
}

#[tokio::test]
async fn a_lost_reply_a_cut_stream_and_a_paused_list() {
    let host = DemoHost::start();
    let client = FaultClient::wrap(host.client());

    client.lose_next_reply("upsert_project");
    let lost = within(client.upsert_project(new_project("proj-lost"))).await;
    assert!(lost.expect_err("the reply is lost").is_transport());
    let carried_out = project_ids(&*client).await;
    assert!(carried_out.contains(&"proj-lost".to_owned()));
    let kept = within(client.upsert_project(new_project("proj-kept"))).await;
    kept.expect("only one reply is lost");
    assert_eq!(client.calls("upsert_project"), 2);

    let mut paused = client.pause_next_reply("list_project_records");
    let list = tokio::spawn(client.list_project_records(all_projects()));
    within(paused.arrived()).await;
    let late = within(client.upsert_project(new_project("proj-late"))).await;
    late.expect("other calls go on");
    assert!(!list.is_finished());
    paused.release();
    let listed = within(list).await.expect("the call ends");
    let listed = ids_of(listed.expect("its reply arrives"));
    assert!(listed.contains(&"proj-kept".to_owned()));
    assert!(!listed.contains(&"proj-late".to_owned()), "{listed:?}");
    assert_eq!(client.calls("list_project_records"), 2);

    let (_outbound, frames) = mpsc::channel(1);
    let opened = within(client.sync_events(ReceiverStream::new(frames))).await;
    let mut events = opened.expect("open the stream");
    client.cut_streams();
    let cut = within(events.next()).await.expect("an error comes first");
    assert!(cut.expect_err("the stream is cut").is_transport());
    assert!(within(events.next()).await.is_none());
    let store = live_store(client.clone()).await;
    store.close();
}

#[test]
fn faults_of_the_daemon_are_written() {
    let host = DemoHost::start();
    let account = || {
        let pin = |state: &DaemonState| state.get::<v1::Pin>(ids::AGENT_EVENTS).cloned();
        host.daemon.read(pin).expect("the agent's pin").account_key
    };
    assert_eq!(account(), ids::ACCOUNT_NORTH);
    host.macro_quota_exhausted(ids::AGENT_EVENTS);
    assert_eq!(account(), ids::ACCOUNT_CODEX_TEAM);
    host.turn_boundary(ids::AGENT_EVENTS);
}

fn program(state_dir: &Path, listen: &str) -> Command {
    let mut program = Command::new(env!("CARGO_BIN_EXE_akort-demo"));
    program.args(["serve", "--listen", listen, "--state-dir"]);
    program.arg(state_dir);
    program
}

/// `akort-demo serve`, ended by force if the test fails before it has ended by itself.
struct Served {
    child: Child,
    stdin: Option<ChildStdin>,
    /// Its first line, then everything after that.
    output: Receiver<String>,
}

impl Served {
    fn start(state_dir: &Path) -> Self {
        let mut program = program(state_dir, "127.0.0.1:0");
        program.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = program.spawn().expect("start akort-demo");
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(child.stdout.take().expect("its stdout"));
        let (send, output) = channel();
        std::thread::spawn(move || {
            let (mut line, mut rest) = (String::new(), String::new());
            stdout.read_line(&mut line).expect("read the line");
            let _ = send.send(line);
            stdout.read_to_string(&mut rest).expect("read to the end");
            let _ = send.send(rest);
        });
        Self {
            child,
            stdin,
            output,
        }
    }

    fn output(&self) -> String {
        self.output.recv_timeout(LIMIT).expect("output in time")
    }

    fn exit(&mut self) -> ExitStatus {
        let deadline = Instant::now() + LIMIT;
        loop {
            if let Some(status) = self.child.try_wait().expect("its state") {
                return status;
            }
            assert!(Instant::now() < deadline, "akort-demo does not end");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for Served {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test]
async fn serve_prints_one_json_line_and_ends_at_eof() {
    let folder = TempDir::new("demo-serve");
    let mut served = Served::start(&folder.0);
    let report: serde_json::Value = serde_json::from_str(&served.output()).expect("one JSON line");
    let token_file = report["token_file"].as_str().expect("a token file");
    let token = std::fs::read_to_string(token_file).expect("read the token");
    let endpoint = report["endpoint"].as_str().expect("an endpoint");
    let owner = GrpcAuth::owner(DEVICE, token.trim());
    let client = GrpcTransport::lazy_with_auth(endpoint, Some(owner));
    let client = Arc::new(client.expect("a valid endpoint"));
    let store = live_store(client).await;
    assert!(!store.snapshot().missions.is_empty());

    drop(served.stdin.take());
    assert_eq!(served.output(), "", "nothing follows the line");
    assert!(served.exit().success(), "a live client does not hold it up");
    store.close();
}

#[test]
fn serve_refuses_a_used_folder_and_an_open_address() {
    let root = TempDir::new("demo-refused");
    let refusal = |state_dir: &Path, listen: &str| {
        let mut program = program(state_dir, listen);
        program.stdin(Stdio::null());
        let ended = bounded(move || program.output()).expect("run akort-demo");
        assert_eq!(ended.status.code(), Some(1), "{ended:?}");
        assert!(ended.stdout.is_empty(), "{ended:?}");
        String::from_utf8(ended.stderr).expect("UTF-8")
    };
    let used = root.0.join("used");
    std::fs::create_dir(&used).expect("a folder");
    std::fs::write(used.join("notes"), "mine").expect("fill it");
    let why = refusal(&used, "127.0.0.1:0");
    assert!(why.contains("not the marker"), "{why}");
    assert_eq!(std::fs::read_dir(&used).expect("list it").count(), 1);

    let new = root.0.join("new");
    refusal(&new, "0.0.0.0:0");
    assert!(!new.exists(), "the address is checked before the folder");
}
