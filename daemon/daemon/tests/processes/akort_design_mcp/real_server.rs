//! The design server that akortd itself is, started as the pool and an operator start it.
use std::process::{Output, Stdio};

use tokio::io::AsyncWriteExt as _;

use super::*;

pub(super) const AKORTD: &str = env!("CARGO_BIN_EXE_akortd");

const PAGE: &str = "design/pages/home.akd";
const OLD_PAGE: &str = "design/pages/old.akd";
const DARK_THEME: &str = "design/themes/dark.akd";
const FOREIGN_PAGE: &str = "other/page.akd";

const HOME: &str = "use \"tokens/base.akd\" as tok\n\
    artboard \"Board\" id=\"board\" w=40 h=30 layout=none fill=$tok.bg {\n\
    rect \"Rectangle 1\" id=\"probe\" x=6 y=4 w=12 h=10 fill=#ff0000\n}\n";
const WHITE: &str = "tokens \"Base\" modes=[light] {\n  color bg = #ffffff\n}\n";
const DARK: &str = "tokens \"Base\" modes=[light] {\n  color bg = #112233\n}\n";

/// A debug build has to start and render within this.
const SERVER_TIMEOUT: Duration = Duration::from_secs(60);

fn write(root: &Path, path: &str, data: &str) {
    let path = root.join(path);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, data).unwrap();
}

/// A workspace with the design projects `design` and `other`; its canonical path.
fn design_workspace(dir: &TempDir) -> PathBuf {
    let root = dir.0.join("workspace");
    write(&root, "design/akdesign.toml", "name = \"demo\"\n");
    write(&root, PAGE, HOME);
    write(&root, OLD_PAGE, &HOME.replace("#ff0000", "#00ff00"));
    write(&root, "design/tokens/base.akd", WHITE);
    write(&root, DARK_THEME, DARK);
    write(&root, "other/akdesign.toml", "name = \"other\"\n");
    write(&root, FOREIGN_PAGE, DARK);
    std::fs::canonicalize(root).unwrap()
}

/// Every path below `root`, with the content of the files.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![root.to_owned()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap() {
            let path = entry.unwrap().path();
            let content = path.is_file().then(|| std::fs::read(&path).unwrap());
            if content.is_none() {
                folders.push(path.clone());
            }
            found.insert(path, content);
        }
    }
    found
}

fn assert_unchanged(root: &Path, before: &BTreeMap<PathBuf, Option<Vec<u8>>>) {
    let after = snapshot(root);
    let paths = |of: &BTreeMap<PathBuf, _>| of.keys().cloned().collect::<Vec<PathBuf>>();
    assert_eq!(paths(&after), paths(before));
    assert!(after == *before, "a file of the workspace changed");
}

struct Caller {
    pool: ExternalMcpPool,
    daemon: Arc<AkortDaemon>,
    actor: Actor,
}

impl Caller {
    async fn call(&self, tool: &str, args: Value) -> Value {
        let name = format_external_tool_name(AKORT_DESIGN_SERVER_KEY, tool).unwrap();
        let result = self
            .pool
            .call_tool(&self.daemon, &self.actor, &name, args)
            .await
            .unwrap_or_else(|error| panic!("{tool}: {error}"));
        assert!(!result.spilled, "{tool}: the answer must stay inline");
        result.payload
    }

    /// The structured content of an answer that is no error.
    async fn answer(&self, tool: &str, args: Value) -> Value {
        let payload = self.call(tool, args).await;
        assert_eq!(payload["isError"], false, "{tool}: {payload}");
        payload["structuredContent"].clone()
    }

    async fn worker_pid(&self) -> u32 {
        let keys = self.pool.active_pool_keys();
        assert_eq!(keys.len(), 1, "{keys:?}");
        self.pool.worker_pid(&keys[0]).await.expect("live worker")
    }
}

#[tokio::test]
async fn contained_akortd_answers_for_a_large_workspace_and_leaves_it_untouched() {
    let Some(policy) = containment_or_skip("contained_akortd_answers") else {
        return;
    };
    let dir = TempDir::new("real");
    let root = design_workspace(&dir);
    for index in 0..300 {
        write(&root, &format!("src/{index}.rs"), "");
    }
    let before = snapshot(&root);

    let state_dir = dir.0.join("state");
    let daemon = open_seeded(&state_dir);
    let registered =
        register_builtin_akort_design_mcp_with(&daemon, Ok(PathBuf::from(AKORTD))).await;
    assert!(
        matches!(registered, AkortDesignMcpStatus::Registered { .. }),
        "{registered:?}"
    );
    let agent = ids::AGENT_LOCATION_STREAM;
    let scope = daemon.read(|s| agent_workspace_id(s, agent)).unwrap();
    let workspaces = WorkspaceResolver::new([(scope, root.clone())]).unwrap();
    let pool = ExternalMcpPool::with_config(
        ExternalPoolConfig::new()
            .with_rpc_timeout(SERVER_TIMEOUT)
            .with_containment(policy, state_dir)
            .with_workspaces(Arc::new(workspaces))
            .with_protected_executable(AKORTD),
    );
    assert_eq!(pool.reconcile_from_store(&daemon).await.unwrap(), 1);
    let actor = mint_actor(&daemon, agent, "implementer", ids::MISSION_LIVE).await;
    let caller = Caller {
        pool,
        daemon,
        actor,
    };

    let listed = caller
        .pool
        .list_tools_for_actor(&caller.daemon, &caller.actor)
        .await;
    assert_eq!(listed.len(), AKORT_DESIGN_MAX_TOOLS);
    let server = caller.worker_pid().await;

    let metadata = caller.answer("get_metadata", json!({ "file": PAGE })).await;
    assert_eq!(metadata["file"], PAGE);
    assert!(metadata["xml"].as_str().unwrap().contains("id=\"probe\""));

    let red = |defs: &Value| defs["values"]["Base.bg"]["Color"]["r"].as_f64().unwrap();
    let plain = caller
        .answer("get_variable_defs", json!({ "file": PAGE }))
        .await;
    let themed = caller
        .answer(
            "get_variable_defs",
            json!({ "file": PAGE, "theme": DARK_THEME }),
        )
        .await;
    assert!(red(&plain) > 0.9 && red(&themed) < 0.1, "{plain} {themed}");

    let shot = caller
        .call(
            "get_screenshot",
            json!({ "file": PAGE, "theme": DARK_THEME }),
        )
        .await;
    assert_eq!(shot["structuredContent"]["width"], 40, "{shot}");
    assert_eq!(shot["content"][1]["mimeType"], "image/png", "{shot}");

    let compare = |base: &str| json!({ "file": PAGE, "mode": "diff_design", "base": base });
    let diff = caller.answer("verify_design", compare(OLD_PAGE)).await;
    assert_eq!(
        (&diff["base"], &diff["head"]),
        (&json!(OLD_PAGE), &json!(PAGE))
    );
    let changes = diff["semantic"]["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 1, "{diff}");

    for (tool, args) in [
        (
            "get_variable_defs",
            json!({ "file": PAGE, "theme": FOREIGN_PAGE }),
        ),
        ("verify_design", compare(FOREIGN_PAGE)),
    ] {
        let refused = caller.call(tool, args).await;
        assert_eq!(refused["isError"], true, "{tool}: {refused}");
        let error = &refused["structuredContent"]["error"];
        assert_eq!(error["code"], "INVALID_PARAMS", "{tool}: {error}");
        let message = error["message"].as_str().unwrap();
        for project in ["\"design\"", "\"other\""] {
            assert!(message.contains(project), "{tool}: {message}");
        }
    }

    assert_eq!(caller.worker_pid().await, server, "one server answers all");
    let _ = caller.pool.drain_all().await;
    assert_unchanged(&root, &before);
    caller.daemon.shutdown();
}

/// Starts `akortd` as the design server of the folder it lies in, and expects a refusal.
async fn assert_refused_beside_itself(config: ExternalPoolConfig, akortd: &Path) {
    let folder = akortd.parent().unwrap().to_owned();
    let workspaces = WorkspaceResolver::new([("ws-own".to_owned(), folder)]).unwrap();
    let pool = ExternalMcpPool::with_config(config.with_workspaces(Arc::new(workspaces)));
    let spec = akort_design_server_config(akortd).to_spec(AKORT_DESIGN_SERVER_KEY, "ws-own");
    let cred = spec.credential_scope_digest.clone();
    pool.register_server(spec).unwrap();
    let listing = pool
        .list_tools_for_scope_reporting(&Actor::owner(), &cred, "ws-own")
        .await;
    let _ = pool.drain_all().await;
    assert!(listing.tools.is_empty());
    let [(_, McpError::PermissionDenied(message))] = &listing.skipped[..] else {
        panic!("expected one refusal, got {:?}", listing.skipped);
    };
    for part in [
        "inside the workspace",
        "install or copy it elsewhere",
        "CARGO_TARGET_DIR",
    ] {
        assert!(message.contains(part), "{message}");
    }
}

#[tokio::test]
async fn akortd_under_the_workspace_is_refused_with_the_remedy() {
    let dir = TempDir::new("real-refused");
    let state_dir = dir.0.join("state");
    let daemon = open_seeded(&state_dir);
    let contained = ExternalPoolConfig::new()
        .with_containment(ContainmentPolicy::new(), state_dir)
        .with_protected_executable(AKORTD);
    assert_refused_beside_itself(contained, Path::new(AKORTD)).await;

    // The daemon's own settings protect the running executable, which is this test.
    let own = std::env::current_exe().unwrap();
    assert_refused_beside_itself(ExternalPoolConfig::from_daemon(&daemon), &own).await;
    daemon.shutdown();
}

/// Runs `akortd design-mcp` until it ends by itself, with `input` as all of its stdin.
async fn run_design_mcp(args: &[&str], temp: &Path, input: &str) -> Output {
    let mut child = tokio::process::Command::new(AKORTD)
        .arg("design-mcp")
        .args(args)
        .env_clear()
        .env("TMPDIR", temp)
        .env("RUST_LOG", "trace")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn akortd");
    let mut stdin = child.stdin.take().unwrap();
    tokio::time::timeout(SERVER_TIMEOUT, async move {
        stdin.write_all(input.as_bytes()).await.expect("requests");
        drop(stdin);
        child.wait_with_output().await.expect("output")
    })
    .await
    .expect("akortd design-mcp must end with its stdin")
}

#[tokio::test]
async fn stdout_carries_only_the_protocol_and_scratch_is_cleaned() {
    let dir = TempDir::new("real-stdout");
    let root = design_workspace(&dir);
    // Asks for one pixel more than the cap, which makes the server log a warning.
    let manifest = "name = \"demo\"\n\n[limits]\nmax_render_pixels = 8388609\n";
    write(&root, "design/akdesign.toml", manifest);
    let before = snapshot(&root);
    let temp = dir.0.join("temp");
    std::fs::create_dir(&temp).unwrap();

    let call = |id: u32, tool: &str, args: Value| {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": tool, "arguments": args },
        })
        .to_string()
    };
    let input = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }).to_string(),
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
        call(2, "get_screenshot", json!({ "file": PAGE })),
        call(
            3,
            "get_metadata",
            json!({ "file": "design/pages/gone.akd" }),
        ),
        "this is not JSON".to_owned(),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "no/such/method" }).to_string(),
    ]
    .join("\n")
        + "\n";
    let output = run_design_mcp(&["--root", root.to_str().unwrap()], &temp, &input).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{:?}: {stderr}", output.status);
    assert!(stderr.contains("ManifestLimitsIgnored"), "{stderr}");

    let stdout = String::from_utf8(output.stdout).unwrap();
    let replies: Vec<Value> = stdout
        .lines()
        .map(|line| serde_json::from_str(line).unwrap_or_else(|error| panic!("{error}: {line}")))
        .collect();
    assert!(replies.iter().all(|reply| reply["jsonrpc"] == "2.0"));
    let ids: Vec<&Value> = replies.iter().map(|reply| &reply["id"]).collect();
    assert_eq!(json!(ids), json!([1, 2, 3, null, 4]));
    assert_eq!(replies[0]["result"]["serverInfo"]["name"], "akort-design");
    assert_eq!(replies[1]["result"]["isError"], false, "{}", replies[1]);
    let gone = &replies[2]["result"]["structuredContent"]["error"];
    assert_eq!(gone["code"], "NOT_FOUND");
    assert_eq!(replies[3]["error"]["code"], -32700);
    assert_eq!(replies[4]["error"]["code"], -32601);

    assert_eq!(snapshot(&temp), BTreeMap::new(), "scratch must be cleaned");
    assert_unchanged(&root, &before);
}

#[tokio::test]
async fn bad_arguments_exit_non_zero_and_keep_stdout_empty() {
    let dir = TempDir::new("real-args");
    let root = design_workspace(&dir);
    let temp = dir.0.join("temp");
    let inner_temp = root.join("temp");
    std::fs::create_dir(&temp).unwrap();
    std::fs::create_dir(&inner_temp).unwrap();
    let gone = dir.0.join("gone");
    let (ws, gone) = (root.to_str().unwrap(), gone.to_str().unwrap());

    let cases: [(&[&str], &Path, i32, &str); 8] = [
        (&[], &temp, 2, "--root is missing"),
        (&["--root"], &temp, 2, "needs a folder"),
        (&["--root", "workspace"], &temp, 2, "not an absolute path"),
        (&["--root", ws, "--root", ws], &temp, 2, "given twice"),
        (&["--root", ws, "--listen"], &temp, 2, "unknown argument"),
        (&["mcp", "--root", ws], &temp, 2, "unknown argument"),
        (&["--root", gone], &temp, 1, "NOT_FOUND"),
        (&["--root", ws], &inner_temp, 1, "inside the workspace"),
    ];
    for (args, temp, code, reason) in cases {
        let output = run_design_mcp(args, temp, "").await;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "{args:?}: {stderr}");
        assert!(stderr.contains(reason), "{args:?}: {stderr}");
        assert_eq!(stderr.contains("usage:"), code == 2, "{args:?}: {stderr}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
}
