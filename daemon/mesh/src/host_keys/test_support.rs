//! A daemon whose leaf rotates on a manual clock, for every crate that tests a rotation.

use chrono::{DateTime, Utc};
use prost::Message;

use super::*;
use crate::test_host::{CoreConfig, TestHost};
use crate::v1;
use akort_daemon_kernel::clock::ManualClock;

pub const HOUR: u64 = 3_600_000;

pub fn tempdir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("akort-hk-{name}-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).expect("tempdir");
    dir
}

pub struct Host {
    pub dir: PathBuf,
    pub clock: Arc<ManualClock>,
    pub daemon: Arc<DaemonCore>,
    host: TestHost,
}

impl Host {
    pub fn open_on(host: &TestHost, dir: &Path, clock: &Arc<ManualClock>) -> Self {
        let daemon = host.open(CoreConfig::new(dir).with_clock(clock.clone()));
        Self {
            dir: dir.to_path_buf(),
            clock: clock.clone(),
            daemon,
            host: host.clone(),
        }
    }

    pub fn reopen(self) -> Self {
        let (host, dir, clock) = (self.host.clone(), self.dir.clone(), self.clock.clone());
        self.daemon.shutdown();
        drop(self.daemon);
        Self::open_on(&host, &dir, &clock)
    }

    pub fn at(&self, ms: u64) {
        self.clock
            .set(DateTime::<Utc>::from_timestamp_millis(ms as i64).expect("time"));
    }

    pub fn keys(&self) -> Arc<HostKeys> {
        self.daemon.mesh().host_keys().expect("keys")
    }

    pub async fn record(&self) -> v1::SpkiRotationRecord {
        let stored = self
            .daemon
            .host(|tx| Ok(crate::storage::read_meta(tx.sql(), "mesh.spki_rotation")))
            .await
            .expect("host")
            .expect("read")
            .expect("meta")
            .expect("record");
        v1::SpkiRotationRecord::decode(hex::decode(stored).expect("hex").as_slice())
            .expect("decode")
    }

    pub fn policy(&self) -> Arc<tls::RotationPolicy> {
        Arc::new(tls::RotationPolicy::new(
            self.daemon.environment_id(),
            self.keys().ed25519.verifying_key().to_bytes(),
        ))
    }
}

/// Crash states: each writes one half of a rotation step, for a reopen to finish.
impl Host {
    /// The key file announces a new leaf, whose SPKI is returned; its record never commits.
    pub fn announce_in_file_only(&self, next_not_before_ms: u64, finalize_at_ms: u64) -> [u8; 32] {
        let keys = self.keys();
        let next = generate_leaf().expect("leaf");
        let spki = next.spki_sha256;
        let announced = keys.with_leaves(
            clone_leaf(&keys.tls_leaf),
            Some(LeafRotation::Announced {
                next,
                next_not_before_ms,
                finalize_at_ms,
            }),
        );
        write_private(&HostKeys::path(&self.dir), &announced.encode()).expect("file only");
        spki
    }

    /// The key file switches to the announced leaf; the running daemon never swaps.
    pub fn switch_in_file_only(&self, finalize_at_ms: u64) {
        let current = self.keys();
        let LeafRotation::Announced { next, .. } = current.rotation.as_ref().expect("announced")
        else {
            panic!("announced");
        };
        let switched = current.with_leaves(
            clone_leaf(next),
            Some(LeafRotation::Switched {
                retired: clone_leaf(&current.tls_leaf),
                finalize_at_ms,
            }),
        );
        write_private(&HostKeys::path(&self.dir), &switched.encode()).expect("file, no swap");
    }

    /// The Finalize record commits; the key file never drops the retired leaf.
    pub async fn finalize_in_record_only(&self) {
        let keys = self.keys();
        let step = self
            .daemon
            .host(move |tx| record_step(tx, &keys, false))
            .await
            .expect("host")
            .expect("finalize record only");
        assert_eq!(step, FileStep::Finalize);
    }
}

/// The key file holds a new leaf; the record transaction for it was lost.
pub fn replace_leaf_in_file_only(dir: &Path, keys: &HostKeys) -> HostKeys {
    let replaced = keys.with_leaves(generate_leaf().expect("leaf"), None);
    write_private(&HostKeys::path(dir), &replaced.encode()).expect("new leaf, tx lost");
    replaced
}

pub fn install(policy: &tls::RotationPolicy, record: &v1::SpkiRotationRecord) {
    policy
        .install(
            crate::pairing::rotation_message(record).as_bytes(),
            &record.origin_ed25519_sig,
        )
        .expect("signed record");
}

pub fn real_now_ms() -> u64 {
    Utc::now().timestamp_millis() as u64
}
