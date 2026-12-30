//! A launch on an account without an `account_sources` row, with and without an account database.

use std::path::Path;
use std::sync::Arc;

use rusqlite::Connection;

use super::resolve_and_verify_launch_home;
use super::test_support::{Dir, Shown};

#[test]
fn a_launch_without_a_source_row_is_refused_once_there_is_a_database() {
    let dir = Dir::new();
    let state = dir.0.join("state");
    let user = dir.0.join("home");
    let own = dir
        .pool(Arc::new(Shown::default()))
        .prepare_local_home("claude", "orphan")
        .unwrap();
    let cached = state.join("claude/inst-1/home");
    std::fs::create_dir_all(&cached).unwrap();
    let resolve = |explicit: Option<&Path>, key: &str| {
        resolve_and_verify_launch_home(&state, "claude", key, explicit, &[&user])
    };
    let launches = [
        ("orphan", None, Some(&own)),
        ("orphan", Some(&own), Some(&own)),
        ("orphan", Some(&cached), Some(&cached)),
        ("absent", None, None),
        ("absent", Some(&cached), Some(&cached)),
    ];
    for (key, explicit, home) in launches {
        assert_eq!(
            resolve(explicit.map(|home| home.as_path()), key),
            Ok(home.cloned()),
            "without a database: {key} {explicit:?}"
        );
    }

    let mut conn = Connection::open(state.join(crate::storage::DATABASE_FILE)).unwrap();
    crate::storage::migrate_schema(&mut conn).unwrap();
    for (key, explicit, _) in launches {
        assert_eq!(
            resolve(explicit.map(|home| home.as_path()), key),
            Err(format!(
                "account {key} is not registered; add it in Settings, Accounts"
            )),
            "{explicit:?}"
        );
    }
}
