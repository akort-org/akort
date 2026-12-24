use chrono::{DateTime, Duration, Utc};
use parking_lot::Mutex;

/// Injected time source so decisions and tests never read the wall clock directly.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

#[derive(Debug)]
pub struct ManualClock {
    now: Mutex<DateTime<Utc>>,
}

impl ManualClock {
    pub fn new(start: DateTime<Utc>) -> Self {
        Self {
            now: Mutex::new(start),
        }
    }

    pub fn set(&self, at: DateTime<Utc>) {
        *self.now.lock() = at;
    }

    pub fn advance(&self, by: Duration) {
        let mut now = self.now.lock();
        *now += by;
    }
}

impl Clock for ManualClock {
    fn now(&self) -> DateTime<Utc> {
        *self.now.lock()
    }
}

/// FNV-1a 64-bit, used for stable digests of canonical request bytes and page-token scopes.
pub fn fnv64(parts: &[&[u8]]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for byte in *part {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

pub fn digest_hex(parts: &[&[u8]]) -> String {
    format!("{:016x}", fnv64(parts))
}

pub fn ts(at: DateTime<Utc>) -> prost_types::Timestamp {
    akort_proto::utc_to_timestamp(at)
}

pub fn from_ts(at: &prost_types::Timestamp) -> Option<DateTime<Utc>> {
    akort_proto::timestamp_to_utc("timestamp", at).ok()
}
