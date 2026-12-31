use super::*;
use crate::home_tests::{LiveMockBackend, TestEnv, session_key};

#[tokio::test]
async fn open_bindings_are_read_from_the_sidecar_and_a_lost_one_is_an_error() {
    let env = TestEnv::new("opencode-open-bindings");
    env.register_auth(
        "acct-open",
        br#"{"openai":{"type":"api","key":"sk-static"}}"#,
    )
    .await;
    let adapter =
        OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), Arc::new(LiveMockBackend::new()));
    let (key, spec) = (session_key("agent-1", "acct-open"), env.spec());
    let prepared = adapter.prepare(&key, &spec).await.unwrap();
    let launcher = adapter.supervisor().launcher();
    let host = launcher
        .connect(prepared.control_channel_uri.as_deref().unwrap())
        .await
        .unwrap();
    assert_eq!(
        launcher.open_bindings(&host).await,
        Ok(Vec::new()),
        "a new host records that it has none"
    );

    let (first, second) = (
        SessionBinding::fresh(prepared.clone()),
        SessionBinding::fresh(prepared),
    );
    let launch = adapter.spawn(&key, &spec, &first).await.unwrap();
    launcher.write_binding(&host, &second).await.unwrap();
    assert_eq!(
        launcher.open_bindings(&host).await,
        Ok(vec![first, second.clone()])
    );
    adapter.terminate(&launch).await.unwrap();
    assert_eq!(
        launcher.open_bindings(&host).await,
        Ok(vec![second.clone()])
    );

    let sidecar = host.dir.join(BINDINGS_FILE);
    let good = std::fs::read(&sidecar).unwrap();
    for bad in ["", "{}", "[{}]", "[", "null"] {
        std::fs::write(&sidecar, bad).unwrap();
        let read = launcher.open_bindings(&host).await;
        assert!(matches!(read, Err(PoolError::Launch(_))), "{bad}: {read:?}");
    }
    std::fs::remove_file(&sidecar).unwrap();
    let lost = launcher.open_bindings(&host).await;
    assert!(matches!(lost, Err(PoolError::Unverified(_))), "{lost:?}");
    assert!(launcher.open_bindings_in_dir(&host.dir).is_err());
    assert!(launcher.write_binding(&host, &second).await.is_err());
    assert!(!sidecar.exists(), "a lost sidecar is not recreated");
    std::fs::create_dir(&sidecar).unwrap();
    assert!(launcher.open_bindings(&host).await.is_err());
    std::fs::remove_dir(&sidecar).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let outside = env.root.join("outside");
        create_private_dir(&outside).unwrap();
        std::fs::write(outside.join(BINDINGS_FILE), "[]").unwrap();
        symlink(outside.join(BINDINGS_FILE), &sidecar).unwrap();
        assert!(launcher.open_bindings(&host).await.is_err(), "a link");
        std::fs::remove_file(&sidecar).unwrap();
        let made = std::process::Command::new("mkfifo").arg(&sidecar).status();
        assert!(made.unwrap().success(), "mkfifo failed");
        assert!(launcher.open_bindings(&host).await.is_err(), "a FIFO");
        std::fs::remove_file(&sidecar).unwrap();
        let moved = env.root.join("moved");
        std::fs::rename(&host.dir, &moved).unwrap();
        symlink(&outside, &host.dir).unwrap();
        assert!(
            launcher.open_bindings(&host).await.is_err(),
            "a linked folder"
        );
        std::fs::remove_file(&host.dir).unwrap();
        std::fs::rename(&moved, &host.dir).unwrap();
    }
    let long = [good, vec![b' '; 17 << 20]].concat();
    std::fs::write(&sidecar, long).unwrap();
    assert_eq!(
        launcher.open_bindings(&host).await,
        Ok(vec![second]),
        "no size makes the sidecar unreadable"
    );
}
