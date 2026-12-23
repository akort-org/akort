use akort_daemon::clock::digest_hex;
use rusqlite::Connection;

use crate::query_plans::Rows;
use crate::support::MIGRATION_SQLS;

pub(crate) fn all_rows(conn: &Connection, sql: &str) -> Rows {
    let mut stmt = conn.prepare(sql).expect("prepare");
    let width = stmt.column_count();
    stmt.query_map([], |row| (0..width).map(|i| row.get(i)).collect())
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

/// The digests released databases recorded for 0001..=0012; shipped bytes must never drift from them.
const RELEASED_CHECKSUMS: [(i64, &str); 12] = [
    (1, "c1082fecc47670fc"),
    (2, "939f899fd57b23e8"),
    (3, "c0bbb985d0cb7b12"),
    (4, "374ab8d935cfa784"),
    (5, "e7657113b931d014"),
    (6, "b28563215ef5a6e3"),
    (7, "9754b06b2879adc5"),
    (8, "2a08114eae3359ea"),
    (9, "b43fd1a23fd7330b"),
    (10, "014779fc37873220"),
    (11, "beb71ead4b10831c"),
    (12, "ed34b415f88a059c"),
];

pub(crate) fn released(through: i64) -> Rows {
    RELEASED_CHECKSUMS
        .iter()
        .filter(|(v, _)| *v <= through)
        .map(|(v, sum)| vec![(*v).into(), (*sum).to_owned().into()])
        .collect()
}

#[test]
fn shipped_migrations_1_through_12_keep_their_released_checksums() {
    let shipped: Rows = MIGRATION_SQLS[..12]
        .iter()
        .map(|(v, sql)| vec![(*v).into(), digest_hex(&[sql.as_bytes()]).into()])
        .collect();
    assert_eq!(shipped, released(12));
}

pub(crate) const CHECKSUMS: &str =
    "SELECT version, checksum FROM schema_migrations ORDER BY version";
