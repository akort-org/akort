//! Opens a test's daemon on a copy of a database that another test of the same `scripts/test.sh` run already built.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use parking_lot::Mutex;
use rusqlite::Connection;

use crate::clock::{ManualClock, digest_hex};
use crate::daemon::{AkortDaemon, DaemonConfig};
use crate::error::DaemonError;
use crate::fixture;
use crate::storage::{DATABASE_FILE, OpenOptions, Store};
use crate::test_support::TempDir;

/// The temp folder of one run of `scripts/test.sh`, deleted when it ends, so no template outlives its schema.
const RUN_ENV: &str = "AKORT_TEST_RUN";

/// The host-key record a daemon signs at its first open; a copy must not carry the one of the template's daemon.
const ROTATION_KEY: &str = "mesh.spki_rotation";

/// Seeded templates this process has used: each holds one stream epoch, which two daemons of a test must not share.
static USED: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// [`AkortDaemon::open`], where a state directory without a database first gets a copy of the run's template; not for tests of migration, seeding or a first open.
pub fn open(config: DaemonConfig) -> Result<Arc<AkortDaemon>, DaemonError> {
    match std::env::var_os(RUN_ENV) {
        Some(run) => open_in(Path::new(&run), config),
        None => AkortDaemon::open(config),
    }
}

pub(in crate::daemon) fn open_in(
    run: &Path,
    config: DaemonConfig,
) -> Result<Arc<AkortDaemon>, DaemonError> {
    let database = config.state_dir.join(DATABASE_FILE);
    if !database.try_exists()? {
        let template = template_for(run, &config);
        drop(akort_daemon_kernel::ipc::open_verified_state_dir(
            &config.state_dir,
        )?);
        std::fs::copy(&template, &database)
            .unwrap_or_else(|error| panic!("copy {template:?} to {database:?}: {error}"));
    }
    AkortDaemon::open(config)
}

/// The seeded template holds rows stamped 10:50, the instant most seeded tests open at; every other open gets the bare schema.
fn template_for(run: &Path, config: &DaemonConfig) -> PathBuf {
    if config.seed_atlas && config.clock.now() == fixture::at(10, 50) {
        let environment = config.environment_id.as_deref().expect("a seeded id");
        let catalog = format!("{:?}", config.account_providers.catalog());
        let inputs = [environment, &config.environment_name, &catalog].map(str::as_bytes);
        let template = run.join(format!("akort-seeded-{}.sqlite3", digest_hex(&inputs)));
        if USED.lock().insert(template.clone()) {
            publish(run, &template, |dir| build_seeded(dir, config));
            return template;
        }
    }
    let template = run.join("akort-schema.sqlite3");
    publish(run, &template, |dir| {
        drop(Store::open_preflight(dir, None).expect("create the schema template"));
    });
    template
}

/// Racing processes each build a whole database and rename it into place, so a reader sees none or a complete one.
fn publish(run: &Path, template: &Path, build: impl FnOnce(&Path)) {
    if template.try_exists().expect("look for the template") {
        return;
    }
    let scratch = TempDir(run.join(format!("akort-template-{}", uuid::Uuid::now_v7())));
    drop(
        akort_daemon_kernel::ipc::open_verified_state_dir(&scratch.0)
            .expect("create the template's folder"),
    );
    build(&scratch.0);
    let built = scratch.0.join(DATABASE_FILE);
    let wal = scratch.0.join(format!("{DATABASE_FILE}-wal"));
    let left = wal.try_exists().expect("look for a WAL");
    assert!(!left, "{built:?} is incomplete without its WAL");
    std::fs::rename(&built, template)
        .unwrap_or_else(|error| panic!("publish {template:?}: {error}"));
}

/// Seeds all but the account sources: the marker it leaves makes each copy's first open register those on its own state dir.
fn build_seeded(dir: &Path, config: &DaemonConfig) {
    let environment = config.environment_id.as_deref().expect("a seeded id");
    let clock = Arc::new(ManualClock::new(fixture::at(10, 50)));
    let daemon = AkortDaemon::open(
        DaemonConfig::new(dir)
            .with_environment(environment, config.environment_name.clone())
            .with_clock(clock.clone())
            .with_account_providers(Arc::clone(&config.account_providers)),
    )
    .expect("open the seeded template");
    daemon.shutdown();
    drop(daemon);
    let catalog = Arc::clone(config.account_providers.catalog());
    let store = Store::open(
        OpenOptions {
            state_dir: dir,
            environment_id: Some(environment),
            clock,
            outbox_notify: Default::default(),
            mesh: Default::default(),
        },
        |writer| {
            let seeded = writer.internal(|tx| {
                tx.install_providers(catalog);
                fixture::seed_template(tx)
            })?;
            seeded.map_err(|issue| DaemonError::Invalid(format!("seed rejected: {issue:?}")))
        },
    );
    drop(store.expect("seed the template"));
    let conn = Connection::open(dir.join(DATABASE_FILE)).expect("open the template");
    let removed = conn
        .execute("DELETE FROM meta WHERE key = ?1", [ROTATION_KEY])
        .expect("remove the host-key record");
    assert_eq!(removed, 1, "{ROTATION_KEY} is where the first open signs");
    let busy: bool = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .expect("fold the WAL into the template");
    assert!(!busy, "another connection still holds the template");
    conn.close().expect("close the template");
}
