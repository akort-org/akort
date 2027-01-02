//! What a host that refuses the tools, or is too old, leaves behind and lets Akort say.

use super::*;

/// The one registration in the script stand-in's `log` named `folder`, and under exactly the key that OpenCode reads.
pub(super) fn assert_registered_for(log: &[Value], folder: &Path) {
    let puts: Vec<&Value> = log.iter().filter(|e| e.get("mcp_put").is_some()).collect();
    assert_eq!(puts.len(), 1, "{puts:?}");
    let wanted = json!({ "location[directory]": folder.display().to_string() });
    assert_eq!(puts[0]["query"], wanted);
}

/// The records of `binding` at the host it was prepared for.
pub(super) fn bindings_of(rig: &Rig, binding: &SessionBinding) -> Vec<Value> {
    let uri = binding.control_channel_uri.as_deref().unwrap();
    let instance = uri.rsplit_once('#').unwrap().1;
    let path = rig
        .state()
        .join("opencode")
        .join(instance)
        .join("bindings.json");
    let held: Vec<Value> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    held.into_iter()
        .filter(|held| held["session_bind_token"] == binding.session_bind_token.as_str())
        .collect()
}

async fn assert_nothing_left(rig: &Rig, program: &Path) {
    let gone = tokio::time::timeout(WAIT, async {
        while !running(program).is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    assert!(gone.await.is_ok(), "still runs: {:?}", running(program));
    let left: Vec<PathBuf> = files_under(&rig.state().join("agent-home"))
        .into_iter()
        .chain(files_under(&rig.state().join("opencode")))
        .filter(|path| path.ends_with("control.sock") || path.ends_with("password"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

/// The script stand-in with `from` replaced, in a sandbox when there is one.
fn changed_script(rig: &Rig, from: &str, to: &str, bridged: bool) -> (PathBuf, OpenCodeServe) {
    assert_eq!(FAKE_OPENCODE.matches(from).count(), 1, "{from}");
    let program = rig.root.join("changed-opencode.py");
    common::write_program(&program, FAKE_OPENCODE.replace(from, to));
    let contained = probe_containment_available(&ContainmentPolicy::new()).is_ok();
    let config = OpenCodeConfig {
        binary: program.clone(),
        containment: ContainmentPolicy::new().with_allow_uncontained_local_workers(!contained),
        bridge_path: Some(bridge_binary()),
        ..rig.config(bridged.then(bridge))
    };
    (program, OpenCodeServe::new(Arc::new(ProcfsHost), config))
}

pub(super) async fn a_refused_registration_leaves_no_process_or_socket() {
    let rig = Rig::new().await;
    let takes = r#""taken" if os.path.isdir(folder) else "folder_missing""#;
    let (program, inner) = changed_script(&rig, takes, r#""folder_missing""#, true);
    let adapter = WithAgentSockets::new(Arc::new(inner), rig.sockets.clone());
    let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));
    let binding = SessionBinding::fresh(adapter.prepare(&k, &spec).await.unwrap());
    assert!(!running(&program).is_empty(), "the search finds no host");
    let refused = adapter.spawn(&k, &spec, &binding).await;
    let Err(PoolError::LaunchRefused(words)) = &refused else {
        panic!("{refused:?}");
    };
    assert!(
        words.starts_with("OpenCode 2.6.7 did not take Akort's tools (HTTP 404)"),
        "{words}"
    );
    assert!(!words.contains("/no/such/folder"), "{words}");
    assert_registered_for(&fake_log(&rig), &rig.workspace());
    assert_eq!(bindings_of(&rig, &binding)[0]["unbound"], true);
    assert_nothing_left(&rig, &program).await;
    rig.finish().await;
}

pub(super) async fn a_host_below_the_lowest_version_is_stopped() {
    let rig = Rig::new().await;
    let info = r#"self.reply(200, {**ANSWERS["info"]["body"], "pid": os.getpid()})"#;
    let (program, adapter) = changed_script(&rig, info, "self.reply(404)", false);
    let refused = adapter.prepare(&key(AGENT), &rig.spec(None)).await;
    assert!(
        matches!(&refused, Err(PoolError::LaunchRefused(m)) if m.starts_with("Akort needs OpenCode 2.0.6 or newer")),
        "{refused:?}"
    );
    assert_eq!(fake_log(&rig)[0]["started"], true);
    assert_nothing_left(&rig, &program).await;
    assert!(files_under(&rig.state().join("opencode")).is_empty());
    rig.finish().await;
}

#[tokio::test]
async fn a_version_that_could_be_a_secret_is_accepted_but_never_shown() {
    let rig = Rig::new().await;
    let path = rig.root.join("daemon.log");
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(Arc::new(std::fs::File::create(&path).unwrap()))
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    // A parallel test may have cached this callsite as off.
    tracing::callsite::rebuild_interest_cache();
    let world = Arc::new(World::default());
    let inner = OpenCodeServe::with_backend(
        rig.config(Some(bridge())),
        Arc::new(MockBackend(world.clone())),
    );
    let adapter = WithAgentSockets::new(Arc::new(inner), rig.sockets.clone());
    let (k, spec) = (key(AGENT), rig.spec(Some(&rig.bearer)));
    let secret = "3f".repeat(32);
    // The mock host starts as the first pid, 900000.
    let odd = json!({ "version": secret, "pid": 900_000 }).to_string();
    world.first_info.lock().push_back((200, odd));
    let mut prepared = adapter.prepare(&k, &spec).await.unwrap();
    let host = world.only_host();
    assert!(host.first_info.lock().is_empty());
    let digits = "1".repeat(64);
    let cases = [
        (secret.as_str(), "(version unknown)"),
        (digits.as_str(), "(version unknown)"),
        ("2.6.123456", "(version unknown)"),
        ("v2.6.7", "(version unknown)"),
        ("2.6.7-3f3f3f", "2.6.7"),
    ];
    for (version, shown) in cases {
        let binding = SessionBinding::fresh(prepared);
        let info = json!({ "version": version, "pid": host.pid }).to_string();
        host.first_info.lock().push_back((200, info));
        host.refuse_with.store(400, Ordering::SeqCst);
        let refused = adapter.spawn(&k, &spec, &binding).await;
        host.refuse_with.store(0, Ordering::SeqCst);
        let error = refused.expect_err("launched without its tools");
        let wanted =
            format!("launch refused: OpenCode {shown} did not take Akort's tools (HTTP 400)");
        for words in [error.to_string(), error.shown("opencode")] {
            assert!(words.starts_with(&wanted), "{words}");
        }
        assert!(!format!("{error:?}").contains(version), "{error:?}");
        prepared = adapter.prepare(&k, &spec).await.unwrap();
    }
    let log = std::fs::read_to_string(&path).unwrap();
    let warned = log.matches("opencode_version_unknown").count();
    assert_eq!(warned, 4, "{log}");
    for (version, _) in cases {
        assert!(!log.contains(version), "{version}: {log}");
    }
    assert_eq!(cases.len(), 5);
    println!("variants: 5");
    rig.finish().await;
}
