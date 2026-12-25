use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

use crate::harness::adapters::codex::test_support::{
    LegacyHost, accept_ws, channel_uri, holds_session, legacy_socket, read_stored_binding,
    read_text, server_frame, short_root, write_binding_record, write_legacy_record,
};
use crate::harness::adapters::codex::{CodexAppServer, CodexConfig};
use crate::harness::pool::{SessionKey, TerminateOutcome};
use crate::process::ProcfsHost;
use crate::provider_wiring::production;
use crate::providers::core::provider::ProviderSettings;

#[cfg(target_os = "linux")]
/// The Owner's recovery request for `key`'s current hold, then its pass.
async fn owner_recover(
    hibernator: &crate::harness::hibernation::Hibernator,
    daemon: &crate::daemon::AkortDaemon,
    key: &SessionKey,
) -> crate::harness::hibernation::Reconciled {
    use crate::harness::session_store as store;
    let probe = key.clone();
    let hold_id = store::write(daemon, move |tx| {
        let hold_id = store::session_hold_id(tx, &probe).expect("hold id");
        let meta = tx.internal().agents.get_mut(&probe.agent_id).expect("meta");
        meta.owner_recovery
            .retain(|request| request.hold_id != hold_id);
        meta.owner_recovery
            .push(crate::state::OwnerRecovery { hold_id, claim: 0 });
        Ok(hold_id)
    })
    .await
    .unwrap();
    let held = key.clone();
    let (handle, process) = store::write(daemon, move |tx| {
        let handle = store::load(tx.sql, &held)?.expect("session");
        let process = store::session_process(tx, &held);
        Ok((handle, process))
    })
    .await
    .unwrap();
    hibernator
        .reconcile_held(
            handle,
            process,
            crate::harness::hibernation::HeldPass::OwnerRequested { hold_id },
        )
        .await
        .unwrap()
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn pre_upgrade_warm_session_recovers_from_hold_after_owner_retirement() {
    use crate::daemon::test_support as ts;
    use crate::harness::hibernation::{Hibernator, Reconciled};
    use crate::harness::session_store::{self as store, HandleState};
    let dir = ts::TempDir::new("codex-upgrade");
    let clock = ts::clock();
    let daemon = ts::open(&dir, clock.clone());
    let codex = Arc::new(CodexAppServer::new(
        Arc::new(ProcfsHost),
        CodexConfig {
            binary: PathBuf::from("/bin/true"),
            state_dir: dir.0.join("codex"),
            env: BTreeMap::new(),
            exit_grace: Duration::from_secs(5),
            ..CodexConfig::default()
        },
    ));
    let hibernator = Hibernator::new(
        daemon.clone(),
        Arc::new(crate::harness::memory::FakeSampler::new(10.0)),
        clock,
        Arc::new(ProcfsHost),
    )
    .with_adapter("codex", codex.clone())
    .with_providers(production(&ProviderSettings::default()).unwrap());

    let mut exited = LegacyHost::spawn();
    let mut running = LegacyHost::spawn();
    let mut warm = Vec::new();
    for (agent, host) in [("gone", &exited), ("live", &running)] {
        let instance = dir.0.join("codex").join(agent);
        write_legacy_record(&instance, host.pid(), None);
        let key = ts::key(agent, "codex", "acct");
        let mut handle = ts::handle(&key, HandleState::Warm);
        handle.resume_attempt_id = Some(format!("resume-{agent}"));
        handle.session_bind_token = Some(format!("tok-{agent}"));
        handle.control_channel_uri = Some(channel_uri(&legacy_socket(&instance)));
        ts::seed_agent(&daemon, agent, akort_proto::v1::AgentState::Waiting).await;
        let id = agent.to_owned();
        store::write(&daemon, move |tx| {
            let mut row = tx
                .get::<akort_proto::v1::Agent>(&id)
                .cloned()
                .expect("agent");
            row.thread_id = format!("thread-{id}");
            tx.put(row);
            tx.internal().agents.entry(id).or_default();
            Ok(())
        })
        .await
        .unwrap();
        write_binding_record(
            &instance,
            &handle.binding().unwrap(),
            &format!("thr-{agent}"),
        );
        ts::seed(&daemon, handle).await;
        warm.push(key);
    }
    let (gone, live) = (warm[0].clone(), warm[1].clone());
    exited.0.kill().unwrap();
    exited.reap();

    let booted = hibernator.reconcile_on_boot().await.unwrap();
    for key in [&gone, &live] {
        assert!(
            booted.contains(&(key.clone(), Reconciled::RecoveryHold)),
            "{booted:?}"
        );
        assert_eq!(ts::get(&daemon, key).await.state, HandleState::RecoveryHold);
    }

    let recovered = owner_recover(&hibernator, &daemon, &gone).await;
    assert_ne!(recovered, Reconciled::RecoveryHold);
    assert_eq!(ts::get(&daemon, &gone).await.state, HandleState::Hibernated);

    assert_eq!(
        owner_recover(&hibernator, &daemon, &live).await,
        Reconciled::RecoveryHold,
        "a still-running unverified host keeps the hold"
    );
    assert_eq!(
        ts::get(&daemon, &live).await.state,
        HandleState::RecoveryHold
    );

    let uri = ts::get(&daemon, &live)
        .await
        .control_channel_uri
        .expect("uri");
    assert_eq!(
        codex.retire_unverified_host(&uri).await,
        Ok(TerminateOutcome::NotRunning)
    );
    running.reap();
    let recovered = owner_recover(&hibernator, &daemon, &live).await;
    assert_ne!(recovered, Reconciled::RecoveryHold);
    assert_eq!(ts::get(&daemon, &live).await.state, HandleState::Hibernated);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ordinary_owner_recovery_retires_live_pre_upgrade_codex_host_and_refuses_mismatch() {
    use crate::daemon::test_support as ts;
    use crate::harness::hibernation::{Hibernator, Reconciled};
    use crate::harness::session_store::{self as store, HandleState};
    enum Skew {
        None,
        Gen,
        Attempt,
        Account,
        VerifiedHome,
    }
    for (agent, loaded, skew, should_release) in [
        ("match", Some("ext-acct"), Skew::None, true),
        ("mismatch", Some("other-thread"), Skew::None, false),
        ("gen", None, Skew::Gen, false),
        ("attempt", None, Skew::Attempt, false),
        ("account", None, Skew::Account, false),
        ("verified", None, Skew::VerifiedHome, false),
    ] {
        let dir = short_root();
        let clock = ts::clock();
        let daemon = ts::open(&dir, clock.clone());
        let codex = Arc::new(CodexAppServer::new(
            Arc::new(ProcfsHost),
            CodexConfig {
                binary: PathBuf::from("/bin/true"),
                state_dir: dir.0.join("codex"),
                env: BTreeMap::new(),
                exit_grace: Duration::from_secs(5),
                ..CodexConfig::default()
            },
        ));
        let hibernator = Hibernator::new(
            daemon.clone(),
            Arc::new(crate::harness::memory::FakeSampler::new(10.0)),
            clock,
            Arc::new(ProcfsHost),
        )
        .with_adapter("codex", codex.clone())
        .with_providers(production(&ProviderSettings::default()).unwrap());

        let host = LegacyHost::spawn();
        let instance = dir.0.join("codex").join(agent);
        let verified_home = dir.0.join("verified-home");
        write_legacy_record(
            &instance,
            host.pid(),
            matches!(skew, Skew::VerifiedHome).then_some(verified_home.as_path()),
        );
        let socket = legacy_socket(&instance);
        let uri = channel_uri(&socket);
        let account = match skew {
            Skew::Account => "other-acct",
            _ => "acct",
        };
        let key = ts::key(agent, "codex", account);
        let mut handle = ts::handle(&key, HandleState::Warm);
        handle.resume_attempt_id = Some(format!("resume-{agent}"));
        handle.session_bind_token = Some(format!("tok-{agent}"));
        handle.control_channel_uri = Some(uri.clone());
        let external = handle.external_session_id.clone().expect("external id");
        let binding = handle.binding().unwrap();
        ts::seed_agent(&daemon, agent, akort_proto::v1::AgentState::Waiting).await;
        let id = agent.to_owned();
        store::write(&daemon, move |tx| {
            let mut row = tx
                .get::<akort_proto::v1::Agent>(&id)
                .cloned()
                .expect("agent");
            row.thread_id = format!("thread-{id}");
            tx.put(row);
            tx.internal().agents.entry(id).or_default();
            Ok(())
        })
        .await
        .unwrap();
        let mut stored_binding = binding.clone();
        match skew {
            Skew::Gen => stored_binding.session_gen += 1,
            Skew::Attempt => stored_binding.resume_attempt_id.push_str("-stale"),
            _ => {}
        }
        write_binding_record(&instance, &stored_binding, &external);
        ts::seed(&daemon, handle).await;

        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let expects_lookup = loaded.is_some();
        let peer = tokio::spawn(async move {
            let Some(loaded) = loaded else {
                let _ = listener.accept().await;
                panic!("a refused recovery never connects");
            };
            let (mut reader, mut write) = accept_ws(&listener).await;
            let Some(request) = read_text(&mut reader).await else {
                panic!("thread/loaded/list expected");
            };
            let request: Value = serde_json::from_str(&request).unwrap();
            assert_eq!(request["method"], "thread/loaded/list");
            let answer = json!({ "id": request["id"], "result": { "data": [loaded] } });
            write
                .write_all(&server_frame(&answer.to_string()))
                .await
                .unwrap();
        });

        let booted = hibernator.reconcile_on_boot().await.unwrap();
        assert!(
            booted.contains(&(key.clone(), Reconciled::RecoveryHold)),
            "{agent}: {booted:?}"
        );
        assert_eq!(
            ts::get(&daemon, &key).await.state,
            HandleState::RecoveryHold
        );
        assert!(
            !holds_session(&codex, &binding.session_bind_token),
            "{agent}: an unverified host is never published into the supervisor"
        );

        let recovered = owner_recover(&hibernator, &daemon, &key).await;
        if expects_lookup {
            tokio::time::timeout(Duration::from_secs(10), peer)
                .await
                .expect("the fake host answered the one lookup")
                .unwrap();
        } else {
            assert!(!peer.is_finished(), "{agent}: refused before connecting");
            peer.abort();
        }
        let stored =
            read_stored_binding(&instance, &binding.session_bind_token).expect("binding record");
        assert_eq!(stored.binding, stored_binding);
        assert!(
            !holds_session(&codex, &binding.session_bind_token),
            "{agent}: the legacy host is still not published"
        );
        if should_release {
            assert_ne!(
                recovered,
                Reconciled::RecoveryHold,
                "{agent}: {recovered:?}"
            );
            assert_eq!(ts::get(&daemon, &key).await.state, HandleState::Hibernated);
            assert!(stored.unbound, "{agent}: ordinary owner recovery unbinds");
            assert_eq!(stored.thread_id.as_deref(), Some(external.as_str()));
        } else {
            assert_eq!(
                recovered,
                Reconciled::RecoveryHold,
                "{agent}: {recovered:?}"
            );
            assert_eq!(
                ts::get(&daemon, &key).await.state,
                HandleState::RecoveryHold
            );
            assert!(
                !stored.unbound,
                "{agent}: a mismatched host keeps the binding"
            );
        }
    }
}
