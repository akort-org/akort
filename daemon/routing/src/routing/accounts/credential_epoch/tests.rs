//! T69: rejecting and confirming a login by its epoch, on the real schema.

use super::*;

/// `(generation, credential_epoch, rejected_epoch)`.
type Epochs = (i64, i64, Option<i64>);

const FRESH: Epochs = (1, 1, None);

fn db() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open");
    crate::storage::migrate_schema(&mut conn).expect("migrate");
    for id in ["acct", "other"] {
        conn.execute(
            "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
               priority, refresh_owner, base_url, secret_ref, created_at_ms, updated_at_ms)
             VALUES (?1, 'claude', 'org-' || ?1, 'cliproxy', 0, 'cliproxy', 'https://proxy.test',
                     'keychain:p', 1, 1)",
            params![id],
        )
        .expect("insert the source");
    }
    conn
}

fn epochs(sql: &Connection, id: &str) -> Epochs {
    sql.query_row(
        "SELECT generation, credential_epoch, rejected_epoch FROM account_sources WHERE account_id = ?1",
        params![id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .expect("read the epochs")
}

/// Raises `column` of `acct` by one, as a sign-in or a binding change does.
fn raise(sql: &Connection, column: &str) {
    let update =
        format!("UPDATE account_sources SET {column} = {column} + 1 WHERE account_id = 'acct'");
    assert_eq!(sql.execute(&update, []).expect("raise"), 1);
}

fn reject(sql: &Connection, epoch: Option<u64>) -> bool {
    reject_credential(sql, "acct", epoch).expect("reject")
}

fn confirm(sql: &Connection, generation: u64, epoch: u64) -> bool {
    confirm_credential(sql, "acct", generation, epoch).expect("confirm")
}

#[test]
fn a_rejection_marks_the_current_epoch_named_or_not() {
    for named in [false, true] {
        let conn = db();
        assert!(reject(&conn, named.then_some(1)));
        assert_eq!(epochs(&conn, "acct"), (1, 1, Some(1)));
        assert!(reject(&conn, named.then_some(1)), "a repeat still marks");
        assert_eq!(epochs(&conn, "acct"), (1, 1, Some(1)));

        raise(&conn, "credential_epoch");
        assert!(reject(&conn, named.then_some(2)));
        assert_eq!(epochs(&conn, "acct"), (1, 2, Some(2)));
        assert_eq!(epochs(&conn, "other"), FRESH, "only the named account");
    }
}

#[test]
fn a_rejection_of_another_epoch_marks_nothing() {
    let conn = db();
    raise(&conn, "credential_epoch");
    for epoch in [0, 1, 3, u64::MAX] {
        assert!(!reject(&conn, Some(epoch)), "epoch {epoch}");
        assert_eq!(epochs(&conn, "acct"), (1, 2, None), "epoch {epoch}");
    }
    assert!(reject(&conn, None));
    for epoch in [0, 1, 3, u64::MAX] {
        assert!(!reject(&conn, Some(epoch)), "epoch {epoch}");
        assert_eq!(epochs(&conn, "acct"), (1, 2, Some(2)), "epoch {epoch}");
    }
}

#[test]
fn a_confirmation_clears_the_mark_and_may_be_repeated() {
    let conn = db();
    assert!(confirm(&conn, 1, 1), "nothing was rejected");
    assert!(reject(&conn, None));
    assert!(reject_credential(&conn, "other", None).expect("reject the other"));
    for _ in 0..2 {
        assert!(confirm(&conn, 1, 1));
        assert_eq!(epochs(&conn, "acct"), FRESH);
    }
    assert_eq!(
        epochs(&conn, "other"),
        (1, 1, Some(1)),
        "only the named account"
    );
    assert!(
        reject(&conn, Some(1)),
        "a confirmed login can be rejected again"
    );
    assert_eq!(epochs(&conn, "acct"), (1, 1, Some(1)));
}

#[test]
fn a_confirmation_is_refused_once_the_generation_or_the_epoch_moved() {
    for (column, moved) in [
        ("generation", (2, 1, Some(1))),
        ("credential_epoch", (1, 2, Some(2))),
    ] {
        let conn = db();
        raise(&conn, column);
        assert!(reject(&conn, None));
        for (generation, epoch) in [(1, 1), (3, 3), (u64::MAX, u64::MAX)] {
            assert!(!confirm(&conn, generation, epoch), "{column}");
            assert_eq!(epochs(&conn, "acct"), moved, "{column}");
        }
    }
}

#[test]
fn a_number_too_large_to_store_matches_not_even_the_largest_stored_one() {
    let conn = db();
    let largest = i64::MAX;
    conn.execute(
        "UPDATE account_sources SET generation = ?1, credential_epoch = ?1, rejected_epoch = ?1
         WHERE account_id = 'acct'",
        params![largest],
    )
    .expect("raise to the largest");
    let (stored, beyond) = (largest as u64, largest as u64 + 1);
    assert!(!reject(&conn, Some(beyond)));
    for (generation, epoch) in [(beyond, stored), (stored, beyond)] {
        assert!(!confirm(&conn, generation, epoch));
    }
    assert_eq!(epochs(&conn, "acct"), (largest, largest, Some(largest)));
    assert!(confirm(&conn, stored, stored));
}

#[test]
fn an_unknown_account_is_an_error() {
    let conn = db();
    for result in [
        reject_credential(&conn, "absent", None),
        reject_credential(&conn, "absent", Some(1)),
        confirm_credential(&conn, "absent", 1, 1),
    ] {
        assert!(
            matches!(&result, Err(AccountError::NotFound(id)) if id == "absent"),
            "{result:?}"
        );
    }
}

#[test]
fn a_rollback_undoes_both() {
    let mut conn = db();
    let tx = conn.transaction().expect("begin");
    assert!(reject(&tx, None));
    assert_eq!(epochs(&tx, "acct"), (1, 1, Some(1)));
    tx.rollback().expect("roll back");
    assert_eq!(epochs(&conn, "acct"), FRESH);

    let tx = conn.transaction().expect("begin");
    assert!(reject(&tx, None));
    tx.commit().expect("commit");
    let tx = conn.transaction().expect("begin");
    assert!(confirm(&tx, 1, 1));
    assert_eq!(epochs(&tx, "acct"), FRESH);
    tx.rollback().expect("roll back");
    assert_eq!(epochs(&conn, "acct"), (1, 1, Some(1)));
}
