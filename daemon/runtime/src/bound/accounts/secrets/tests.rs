//! T12, T44 and the publication half of T46, on a whole daemon.

use std::io::Write;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use akort_daemon_kernel::mesh::SecretVault;
use tonic::Code;

use super::super::rig::{HookVault, Rig, completed, local_source, rejected};
use super::store;
use crate::error::DaemonError;
use crate::routing::accounts::{
    CredentialState, credential_state_at, read_client_key, reject_credential,
};
use crate::v1::{self, AccountSecretKind as Kind};

const ID: &str = "proxied";
const LIMIT: Duration = Duration::from_secs(20);
const MANAGEMENT: &str = "management-key-0001";
const FIRST: &str = "client-key-0001";
const SECOND: &str = "client-key-0002";
const THIRD: &str = "client-key-0003";

fn request(kind: Kind, secret: &str) -> v1::StoreAccountSecretRequest {
    v1::StoreAccountSecretRequest {
        provider_key: "claude".into(),
        source_id: ID.into(),
        kind: Some(kind as i32),
        secret: secret.into(),
    }
}

async fn put(rig: &Rig, kind: Kind, secret: &str) -> Result<String, tonic::Status> {
    let stored = tokio::time::timeout(LIMIT, store(&rig.daemon, request(kind, secret))).await;
    stored.expect("bounded").map(|stored| stored.secret_ref)
}

fn name(entry: &str) -> String {
    format!("akort/account/claude/{ID}/{entry}")
}

async fn entry(rig: &Rig, entry: &str) -> Option<String> {
    let found = rig.vault.inner.get(&name(entry)).await.expect("read");
    found.map(|key| String::from_utf8(key.to_vec()).expect("text"))
}

fn proxied() -> v1::AccountSource {
    v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Cliproxy as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::Cliproxy as i32),
        base_url: Some("https://proxy.test".into()),
        secret_ref: Some(format!("vault:{}", name("api-key"))),
        client_key_ref: Some(format!("vault:{}", name("client-key/a"))),
        upstream_identity: "org-proxied".into(),
        enabled: false,
        ..local_source("claude", ID)
    }
}

/// An account with both keys, turned on without asking its proxy.
async fn account() -> Rig {
    let rig = Rig::new();
    put(&rig, Kind::Management, MANAGEMENT)
        .await
        .expect("store");
    put(&rig, Kind::Client, FIRST).await.expect("store");
    let added = rig.add(proxied(), false).await;
    assert!(completed(&added), "{added:?}");
    rig.sql("UPDATE account_sources SET enabled = 1 WHERE account_id = 'proxied'")
        .await;
    rig
}

/// `(key, generation, epoch)` as a launch reads them.
type Launch = (String, u64, u64);

/// Reads on its own thread, so that it also works while the storing task is stopped in a vault hook.
fn launch(state: &Path, vault: &Arc<HookVault>) -> Launch {
    let (state, vault) = (state.to_path_buf(), Arc::clone(&vault.inner));
    let read = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let read =
            async { tokio::time::timeout(LIMIT, read_client_key(&state, &*vault, ID)).await };
        runtime.block_on(read)
    });
    let grant = read.join().expect("no panic").expect("bounded");
    let grant = grant.expect("a grant").expect("a CLIProxy account");
    (grant.key.to_string(), grant.generation, grant.epoch)
}

fn is(key: &str, generation: u64, epoch: u64) -> Launch {
    (key.to_owned(), generation, epoch)
}

#[tokio::test]
async fn equal_keys_are_refused_on_setup_and_on_rotation_in_both_orders() {
    for (first, second) in [
        (Kind::Management, Kind::Client),
        (Kind::Client, Kind::Management),
    ] {
        let rig = Rig::new();
        put(&rig, first, "same-key").await.expect("the first");
        let refused = put(&rig, second, "same-key").await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
        assert!(refused.message().contains("must differ"), "{refused}");
        assert!(!refused.message().contains("same-key"), "{refused}");
        assert_eq!(rig.vault.puts.load(Ordering::SeqCst), 1);
    }
    let rig = account().await;
    let puts = rig.vault.puts.load(Ordering::SeqCst);
    for (kind, key) in [(Kind::Client, MANAGEMENT), (Kind::Management, FIRST)] {
        let refused = put(&rig, kind, key).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument);
    }
    assert_eq!(rig.vault.puts.load(Ordering::SeqCst), puts);
    assert_eq!(launch(&rig.state, &rig.vault), is(FIRST, 1, 1));
}

#[tokio::test]
async fn equal_keys_sent_at_the_same_time_store_only_one() {
    for rig in [Rig::new(), account().await] {
        let (management, client) = tokio::join!(
            put(&rig, Kind::Management, "same-key"),
            put(&rig, Kind::Client, "same-key"),
        );
        assert!(
            management.is_ok() != client.is_ok(),
            "{management:?} {client:?}"
        );
    }
}

#[tokio::test]
async fn a_bad_request_is_refused_before_any_write() {
    let rig = Rig::new();
    let good = || request(Kind::Client, FIRST);
    let mut bad = vec![
        v1::StoreAccountSecretRequest {
            kind: None,
            ..good()
        },
        v1::StoreAccountSecretRequest {
            kind: Some(7),
            ..good()
        },
    ];
    for provider in ["local_v1", "codex", ""] {
        bad.push(v1::StoreAccountSecretRequest {
            provider_key: provider.into(),
            ..good()
        });
    }
    for source in ["", "..", "a/b"] {
        bad.push(v1::StoreAccountSecretRequest {
            source_id: source.into(),
            ..good()
        });
    }
    let long = "x".repeat(4097);
    for secret in ["", "line\nbreak", " edge", "edge ", "schlüssel", &long] {
        bad.push(request(Kind::Client, secret));
    }
    assert!(completed(
        &rig.add(local_source("claude", "own"), false).await
    ));
    bad.push(v1::StoreAccountSecretRequest {
        source_id: "own".into(),
        ..good()
    });
    for (index, request) in bad.into_iter().enumerate() {
        let refused = store(&rig.daemon, request).await.unwrap_err();
        assert_eq!(refused.code(), Code::InvalidArgument, "{index}: {refused}");
    }
    assert_eq!(rig.vault.puts.load(Ordering::SeqCst), 0);

    let rig = account().await;
    let puts = rig.vault.puts.load(Ordering::SeqCst);
    let foreign = v1::StoreAccountSecretRequest {
        provider_key: "opencode".into(),
        ..good()
    };
    let refused = store(&rig.daemon, foreign).await.unwrap_err();
    assert_eq!(refused.code(), Code::InvalidArgument);
    assert_eq!(rig.vault.puts.load(Ordering::SeqCst), puts);
}

#[tokio::test]
async fn adding_and_updating_need_both_issued_keys_stored_and_different() {
    let rig = Rig::new();
    assert!(rejected(&rig.add(proxied(), false).await), "nothing stored");
    put(&rig, Kind::Management, MANAGEMENT)
        .await
        .expect("store");
    assert!(rejected(&rig.add(proxied(), false).await), "no client key");
    let slot = name("client-key/a");
    rig.vault
        .inner
        .put(&slot, MANAGEMENT.as_bytes())
        .await
        .unwrap();
    assert!(rejected(&rig.add(proxied(), false).await), "equal keys");
    put(&rig, Kind::Client, FIRST).await.expect("store");
    for client_key_ref in [
        None,
        Some("vault:akort/account/claude/other/client-key/a".to_owned()),
        Some(format!("vault:{}", name("api-key"))),
    ] {
        let source = v1::AccountSource {
            client_key_ref,
            ..proxied()
        };
        assert!(rejected(&rig.add(source, false).await));
    }
    assert!(completed(&rig.add(proxied(), false).await));
    let listed = rig.row(ID).await.unwrap().client_secret_ref;
    assert_eq!(listed, proxied().client_key_ref);

    // Turning it on with a missing key stops before the proxy is asked; staying off does not need the keys.
    rig.vault.inner.delete(&slot).await.unwrap();
    let on = v1::AccountSource {
        enabled: true,
        ..proxied()
    };
    assert!(rejected(&rig.update(on).await));
    let switched = v1::AccountSource {
        client_key_ref: Some(format!("vault:{}", name("client-key/b"))),
        ..proxied()
    };
    assert!(rejected(&rig.update(switched).await));
    assert!(completed(&rig.update(proxied()).await));
}

#[tokio::test]
async fn an_endpoint_needs_a_provider_that_takes_custom_ones() {
    let rig = Rig::new();
    let custom = |provider: &str| v1::AccountSource {
        kind: Some(v1::AccountSourceKind::Custom as i32),
        refresh_owner: Some(v1::AccountRefreshOwner::None as i32),
        base_url: Some("http://127.0.0.1:9".into()),
        ..local_source(provider, "gpu")
    };
    assert!(rejected(&rig.add(custom("claude"), false).await));
    assert!(completed(&rig.add(custom("local_v1"), false).await));
}

#[tokio::test]
async fn a_rotation_switches_slot_generation_and_epoch_together_and_clears_the_mark() {
    let rig = account().await;
    let rejected = rig.daemon.host(|tx| {
        assert!(reject_credential(tx.sql, ID, None).expect("reject"));
        let mut row = tx.get::<v1::Account>(ID).cloned().expect("the account");
        row.sign_in_required = Some("rejected".into());
        tx.put(row);
        Ok(())
    });
    rejected.await.unwrap().unwrap();

    // The same key again changes nothing, the rejection included.
    let same = put(&rig, Kind::Client, FIRST).await.expect("a no-op");
    assert_eq!(same, format!("vault:{}", name("client-key/a")));
    let state = credential_state_at(&rig.state, ID).unwrap().unwrap();
    assert!(state.is_rejected());
    assert_eq!((state.generation, state.epoch), (1, 1));

    let fresh = put(&rig, Kind::Client, SECOND).await.expect("rotate");
    assert_eq!(fresh, format!("vault:{}", name("client-key/b")));
    let state = credential_state_at(&rig.state, ID).unwrap().unwrap();
    let expected = CredentialState {
        generation: 2,
        epoch: 2,
        rejected_epoch: Some(1),
    };
    assert_eq!(state, expected);
    let mark = rig.daemon.read(|state| {
        let row = state.get::<v1::Account>(ID).expect("the account");
        row.sign_in_required.clone()
    });
    assert_eq!(mark, None);
    assert_eq!(launch(&rig.state, &rig.vault), is(SECOND, 2, 2));
    assert_eq!(entry(&rig, "client-key/a").await, None);
}

#[tokio::test]
async fn a_writer_stopped_before_the_switch_leaves_the_old_key_working() {
    // Paused, then failed, right after the vault write.
    let rig = account().await;
    let (state, vault) = (rig.state.clone(), Arc::clone(&rig.vault));
    rig.vault.after_put(move || {
        assert_eq!(launch(&state, &vault), is(FIRST, 1, 1));
        Err(DaemonError::VaultUnavailable("locked".into()))
    });
    let failed = put(&rig, Kind::Client, SECOND).await.unwrap_err();
    assert_eq!(failed.code(), Code::Unavailable);
    // What a killed daemon leaves behind: the unused slot is written, the row is not.
    assert_eq!(entry(&rig, "client-key/b").await.as_deref(), Some(SECOND));
    assert_eq!(launch(&rig.state, &rig.vault), is(FIRST, 1, 1));

    rig.sql(
        "CREATE TRIGGER no_switch BEFORE UPDATE OF client_secret_ref ON account_sources
         BEGIN SELECT RAISE(ABORT, 'test'); END",
    )
    .await;
    assert!(put(&rig, Kind::Client, THIRD).await.is_err());
    assert_eq!(launch(&rig.state, &rig.vault), is(FIRST, 1, 1));
    rig.sql("DROP TRIGGER no_switch").await;
    put(&rig, Kind::Client, THIRD).await.expect("the retry");
    assert_eq!(launch(&rig.state, &rig.vault), is(THIRD, 2, 2));
}

#[tokio::test]
async fn a_writer_stopped_after_the_switch_leaves_the_new_key_working() {
    let rig = account().await;
    let (state, vault) = (rig.state.clone(), Arc::clone(&rig.vault));
    rig.vault.before_delete(move || {
        assert_eq!(launch(&state, &vault), is(SECOND, 2, 2));
        Err(DaemonError::VaultUnavailable("locked".into()))
    });
    put(&rig, Kind::Client, SECOND).await.expect("switched");
    assert_eq!(entry(&rig, "client-key/a").await.as_deref(), Some(FIRST));
    assert_eq!(launch(&rig.state, &rig.vault), is(SECOND, 2, 2));

    // The next rotation overwrites the retired key.
    put(&rig, Kind::Client, THIRD).await.expect("rotate again");
    assert_eq!(entry(&rig, "client-key/a").await.as_deref(), Some(THIRD));
    assert_eq!(entry(&rig, "client-key/b").await, None);
    assert_eq!(launch(&rig.state, &rig.vault), is(THIRD, 3, 3));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

fn files_below(folder: &Path, found: &mut Vec<std::path::PathBuf>) {
    for item in std::fs::read_dir(folder).expect("list") {
        let path = item.expect("entry").path();
        let kind = std::fs::symlink_metadata(&path).expect("stat").file_type();
        if kind.is_dir() {
            files_below(&path, found);
        } else if kind.is_file() {
            found.push(path);
        }
    }
}

#[tokio::test]
async fn no_key_reaches_a_database_row_a_receipt_or_the_log() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _capture = tracing::subscriber::set_default(subscriber);

    let rig = account().await;
    put(&rig, Kind::Client, SECOND).await.expect("rotate");
    let refused = put(&rig, Kind::Client, MANAGEMENT).await.unwrap_err();
    let state = credential_state_at(&rig.state, ID).unwrap().unwrap();
    let grant = read_client_key(&rig.state, &*rig.vault, ID).await;
    assert!(matches!(grant, Ok(Some(_))), "{grant:?}");
    let source = v1::AccountSource {
        generation: state.generation,
        client_key_ref: Some(format!("vault:{}", name("client-key/b"))),
        ..proxied()
    };
    let receipt = rig.update(source).await;
    assert!(completed(&receipt), "{receipt:?}");
    let shown = format!("{refused:?} {receipt:?} {grant:?}");

    let logged = log.0.lock().unwrap().clone();
    assert!(holds(&logged, "account_secret_refused"), "the log is read");
    let mut files = Vec::new();
    files_below(&rig.state, &mut files);
    let stored: Vec<_> = files
        .iter()
        .map(|file| std::fs::read(file).expect("read"))
        .collect();
    assert!(
        stored.iter().any(|bytes| holds(bytes, "client-key/b")),
        "the database is read"
    );
    for key in [MANAGEMENT, FIRST, SECOND] {
        assert!(!holds(&logged, key), "a key in the log");
        assert!(!shown.contains(key), "a key in an answer");
        assert!(
            !stored.iter().any(|bytes| holds(bytes, key)),
            "a key on disk"
        );
    }
}
