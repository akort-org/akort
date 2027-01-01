// SPDX-License-Identifier: AGPL-3.0-only
//! Keeps the last T3 Code scans in memory, so that stage and commit need not read the whole database again.

use std::collections::VecDeque;
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::{Feed, Root, Scan, SourceKind, StreamRequest, Streamed, t3};
use crate::error::{Rejection, invalid};

const MAX_KEPT: usize = 2;
const KEPT_FOR: Duration = Duration::from_secs(30 * 60);

/// The newest scan of each of the last few T3 Code sources; no other kind is kept.
pub struct KeptScans {
    kept_for: Duration,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    /// Oldest first.
    scans: VecDeque<Arc<KeptScan>>,
    /// Someone calls `evict` when the oldest one expires.
    has_timer: bool,
}

/// The kept scans as one principal sees them; those of others are never used.
#[derive(Clone, Copy)]
pub struct Keeper<'a> {
    pub scans: &'a KeptScans,
    pub principal: &'a str,
}

pub(super) struct KeptScan {
    principal: String,
    path: String,
    identity: (u64, u64),
    at: Instant,
    pub(super) scan: Scan,
    pub(super) source: t3::Kept,
}

impl KeptScan {
    fn is_of(&self, principal: &str, path: &str) -> bool {
        self.principal == principal && self.path == path
    }
}

impl Default for KeptScans {
    fn default() -> Self {
        Self::new(KEPT_FOR)
    }
}

impl KeptScans {
    pub fn new(kept_for: Duration) -> Self {
        Self {
            kept_for,
            held: Mutex::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Frees the scan of a source whose import is settled, or whose use was refused.
    pub fn forget(&self, principal: &str, path: &str) {
        let mut held = self.lock();
        held.scans.retain(|kept| !kept.is_of(principal, path));
    }

    /// True when a scan is held and no timer runs; the caller then starts the only one, which calls `evict`.
    pub fn arm(&self) -> bool {
        let mut held = self.lock();
        let needs_timer = !held.scans.is_empty() && !held.has_timer;
        held.has_timer |= needs_timer;
        needs_timer
    }

    /// Frees what has expired and returns when to call again, or None once the timer may end.
    pub fn evict(&self) -> Option<Duration> {
        let mut held = self.lock();
        held.scans.retain(|kept| kept.at.elapsed() < self.kept_for);
        let ages = held.scans.iter().map(|kept| kept.at.elapsed());
        let next = ages
            .max()
            .map(|oldest| self.kept_for.saturating_sub(oldest));
        held.has_timer = next.is_some();
        next
    }
}

impl Keeper<'_> {
    /// The scan of this very source, or None with the reason in the log.
    pub(super) fn find(&self, root: &Root) -> Option<Arc<KeptScan>> {
        let held = self.scans.lock();
        let of_path = || held.scans.iter().filter(|kept| kept.path == root.path);
        let found = of_path().find(|kept| kept.principal == self.principal);
        let cause = match found {
            None if of_path().next().is_some() => "other_actor",
            None => "none",
            Some(kept) if kept.at.elapsed() >= self.scans.kept_for => "expired",
            Some(kept) if kept.identity != root.identity => "root_changed",
            Some(kept)
                if kept.source.databases() != t3::Databases::named(&root.dir, root.is_dir) =>
            {
                "database_replaced"
            }
            Some(kept) => return Some(Arc::clone(kept)),
        };
        drop(held);
        log_full_scan(cause);
        None
    }

    fn put(&self, kept: KeptScan) {
        let mut held = self.scans.lock();
        let scans = &mut held.scans;
        scans.retain(|other| !other.is_of(&kept.principal, &kept.path));
        scans.push_back(Arc::new(kept));
        while scans.len() > MAX_KEPT {
            scans.pop_front();
        }
    }

    pub(super) fn forget(&self, path: &str) {
        self.scans.forget(self.principal, path);
    }
}

pub(super) fn log_full_scan(cause: &'static str) {
    tracing::info!(
        reason = "umcode_scan_not_reused",
        cause,
        "the Umcode database is scanned in full"
    );
}

/// Scans a source and keeps a T3 Code scan; `reuse` takes the kept one while the source is still the same.
pub fn scan_keeping(
    keeper: Keeper<'_>,
    reuse: bool,
    kind: SourceKind,
    raw: &str,
    state_dir: &Path,
) -> Result<Scan, Rejection> {
    if kind != SourceKind::T3Code {
        return crate::import::source::scan(kind, raw, state_dir);
    }
    let root = Root::open(raw, state_dir)?;
    if reuse && let Some(found) = keeper.find(&root) {
        return Ok(found.scan.clone());
    }
    #[cfg(any(test, feature = "test-support"))]
    crate::import::source::hooks::record_scan(raw);
    let at = Instant::now();
    let mut scan = None;
    let mut feed = Feed {
        path: root.path.clone(),
        identity: root.identity,
        request: &StreamRequest::scan_only(),
        emit: &mut |part| {
            if let Streamed::Scan(found) = part {
                scan = Some(*found);
            }
            ControlFlow::Continue(())
        },
    };
    let source = t3::scan(&root.dir, root.is_dir, state_dir, &mut feed, true)?;
    let scan = scan.ok_or_else(invalid)?;
    match source {
        Some(source) => keeper.put(KeptScan {
            principal: keeper.principal.to_owned(),
            path: root.path,
            identity: root.identity,
            at,
            scan: scan.clone(),
            source,
        }),
        // An older scan must not stand in for the one just shown.
        None => keeper.forget(&root.path),
    }
    Ok(scan)
}
