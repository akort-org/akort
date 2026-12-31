use std::fs::File;
use std::os::fd::AsFd;
use std::path::PathBuf;

use akort_daemon_kernel::test_support::TempDir;
use akort_providers::provider::{AuthImport, IdentityExtractor};
use rusqlite::Connection;
use serde_json::{Value, json};

use crate::auth::{LOGIN_FILE, LoginAccount};
use crate::login_store::{
    DbLogin, LoginReadError, holds_login, read_account_auth_at, read_db, read_db_decided,
    read_db_during,
};

const SCHEMA: &str = "CREATE TABLE credential (id TEXT PRIMARY KEY, integration_id TEXT, label TEXT NOT NULL, \
     value TEXT NOT NULL, connector_id TEXT, method_id TEXT, active INTEGER, \
     time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);";
const BUSY: &str = "OpenCode is writing its login database; try again";

struct Folder(TempDir);

impl Folder {
    fn new() -> Self {
        Self(TempDir::new("opencode-login-store"))
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.0.join(name)
    }

    fn open(&self) -> File {
        File::open(&self.0.0).unwrap()
    }

    fn database(&self) -> Connection {
        database(&self.path("opencode.db"))
    }

    fn auth_file(&self, body: &Value) -> Vec<u8> {
        // Spaced as OpenCode writes it, so that an unchanged file is told from a rewritten one.
        let bytes = serde_json::to_vec_pretty(body).unwrap();
        std::fs::write(self.path(LOGIN_FILE), &bytes).unwrap();
        bytes
    }

    fn auth(&self) -> Option<Value> {
        let bytes = read_account_auth_at(self.open().as_fd()).unwrap()?;
        Some(serde_json::from_slice(&bytes).unwrap())
    }

    fn mark(&self) -> [u8; 32] {
        let login = LoginAccount.derived(self.open().as_fd()).unwrap();
        login.expect("the database decides").mark
    }

    fn error(&self) -> &'static str {
        let derived = LoginAccount.derived(self.open().as_fd()).unwrap_err();
        assert!(read_account_auth_at(self.open().as_fd()).is_err());
        assert!(holds_login(self.open().as_fd()).is_err());
        derived
    }
}

fn database(path: &std::path::Path) -> Connection {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn
}

fn sign_in(
    conn: &Connection,
    id: &str,
    provider: &str,
    value: &Value,
    active: Option<i64>,
    at: i64,
) {
    let sql = "INSERT OR REPLACE INTO credential (id, integration_id, label, value, active, time_created, time_updated) \
               VALUES (?1, ?2, 'default', ?3, ?4, ?5, ?5)";
    conn.execute(sql, (id, provider, value.to_string(), active, at))
        .unwrap();
}

fn key(key: &str) -> Value {
    json!({ "type": "key", "key": key })
}

fn token(name: &str, expires: i64) -> Value {
    json!({ "type": "oauth", "methodID": "device", "access": format!("a-{name}"), "refresh": format!("r-{name}"),
        "expires": expires, "metadata": { "accountID": "me" } })
}

fn file_token(name: &str, expires: i64) -> Value {
    json!({ "type": "oauth", "access": format!("a-{name}"), "refresh": format!("r-{name}"),
        "expires": expires, "accountId": "me" })
}

#[test]
fn t16_a_login_only_in_the_database_is_found_checked_and_identified() {
    let folder = Folder::new();
    assert!(
        LoginAccount
            .derived(folder.open().as_fd())
            .unwrap()
            .is_none()
    );
    assert_eq!(folder.auth(), None);
    let conn = folder.database();
    sign_in(&conn, "cred_1", "openai", &token("one", 1000), Some(1), 1);
    sign_in(
        &conn,
        "cred_2",
        "azure",
        &json!({ "type": "key", "key": "k", "metadata": { "resourceName": "r", "n": 1 } }),
        Some(1),
        2,
    );
    let login = LoginAccount
        .derived(folder.open().as_fd())
        .unwrap()
        .unwrap();
    assert_eq!(LoginAccount.check(&login.files), Ok(()));
    let keys = LoginAccount.identify(&login.files, None).unwrap();
    assert!(!keys.is_empty());
    assert_eq!(
        folder.auth(),
        Some(json!({
            "openai": file_token("one", 1000),
            "azure": { "type": "api", "key": "k", "metadata": { "resourceName": "r" } },
        }))
    );
}

#[test]
fn a_database_without_the_table_leaves_the_file_in_charge() {
    let folder = Folder::new();
    let bytes = folder.auth_file(&json!({ "openai": { "type": "api", "key": "k" } }));
    let conn = Connection::open(folder.path("opencode.db")).unwrap();
    conn.execute_batch("CREATE TABLE session (id TEXT);")
        .unwrap();
    assert!(matches!(
        read_db(folder.open().as_fd()),
        Ok(DbLogin::Absent)
    ));
    assert!(
        LoginAccount
            .derived(folder.open().as_fd())
            .unwrap()
            .is_none()
    );
    assert_eq!(
        read_account_auth_at(folder.open().as_fd()).unwrap(),
        Some(bytes)
    );
}

#[test]
fn rows_that_opencode_imported_from_the_file_leave_its_bytes_in_charge() {
    let folder = Folder::new();
    let bytes = folder.auth_file(&json!({
        "openai": file_token("one", 1000),
        "https://known.example/": { "type": "wellknown", "key": "ENV", "token": "t" },
    }));
    let conn = folder.database();
    sign_in(&conn, "cred_1", "openai", &token("one", 1000), None, 1);
    sign_in(&conn, "cred_2", "https://known.example", &key("t"), None, 1);
    let read = read_account_auth_at(folder.open().as_fd()).unwrap();
    assert_eq!(
        read,
        Some(bytes),
        "a lease or snapshot of the file still matches"
    );
}

#[test]
fn the_row_opencode_uses_is_the_active_one_then_the_newest() {
    let folder = Folder::new();
    let conn = folder.database();
    sign_in(&conn, "cred_1", "openai", &key("active"), Some(1), 1);
    sign_in(&conn, "cred_2", "openai", &key("inactive"), Some(0), 9);
    sign_in(&conn, "cred_3", "opencode", &key("older"), None, 1);
    sign_in(&conn, "cred_4", "opencode", &key("newer"), None, 2);
    let auth = folder.auth().unwrap();
    assert_eq!(auth["openai"]["key"], "active");
    assert_eq!(auth["opencode"]["key"], "newer");
}

#[test]
fn t17_the_row_wins_except_over_a_later_token_of_the_same_login() {
    let someone_else = json!({ "type": "oauth", "access": "a", "refresh": "r", "expires": 9000, "accountId": "you" });
    let cases = [
        (token("row", 2000), file_token("old", 1000), "r-row"),
        (token("row", 1000), file_token("rotated", 2000), "r-rotated"),
        (token("row", 1000), someone_else, "r-row"),
        (token("row", 0), file_token("old", 2000), "r-row"),
    ];
    for (row, file, wins) in cases {
        let folder = Folder::new();
        folder.auth_file(&json!({ "openai": file }));
        sign_in(&folder.database(), "cred_1", "openai", &row, Some(1), 1);
        assert_eq!(folder.auth().unwrap()["openai"]["refresh"], wins, "{file}");
    }
    let folder = Folder::new();
    folder.auth_file(&json!({ "openai": { "type": "api", "key": "old" } }));
    sign_in(
        &folder.database(),
        "cred_1",
        "openai",
        &key("new"),
        Some(1),
        1,
    );
    assert_eq!(folder.auth().unwrap()["openai"]["key"], "new");
}

#[test]
fn t18_what_cannot_be_read_is_reported_and_never_skipped() {
    let login = json!({ "openai": { "type": "api", "key": "k" } });
    let folder = Folder::new();
    folder.auth_file(&login);
    std::fs::write(folder.path("opencode.db"), vec![b'x'; 8192]).unwrap();
    assert_eq!(folder.error(), "OpenCode's login database cannot be read");

    for bad in [
        "not json",
        r#"{"type":"new-form"}"#,
        r#"{"type":"oauth","access":"a"}"#,
        "[]",
    ] {
        let folder = Folder::new();
        folder.auth_file(&login);
        let conn = folder.database();
        sign_in(&conn, "cred_1", "openai", &key("fine"), Some(1), 1);
        sign_in(&conn, "cred_2", "other", &key("k"), Some(1), 1);
        conn.execute(
            "UPDATE credential SET value = ?1 WHERE id = 'cred_2'",
            [bad],
        )
        .unwrap();
        let reason = "OpenCode's login database holds a login that cannot be read";
        assert_eq!(folder.error(), reason, "{bad}");
    }

    let folder = Folder::new();
    let elsewhere = folder.path("elsewhere");
    drop(database(&elsewhere));
    std::os::unix::fs::symlink(&elsewhere, folder.path("opencode.db")).unwrap();
    folder.error();
}

#[test]
fn a_blanked_login_is_signed_out_and_an_external_one_only_counts_as_a_login() {
    let folder = Folder::new();
    let conn = folder.database();
    let blank = json!({ "type": "oauth", "access": "", "refresh": "", "expires": 1 });
    sign_in(&conn, "cred_1", "openai", &blank, Some(1), 1);
    assert_eq!(folder.auth(), None);
    assert!(!holds_login(folder.open().as_fd()).unwrap());
    let external = json!({ "type": "external", "methodID": "cli" });
    sign_in(&conn, "cred_2", "copilot", &external, Some(1), 1);
    assert_eq!(folder.auth(), None);
    assert!(holds_login(folder.open().as_fd()).unwrap());
}

#[test]
fn t50_removing_the_last_login_signs_out_despite_an_old_file() {
    let folder = Folder::new();
    folder.auth_file(
        &json!({ "openai": { "type": "api", "key": "k" }, "opencode": file_token("x", 9000) }),
    );
    let conn = folder.database();
    sign_in(&conn, "cred_1", "openai", &key("k"), Some(1), 1);
    let auth = folder.auth().unwrap();
    assert!(
        auth.get("opencode").is_none(),
        "not listed means signed out"
    );
    conn.execute("DELETE FROM credential", []).unwrap();
    assert_eq!(folder.auth(), None);
    let login = LoginAccount
        .derived(folder.open().as_fd())
        .unwrap()
        .unwrap();
    assert!(login.files.is_empty());
    assert!(!holds_login(folder.open().as_fd()).unwrap());
}

#[test]
fn t51_signing_in_again_with_the_same_key_changes_the_mark() {
    let folder = Folder::new();
    let conn = folder.database();
    let empty = folder.mark();
    sign_in(&conn, "cred_1", "openai", &key("same"), Some(1), 1);
    let first = folder.mark();
    assert_ne!(first, empty);
    assert_eq!(folder.mark(), first, "reading changes nothing");
    let before = folder.auth();
    conn.execute("UPDATE credential SET time_updated = 2", [])
        .unwrap();
    assert_ne!(folder.mark(), first);
    assert_eq!(folder.auth(), before);
    sign_in(&conn, "cred_2", "openai", &key("unused"), Some(0), 9);
    let unused = folder.mark();
    conn.execute("DELETE FROM credential WHERE id = 'cred_2'", [])
        .unwrap();
    assert_eq!(
        folder.mark(),
        unused,
        "a row that is not in use is no sign-in"
    );
}

/// A database whose newest login is still in the write-ahead log only.
fn logged(folder: &Folder) -> Connection {
    let conn = folder.database();
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    conn.execute_batch("PRAGMA wal_autocheckpoint = 0;")
        .unwrap();
    sign_in(&conn, "cred_1", "openai", &key("old"), Some(1), 1);
    assert!(folder.path("opencode.db-wal").metadata().unwrap().len() > 0);
    conn
}

/// Reads while `during` runs in the first copy only; the key found and the number of copies.
fn read_disturbed(folder: &Folder, during: impl FnOnce()) -> (Value, usize) {
    let (mut during, mut copies) = (Some(during), 0);
    let read = read_db_during(folder.open().as_fd(), &mut || {
        copies += 1;
        if let Some(during) = during.take() {
            during();
        }
    });
    let Ok(DbLogin::Present { entries, .. }) = read else {
        panic!("no login was read");
    };
    (entries["openai"]["key"].clone(), copies)
}

#[test]
fn t52_a_commit_or_checkpoint_during_the_copy_is_copied_again() {
    let folder = Folder::new();
    let conn = logged(&folder);
    assert_eq!(read_disturbed(&folder, || {}), (json!("old"), 1));
    let commit = || sign_in(&conn, "cred_1", "openai", &key("new"), Some(1), 2);
    assert_eq!(read_disturbed(&folder, commit), (json!("new"), 2));
    let checkpoint = || {
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
    };
    assert_eq!(read_disturbed(&folder, checkpoint), (json!("new"), 2));
}

#[test]
fn t52_a_replaced_created_or_removed_file_is_noticed() {
    let folder = Folder::new();
    drop(folder.database());
    let create_log = || {
        let conn = Connection::open(folder.path("opencode.db")).unwrap();
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))
            .unwrap();
        sign_in(&conn, "cred_1", "openai", &key("logged"), Some(1), 1);
        // Leaked, so that no clean close folds the log back in.
        std::mem::forget(conn);
    };
    assert_eq!(read_disturbed(&folder, create_log), (json!("logged"), 2));
    assert!(folder.path("opencode.db-wal").exists());

    let same_log = || {
        let (log, copy) = (folder.path("opencode.db-wal"), folder.path("copy"));
        std::fs::copy(&log, &copy).unwrap();
        std::fs::rename(&copy, &log).unwrap();
    };
    assert_eq!(read_disturbed(&folder, same_log), (json!("logged"), 2));

    let replacement = database(&folder.path("other.db"));
    sign_in(
        &replacement,
        "cred_9",
        "openai",
        &key("replaced"),
        Some(1),
        1,
    );
    drop(replacement);
    let replace = || {
        std::fs::remove_file(folder.path("opencode.db-wal")).unwrap();
        std::fs::rename(folder.path("other.db"), folder.path("opencode.db")).unwrap();
    };
    assert_eq!(read_disturbed(&folder, replace), (json!("replaced"), 2));

    let folder = Folder::new();
    let conn = logged(&folder);
    let remove_log = || drop(conn);
    assert_eq!(read_disturbed(&folder, remove_log), (json!("old"), 2));
    assert!(!folder.path("opencode.db-wal").exists());
}

#[test]
fn t52_a_database_that_never_rests_is_an_error_after_five_copies() {
    let folder = Folder::new();
    let conn = logged(&folder);
    let mut copies = 0;
    let read = read_db_during(folder.open().as_fd(), &mut || {
        copies += 1;
        sign_in(&conn, "cred_1", "openai", &key("again"), Some(1), copies);
    });
    let Err(LoginReadError { reason, .. }) = read else {
        panic!("a torn copy was used");
    };
    assert_eq!((reason, copies), (BUSY, 5));
    assert!(read_db_decided(folder.open().as_fd()).unwrap().is_some());
}
