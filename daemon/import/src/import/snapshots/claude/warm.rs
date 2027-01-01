// SPDX-License-Identifier: AGPL-3.0-only
//! Parallel reads that bring the start of many session files into the system's file cache.

use std::io::Read;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::import::snapshots::dir::Dir;
use crate::import::snapshots::session::SessionFile;

/// Fewer files than this are read faster without threads.
const MIN_FILES: usize = 64;
const MAX_THREADS: usize = 8;
/// Nearly every session of Umcode names its launcher within these bytes.
const HEAD_BYTES: u64 = 24 * 1024;
const MAX_TIME: Duration = Duration::from_secs(10);

/// Reads the start of each file once and discards it; the listing budget limits how many there are. A file
/// that fails here fails again in the scan, which reports it.
pub(super) fn warm(dir: &Dir, paths: &[String]) {
    if paths.len() < MIN_FILES {
        return;
    }
    let started = Instant::now();
    let (next, bytes) = (AtomicUsize::new(0), AtomicU64::new(0));
    let work = || {
        let mut buf = Vec::new();
        while started.elapsed() < MAX_TIME {
            let Some(path) = paths.get(next.fetch_add(1, Ordering::Relaxed)) else {
                return;
            };
            bytes.fetch_add(read_head(dir, path, &mut buf), Ordering::Relaxed);
        }
    };
    let threads = thread::scope(|scope| {
        let spawn = |_| {
            let worker = thread::Builder::new().name("claude-warm".to_owned());
            worker.spawn_scoped(scope, work).ok()
        };
        (0..MAX_THREADS).map_while(spawn).count()
    });
    let files = next.load(Ordering::Relaxed).min(paths.len());
    let bytes = bytes.load(Ordering::Relaxed);
    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    if threads < MAX_THREADS {
        tracing::warn!(reason = "claude_warm_thread_failed", threads, files);
    }
    if started.elapsed() >= MAX_TIME {
        tracing::warn!(reason = "claude_warm_deadline", files, bytes, elapsed_ms);
    } else {
        tracing::debug!(files, bytes, elapsed_ms, "warmed the Claude Code sessions");
    }
}

fn read_head(dir: &Dir, path: &str, buf: &mut Vec<u8>) -> u64 {
    buf.clear();
    let Ok(file) = SessionFile::open(dir, path) else {
        return 0;
    };
    // The scan stops early in most files, so the system's read-ahead would mostly fetch unused data.
    file.expect_short_reads();
    let read = file.head(HEAD_BYTES).map(|mut head| head.read_to_end(buf));
    read.map_or(0, |read| read.unwrap_or(0) as u64)
}
