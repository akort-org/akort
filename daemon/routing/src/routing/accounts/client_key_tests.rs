use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use akort_daemon_kernel::mesh::memory_vault::MemoryVault;

use super::super::test_support::{Dir, PROXY, Shown, local};
use super::*;
use crate::Io;

const ID: &str = "proxied";

fn state(dir: &Dir) -> PathBuf {
    dir.0.join("state")
}

fn client_ref(slot: ClientSlot) -> String {
    client_secret_ref(SecretScheme::Vault, "claude", ID, slot)
}

/// A database with one enabled CLIProxy account on slot `a`.
fn database(dir: &Dir) -> Connection {
    let mut sql = Connection::open(state(dir).join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut sql).unwrap();
    let account = NewAccount {
        account_id: ID.into(),
        provider: "claude".into(),
        provider_account_id: "org-proxied".into(),
        priority: 0,
        binding: Binding::Cliproxy {
            base_url: PROXY.into(),
            secret_ref: account_secret_ref(SecretScheme::Vault, "claude", ID),
        },
    };
    let slot = client_ref(ClientSlot::A);
    let binding = &account.binding;
    insert_keyed(&sql, &account, binding, Some(&slot), None, true, 1).unwrap();
    sql
}

/// Writes `key` into the unused slot and switches to it, as `StoreAccountSecret` does.
async fn rotate(sql: &Connection, vault: &MemoryVault, key: &str) {
    let row = load(sql, ID).unwrap();
    let slot = active_slot(&row).unwrap().unwrap().other();
    let fresh = client_ref(slot);
    vault
        .put(secret_key(&fresh).unwrap(), key.as_bytes())
        .await
        .unwrap();
    let replaces = row.client_secret_ref.as_deref();
    publish_client_key(sql, ID, replaces, &fresh, 2).unwrap();
}

type Hook = Box<dyn FnOnce() + Send>;

/// Fetches first and runs its next hook after that, so the reader holds a key while the row moves on.
struct HeldReader<'a> {
    vault: &'a MemoryVault,
    hooks: Mutex<Vec<Hook>>,
    gets: AtomicUsize,
}

impl SecretVault for HeldReader<'_> {
    fn put<'a>(&'a self, key: &'a str, secret: &'a [u8]) -> Io<'a, Result<(), DaemonError>> {
        self.vault.put(key, secret)
    }

    fn get<'a>(&'a self, key: &'a str) -> Io<'a, Result<Option<Zeroizing<Vec<u8>>>, DaemonError>> {
        Box::pin(async move {
            let found = self.vault.get(key).await;
            self.gets.fetch_add(1, Ordering::SeqCst);
            let hook = self.hooks.lock().unwrap().pop();
            if let Some(hook) = hook {
                hook();
            }
            found
        })
    }

    fn delete<'a>(&'a self, key: &'a str) -> Io<'a, Result<(), DaemonError>> {
        self.vault.delete(key)
    }
}

async fn stored(key: &str) -> MemoryVault {
    let vault = MemoryVault::new();
    let slot = client_ref(ClientSlot::A);
    let name = secret_key(&slot).unwrap();
    vault.put(name, key.as_bytes()).await.unwrap();
    vault
}

#[tokio::test]
async fn a_reader_held_across_two_rotations_reads_again() {
    let dir = Dir::new();
    let sql = database(&dir);
    let vault = stored("one").await;
    // Both rotations: slot `a` is active again, with another key.
    let path = state(&dir).join(crate::storage::DATABASE_FILE);
    vault
        .put(secret_key(&client_ref(ClientSlot::B)).unwrap(), b"two")
        .await
        .unwrap();
    let held = HeldReader {
        vault: &vault,
        hooks: Mutex::new(vec![Box::new(move || {
            let sql = Connection::open(path).unwrap();
            let (a, b) = (client_ref(ClientSlot::A), client_ref(ClientSlot::B));
            publish_client_key(&sql, ID, Some(&a), &b, 2).unwrap();
            publish_client_key(&sql, ID, Some(&b), &a, 3).unwrap();
        })]),
        gets: AtomicUsize::new(0),
    };
    let grant = read_client_key(&state(&dir), &held, ID).await;
    let grant = grant.unwrap().unwrap();
    assert_eq!(held.gets.load(Ordering::SeqCst), 2);
    assert_eq!((grant.generation, grant.epoch), (3, 3));
    assert_eq!(grant.base_url, PROXY);
    assert_eq!(load(&sql, ID).unwrap().generation, 3);
}

#[tokio::test]
async fn a_row_that_changes_during_both_reads_is_refused() {
    let dir = Dir::new();
    drop(database(&dir));
    let vault = stored("one").await;
    let rename = |label: &'static str| -> Hook {
        let path = state(&dir).join(crate::storage::DATABASE_FILE);
        Box::new(move || {
            set_label(&Connection::open(path).unwrap(), ID, label, 2).unwrap();
        })
    };
    let held = HeldReader {
        vault: &vault,
        hooks: Mutex::new(vec![rename("second"), rename("first")]),
        gets: AtomicUsize::new(0),
    };
    let refused = read_client_key(&state(&dir), &held, ID).await.unwrap_err();
    assert!(refused.to_string().contains("kept changing"), "{refused}");
    assert_eq!(held.gets.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn only_an_enabled_settled_proxied_row_with_a_key_gives_a_grant() {
    let dir = Dir::new();
    let sql = database(&dir);
    let pool = dir.pool(Arc::new(Shown::default()));
    pool.register(&sql, &local(&pool, "own"), 1).await.unwrap();
    let (folder, empty) = (state(&dir), MemoryVault::new());
    let own = read_client_key(&folder, &empty, "own").await.unwrap();
    assert!(own.is_none(), "not a CLIProxy account");
    let missing = read_client_key(&folder, &empty, ID).await.unwrap_err();
    assert!(missing.to_string().contains("no stored client key"));
    let absent = read_client_key(&folder, &empty, "absent").await;
    assert!(matches!(absent, Err(AccountError::NotFound(_))));

    let vault = stored("one").await;
    let grant = read_client_key(&folder, &vault, ID).await.unwrap().unwrap();
    assert_eq!(grant.key.as_str(), "one");
    assert!(!format!("{grant:?}").contains("one"), "{grant:?}");
    rotate(&sql, &vault, "two").await;
    let grant = read_client_key(&folder, &vault, ID).await.unwrap().unwrap();
    assert_eq!((grant.key.as_str(), grant.generation), ("two", 2));

    disable(&sql, ID, 3).unwrap();
    let off = read_client_key(&folder, &vault, ID).await.unwrap_err();
    assert!(off.to_string().contains("turned off"), "{off}");
    sql.execute(
        "INSERT INTO rotation_attempts (attempt_id, agent_id, provider, from_account_id,
           to_account_id, reason, outcome, started_at_ms)
         VALUES ('m1', ?1, 'claude', 'own', ?2, ?3, 'pending', 1)",
        params![MOVE_AGENT_ID, ID, MOVE_REASON],
    )
    .unwrap();
    let moving = read_client_key(&folder, &vault, ID).await;
    assert!(matches!(moving, Err(AccountError::MoveInProgress { .. })));
}

#[test]
fn a_publication_needs_the_reference_it_read_and_the_unused_slot() {
    let dir = Dir::new();
    let sql = database(&dir);
    let (a, b) = (client_ref(ClientSlot::A), client_ref(ClientSlot::B));
    for (replaces, fresh) in [(None, &b), (Some(b.as_str()), &a), (Some(a.as_str()), &a)] {
        let refused = publish_client_key(&sql, ID, replaces, fresh, 2);
        assert!(matches!(refused, Err(AccountError::MoveTokenMismatch(_))));
    }
    let before = credential_state(&sql, ID).unwrap().unwrap();
    assert_eq!((before.generation, before.epoch), (1, 1));
    let row = publish_client_key(&sql, ID, Some(&a), &b, 2).unwrap();
    assert_eq!((row.generation, row.client_secret_ref), (2, Some(b)));
    let stamp = credential_state(&sql, ID).unwrap().unwrap().stamp();
    assert_eq!((stamp.generation, stamp.credential_epoch), (2, 2));
    assert_eq!(credential_state(&sql, "absent").unwrap(), None);
    assert!(advance_credential_epoch(&sql, "absent").is_err());
}

#[test]
fn a_secret_is_plain_header_text_and_a_reference_is_one_of_four_names() {
    for good in ["k", "sk-a b~", &"x".repeat(MAX_SECRET_BYTES)] {
        assert!(validate_secret(good.as_bytes()).is_ok());
    }
    let long = "x".repeat(MAX_SECRET_BYTES + 1);
    for bad in ["", " k", "k ", "k\n", "k\r\nX: y", "k\0", "ü", &long] {
        let refused = validate_secret(bad.as_bytes()).unwrap_err().to_string();
        assert!(bad.len() < 3 || !refused.contains(bad), "{refused}");
    }
    for slot in ClientSlot::ALL {
        for scheme in SecretScheme::ALL {
            let issued = client_secret_ref(scheme, "claude", ID, slot);
            assert_eq!(
                issued_client_slot(&issued, "claude", ID).unwrap(),
                (scheme, slot)
            );
            assert!(issued_client_slot(&issued, "claude", "other").is_err());
        }
    }
    let management = account_secret_ref(SecretScheme::Vault, "claude", ID);
    assert!(issued_client_slot(&management, "claude", ID).is_err());
}
