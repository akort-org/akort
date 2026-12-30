use akort_daemon_kernel::storage::DATABASE_FILE;
use akort_daemon_runtime::daemon::AkortDaemon;
use akort_proto::v1;
use rusqlite::types::Value;
use rusqlite::{Connection, params};

use crate::common::*;

pub(crate) const ENV: &str = "env-schema";

pub(crate) const PRINCIPAL_SHARED: &str = "principal-shared";

pub(crate) const DEVICE_A: &str = "device-a";

pub(crate) const DEVICE_B: &str = "device-b";

pub(crate) type Rows = Vec<Vec<Value>>;

pub(crate) fn db(dir: &TestDir) -> Connection {
    Connection::open(dir.path().join(DATABASE_FILE)).expect("db")
}

pub(crate) fn fresh_db(name: &str) -> (TestDir, Connection) {
    let dir = TestDir::new(name);
    shutdown(AkortDaemon::open(plain_config(&dir, ENV, clock())).expect("open daemon"));
    let conn = db(&dir);
    conn.pragma_update(None, "foreign_keys", "ON")
        .expect("foreign_keys as the daemon runs");
    (dir, conn)
}

pub(crate) fn has_column(conn: &Connection, table: &str, column: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get::<_, i64>(0),
    )
    .expect("pragma")
        == 1
}

pub(crate) fn has_object(conn: &Connection, kind: &str, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = ?1 AND name = ?2",
        params![kind, name],
        |row| row.get::<_, i64>(0),
    )
    .expect("sqlite_master")
        == 1
}

pub(crate) fn all_rows(conn: &Connection, sql: &str) -> Rows {
    let mut stmt = conn.prepare(sql).expect("prepare");
    let width = stmt.column_count();
    stmt.query_map([], |row| (0..width).map(|i| row.get(i)).collect())
        .expect("query")
        .collect::<Result<_, _>>()
        .expect("rows")
}

/// Registers two devices of one principal; their secrets are `secret-<device id>`.
pub(crate) async fn register_shared_devices(daemon: &akort_daemon_runtime::daemon::AkortDaemon) {
    daemon
        .host(|tx| {
            for device in [DEVICE_A, DEVICE_B] {
                tx.put(v1::Device {
                    r#ref: Some(tx.make_ref("devices", device, 1)),
                    label: device.to_owned(),
                    principal_id: PRINCIPAL_SHARED.into(),
                    platform_key: "ios".into(),
                    revoked: false,
                    ..Default::default()
                });
                tx.internal().device_credentials.insert(
                    device.to_owned(),
                    akort_daemon_kernel::identity::credential_digest(
                        device,
                        &format!("secret-{device}"),
                    ),
                );
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("register paired devices");
}
