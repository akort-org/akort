//! Streaming PlanVerifyLane acceptance (07 `verify_streaming`): git shapes, budgets, settlement and crash recovery.
// The serial guard spans awaits on purpose: each test owns a current-thread runtime and the lock only orders tests.
#![allow(clippy::await_holding_lock)]

#[cfg(target_os = "linux")]
mod common;

#[cfg(target_os = "linux")]
use std::collections::BTreeSet;
#[cfg(target_os = "linux")]
use std::fs;
use std::io::{self, BufRead, Read, Write};
#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::process::Command;
use std::sync::{Mutex, MutexGuard};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use akort_daemon_kernel::state::DiffCounts;
#[cfg(target_os = "linux")]
use akort_daemon_plan_engine::plan_engine::verify::{
    DiffBudget, VerifyCommand, manifest_path, read_manifest_counts, settle_attempt,
};
use akort_daemon_plan_engine::plan_engine::verify::{VerifyConfig, scan_patch_stats};
#[cfg(target_os = "linux")]
use akort_daemon_runtime::daemon::AkortDaemon;
#[cfg(target_os = "linux")]
use akort_daemon_runtime::fixture::ids;
#[cfg(target_os = "linux")]
use akort_daemon_supervisor::plan_engine::verify::worker::{
    AttemptOutcome, AttemptSpec, PathScope, StopAt, run_attempt, run_one, sweep_orphans,
};
use akort_proto::v1;
#[cfg(target_os = "linux")]
use akort_proto::v1::IssueCode;
#[cfg(target_os = "linux")]
use common::*;

#[global_allocator]
static ALLOC: akort_test_alloc::CountingAlloc = akort_test_alloc::CountingAlloc;

const MIB: usize = 1 << 20;
const PARSER_HEAP_BUDGET: usize = 256 * 1024;
#[cfg(target_os = "linux")]
const WALL_BUDGET: Duration = Duration::from_secs(2);
#[cfg(target_os = "linux")]
const VMHWM_BUDGET_KIB: u64 = 2 * 1024;
const LINE_BYTES: usize = 64;

/// Heap and RSS probes are process-wide, so every test runs alone.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(target_os = "linux")]
fn git(repo: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "protocol.file.allow=always",
        ])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .expect("spawn git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

#[cfg(target_os = "linux")]
fn init_repo(root: &Path) -> PathBuf {
    let repo = root.join("repo");
    fs::create_dir_all(&repo).expect("repo dir");
    git(&repo, &["init", "-q", "-b", "main"]);
    repo
}

#[cfg(target_os = "linux")]
fn put(repo: &Path, rel: &str, bytes: impl AsRef<[u8]>) {
    let path = repo.join(rel);
    fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
    fs::write(path, bytes).expect("write");
}

#[cfg(target_os = "linux")]
fn commit_all(repo: &Path, message: &str) -> String {
    git(repo, &["add", "-A"]);
    git(repo, &["commit", "-q", "-m", message]);
    git(repo, &["rev-parse", "HEAD"])
}

#[cfg(target_os = "linux")]
fn verify_config(root: &Path) -> VerifyConfig {
    VerifyConfig {
        snapshot_root: Some(root.join("verify/wt")),
        manifest_root: Some(root.join("verify/manifests")),
        ..VerifyConfig::default()
    }
}

#[cfg(target_os = "linux")]
fn spec(repo: &Path, base: &str, head: &str) -> AttemptSpec {
    AttemptSpec {
        attempt_id: uuid::Uuid::now_v7().to_string(),
        repo: Some(repo.to_owned()),
        base: base.to_owned(),
        head: head.to_owned(),
        scope: PathScope::Unrestricted,
        commands: Vec::new(),
        budget: None,
    }
}

#[cfg(target_os = "linux")]
fn shell(script: &str) -> VerifyCommand {
    VerifyCommand {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        env: Vec::new(),
    }
}

#[cfg(target_os = "linux")]
fn attempt(repo: &Path, base: &str, head: &str, config: &VerifyConfig) -> AttemptOutcome {
    run_attempt(&spec(repo, base, head), config).expect("attempt")
}

#[cfg(target_os = "linux")]
fn manifest_lines(config: &VerifyConfig, outcome: &AttemptOutcome) -> Vec<serde_json::Value> {
    fs::read_to_string(manifest_path(config, &outcome.manifest.digest).expect("path"))
        .expect("manifest")
        .lines()
        .map(|line| serde_json::from_str(line).expect("json line"))
        .collect()
}

/// The per-path entries of a manifest, skipping the header, outcome and counts lines.
#[cfg(target_os = "linux")]
fn entries(config: &VerifyConfig, outcome: &AttemptOutcome) -> Vec<serde_json::Value> {
    let lines = manifest_lines(config, outcome);
    lines[1..lines.len() - 2].to_vec()
}

#[cfg(target_os = "linux")]
fn entry<'a>(entries: &'a [serde_json::Value], path: &str) -> &'a serde_json::Value {
    entries
        .iter()
        .find(|entry| entry["path"] == path)
        .unwrap_or_else(|| panic!("no entry for {path}: {entries:?}"))
}

#[cfg(target_os = "linux")]
fn status_of(entry: &serde_json::Value) -> &str {
    entry["status"].as_str().expect("status")
}

fn line_of(file: usize, line: usize) -> String {
    let head = format!("l{file:04}x{line:03} ");
    let mut text = head.clone();
    text.extend(std::iter::repeat_n("abcdefghij", LINE_BYTES).flat_map(|s| s.chars()));
    text.truncate(LINE_BYTES - 1);
    text.push('\n');
    text
}

#[cfg(target_os = "linux")]
fn vm_hwm_kib() -> u64 {
    let status = fs::read_to_string("/proc/self/status").expect("status");
    let line = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .expect("/proc/self/status has no VmHWM line: the RSS budget cannot be measured");
    line.split_whitespace()
        .nth(1)
        .expect("kb")
        .parse()
        .expect("number")
}

// ---------------------------------------------------------------------------
// 16 MiB / 1,000 paths: wall time, VmHWM, allocator peak, disk-spooled manifest
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
const TIMED_RUNS: usize = 3;
const BIG_FILES: usize = 1000;
const BIG_LINES: usize = 263;

#[cfg(target_os = "linux")]
fn big_repo(root: &Path) -> (PathBuf, String, String) {
    let repo = init_repo(root);
    put(
        &repo,
        "legacy/untouched.txt",
        "<<<<<<< HEAD\nold\n=======\nnew\n>>>>>>> x\n",
    );
    put(&repo, "README.md", "base\n");
    let base = commit_all(&repo, "base");
    for file in 0..BIG_FILES {
        let body: String = (0..BIG_LINES).map(|line| line_of(file, line)).collect();
        put(
            &repo,
            &format!("src/m{:02}/f{file:04}.txt", file % 100),
            body,
        );
    }
    let head = commit_all(&repo, "head");
    (repo, base, head)
}

#[cfg(target_os = "linux")]
const TOTAL_ADDED: u64 = (BIG_FILES * BIG_LINES) as u64;

/// A timed or warm-up attempt only counts once it succeeded with the exact expected diff.
#[cfg(target_os = "linux")]
fn assert_big_outcome(config: &VerifyConfig, outcome: &AttemptOutcome) {
    assert!(outcome.passed, "{:?}", outcome.reason);
    assert_eq!(
        outcome.manifest.counts,
        DiffCounts {
            files: BIG_FILES as u64,
            added: TOTAL_ADDED,
            removed: 0
        }
    );
    let lines = manifest_lines(config, outcome);
    assert_eq!(
        lines.len(),
        BIG_FILES + 3,
        "header + entries + outcome + counts"
    );
    assert!(
        lines
            .iter()
            .all(|line| line["path"] != "legacy/untouched.txt"),
        "the untouched legacy file is never listed or scanned"
    );
    assert_eq!(
        read_manifest_counts(config, &outcome.manifest.digest).expect("counts"),
        outcome.manifest.counts
    );
}

#[cfg(target_os = "linux")]
fn assert_empty_outcome(config: &VerifyConfig, outcome: &AttemptOutcome) {
    assert!(outcome.passed, "{:?}", outcome.reason);
    assert_eq!(outcome.manifest.counts, DiffCounts::default());
    assert_eq!(
        manifest_lines(config, outcome).len(),
        3,
        "header + outcome + counts, no entries"
    );
}

#[cfg(target_os = "linux")]
const PROBE_ENV: &str = "AKORT_VERIFY_RSS_PROBE";

/// Re-execs this test binary so `VmHWM` starts from a fresh process; returns `(before, after)` KiB.
#[cfg(target_os = "linux")]
fn fresh_process_vm_hwm(dir: &Path, repo: &Path, base: &str, head: &str) -> (u64, u64) {
    let output = Command::new(std::env::current_exe().expect("current exe"))
        .args([
            "--exact",
            "rss_probe_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            PROBE_ENV,
            format!("{}\n{}\n{base}\n{head}", dir.display(), repo.display()),
        )
        .output()
        .expect("spawn the RSS probe child");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "RSS probe child failed: {stdout}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let line = stdout
        .lines()
        .find_map(|line| line.split_once("RSS_PROBE ").map(|(_, probe)| probe))
        .unwrap_or_else(|| panic!("the probe child did not run its test: {stdout}"));
    let field = |name: &str| -> u64 {
        line.split_whitespace()
            .find_map(|part| part.strip_prefix(name))
            .unwrap_or_else(|| panic!("{name} missing in {line:?}"))
            .parse()
            .expect("KiB number")
    };
    (field("before_kib="), field("after_kib="))
}

/// Child half of the RSS probe: only runs when the parent set `PROBE_ENV`, so a plain run is a no-op.
#[cfg(target_os = "linux")]
#[test]
fn rss_probe_child() {
    let Ok(spec) = std::env::var(PROBE_ENV) else {
        return;
    };
    let [dir, repo, base, head] = spec.lines().collect::<Vec<_>>()[..] else {
        panic!("malformed {PROBE_ENV}: {spec:?}");
    };
    let (dir, repo) = (PathBuf::from(dir), PathBuf::from(repo));
    let config = verify_config(&dir);
    for _ in 0..2 {
        assert_empty_outcome(&config, &attempt(&repo, head, head, &config));
    }
    let before = vm_hwm_kib();
    let outcome = attempt(&repo, base, head, &config);
    let after = vm_hwm_kib();
    assert_big_outcome(&config, &outcome);
    println!("RSS_PROBE before_kib={before} after_kib={after}");
}

#[cfg(target_os = "linux")]
#[test]
fn sixteen_mib_over_a_thousand_paths_streams_within_budget() {
    let _serial = serial();
    let dir = TestDir::new("big");
    let (repo, base, head) = big_repo(dir.path());
    let config = verify_config(dir.path());
    let total_added = TOTAL_ADDED;
    let diff_bytes = total_added * LINE_BYTES as u64;
    assert!(
        diff_bytes >= 16 * MIB as u64,
        "fixture is a 16 MiB diff: {diff_bytes}"
    );

    // Best-of-N empty-diff attempts warm caches and price the snapshot checkout every full attempt also pays.
    let mut snapshot_only = Duration::MAX;
    for _ in 0..TIMED_RUNS {
        let started = Instant::now();
        let empty = attempt(&repo, &head, &head, &config);
        let elapsed = started.elapsed();
        assert_empty_outcome(&config, &empty);
        snapshot_only = snapshot_only.min(elapsed);
    }

    let mut walls = Vec::new();
    let mut heap_peak = 0;
    let mut last = None;
    for _ in 0..TIMED_RUNS {
        let heap_before = akort_test_alloc::current();
        akort_test_alloc::reset_peak();
        let started = Instant::now();
        let outcome = attempt(&repo, &base, &head, &config);
        let elapsed = started.elapsed();
        let peak = akort_test_alloc::peak().saturating_sub(heap_before);
        assert_big_outcome(&config, &outcome);
        heap_peak = heap_peak.max(peak);
        walls.push(elapsed);
        last = Some(outcome);
    }
    let outcome = last.expect("at least one timed run");
    let wall = *walls.iter().min().expect("walls");
    let net = wall.saturating_sub(snapshot_only);
    let (hwm_before, hwm_after) = fresh_process_vm_hwm(dir.path(), &repo, &base, &head);
    let hwm_delta = hwm_after.saturating_sub(hwm_before);

    let manifest_file = manifest_path(&config, &outcome.manifest.digest).expect("path");
    let on_disk = fs::metadata(&manifest_file)
        .expect("manifest on disk")
        .len();
    assert_eq!(on_disk, outcome.manifest.size_bytes);
    let per_entry = on_disk / BIG_FILES as u64;
    assert!(
        per_entry <= 400,
        "~200 B per entry on disk, got {per_entry}"
    );
    assert_eq!(
        fs::read_dir(dir.path().join("verify/manifests/spool"))
            .map(|entries| entries.count())
            .unwrap_or(0),
        0,
        "the spool is renamed into the content-addressed store"
    );
    assert!(
        manifest_path(&config, &outcome.manifest.digest)
            .expect("path")
            .starts_with(dir.path().join("verify/manifests/sha256"))
    );

    let net_budget = if cfg!(debug_assertions) {
        WALL_BUDGET * 2
    } else {
        WALL_BUDGET
    };
    println!(
        "PERF: run_attempt diff wall (net) = {} ms (budget {} ms; raw best {} ms of {:?} ms, empty-diff baseline {} ms, {:.2} MiB / {BIG_FILES} paths)",
        net.as_millis(),
        net_budget.as_millis(),
        wall.as_millis(),
        walls.iter().map(Duration::as_millis).collect::<Vec<_>>(),
        snapshot_only.as_millis(),
        diff_bytes as f64 / MIB as f64,
    );
    println!(
        "PERF: VmHWM delta (fresh process, after warm-up) = {hwm_delta} KiB (budget {VMHWM_BUDGET_KIB} KiB; {hwm_before} -> {hwm_after} KiB)"
    );
    println!(
        "PERF: allocator peak across attempt = {} KiB; manifest {on_disk} B ({per_entry} B/entry)",
        heap_peak / 1024
    );
    assert!(
        net <= net_budget,
        "diff wall {net:?} (raw {wall:?} - baseline {snapshot_only:?}) over {net_budget:?}"
    );
    assert!(
        heap_peak <= (VMHWM_BUDGET_KIB as usize) * 1024,
        "allocator peak {heap_peak} B over the {VMHWM_BUDGET_KIB} KiB envelope"
    );
    assert!(
        hwm_delta <= VMHWM_BUDGET_KIB,
        "VmHWM grew {hwm_delta} KiB over {VMHWM_BUDGET_KIB} KiB ({hwm_before} -> {hwm_after} KiB)"
    );
}

// ---------------------------------------------------------------------------
// Parser heap: a counting allocator over a generated 16 MiB patch
// ---------------------------------------------------------------------------

/// Generates a `git diff -p -U0` stream of new files on demand through one fixed buffer.
struct PatchStream {
    buf: Vec<u8>,
    pos: usize,
    file: usize,
    files: usize,
    lines: usize,
}

impl PatchStream {
    fn new(files: usize, lines: usize) -> Self {
        Self {
            buf: Vec::with_capacity(256 * 1024),
            pos: 0,
            file: 0,
            files,
            lines,
        }
    }

    fn refill(&mut self) {
        self.buf.clear();
        self.pos = 0;
        while self.buf.len() < 32 * 1024 && self.file < self.files {
            let file = self.file;
            let path = format!("src/m{:02}/f{file:04}.txt", file % 100);
            write!(
                self.buf,
                "diff --git a/{path} b/{path}\nnew file mode 100644\nindex 0000000..1234567\n--- /dev/null\n+++ b/{path}\n@@ -0,0 +1,{} @@\n",
                self.lines
            )
            .expect("vec write");
            for line in 0..self.lines {
                self.buf.push(b'+');
                self.buf.extend_from_slice(line_of(file, line).as_bytes());
            }
            self.file += 1;
        }
    }
}

impl Read for PatchStream {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        let available = self.fill_buf()?;
        let len = available.len().min(out.len());
        out[..len].copy_from_slice(&available[..len]);
        self.consume(len);
        Ok(len)
    }
}

impl BufRead for PatchStream {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.pos >= self.buf.len() {
            self.refill();
        }
        Ok(&self.buf[self.pos..])
    }

    fn consume(&mut self, amount: usize) {
        self.pos += amount;
    }
}

fn heap_peak_of<T>(work: impl FnOnce() -> T) -> (T, usize) {
    let before = akort_test_alloc::current();
    akort_test_alloc::reset_peak();
    let value = work();
    (value, akort_test_alloc::peak().saturating_sub(before))
}

#[test]
fn parser_heap_stays_flat_on_a_generated_16_mib_patch() {
    let _serial = serial();
    let max_rule = VerifyConfig::default().max_rule_match_bytes;
    let mut peaks = Vec::new();
    for files in [60usize, BIG_FILES] {
        let stream = PatchStream::new(files, BIG_LINES);
        let ((counts, added, sections), peak) =
            heap_peak_of(|| scan_patch_stats(stream, max_rule).expect("scan"));
        assert_eq!(sections, files as u64);
        assert_eq!(counts.added, (files * BIG_LINES) as u64);
        assert_eq!(added, (files * BIG_LINES * LINE_BYTES) as u64);
        println!(
            "PERF: parser peak heap ({} case) = {} KiB over {:.2} MiB of added bytes, {files} paths (budget {} KiB)",
            if files == BIG_FILES {
                "16 MiB"
            } else {
                "1 MiB"
            },
            peak / 1024,
            added as f64 / MIB as f64,
            PARSER_HEAP_BUDGET / 1024
        );
        assert!(
            peak <= PARSER_HEAP_BUDGET,
            "parser peak {peak} B over budget at {files} files"
        );
        peaks.push(peak);
    }
    assert!(
        peaks[1] <= peaks[0] + 64 * 1024,
        "heap is independent of N: {peaks:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn parser_heap_is_bounded_on_a_rename_with_a_42_kb_and_55_kb_line() {
    let _serial = serial();
    let dir = TestDir::new("longline");
    let repo = init_repo(dir.path());
    let old_line = "o".repeat(42_000);
    let new_line = "n".repeat(55_000);
    put(
        &repo,
        "a.txt",
        format!("one\ntwo\n{old_line}\nfour\nfive\nsix\n"),
    );
    let base = commit_all(&repo, "base");
    fs::remove_file(repo.join("a.txt")).expect("rm");
    put(
        &repo,
        "b.txt",
        format!("one\ntwo\n{new_line}\nfour\nfive\nsix\n"),
    );
    let head = commit_all(&repo, "head");

    let patch = Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "diff",
            "-p",
            "-U0",
            "-M",
            "-C",
            "--no-color",
            "--src-prefix=a/",
            "--dst-prefix=b/",
            &base,
            &head,
        ])
        .output()
        .expect("git diff")
        .stdout;
    assert!(
        patch.len() > 97_000,
        "42 KB + 55 KB of line payload: {}",
        patch.len()
    );
    let max_rule = VerifyConfig::default().max_rule_match_bytes;
    let ((counts, added, sections), peak) =
        heap_peak_of(|| scan_patch_stats(patch.as_slice(), max_rule).expect("scan"));
    println!(
        "PERF: rename long-line parser peak heap = {} KiB (budget {} KiB)",
        peak / 1024,
        PARSER_HEAP_BUDGET / 1024
    );
    assert_eq!((sections, counts.added, counts.removed), (1, 1, 1));
    assert_eq!(
        added, 55_001,
        "exactly the one added line, with its newline"
    );
    assert!(
        peak <= PARSER_HEAP_BUDGET,
        "parser peak {peak} B over budget"
    );

    let config = verify_config(dir.path());
    let outcome = attempt(&repo, &base, &head, &config);
    assert!(outcome.passed, "{outcome:?}");
    assert_eq!(
        outcome.manifest.counts,
        DiffCounts {
            files: 1,
            added: 1,
            removed: 1
        }
    );
}

#[test]
fn parser_heap_is_bounded_on_renames_with_42_kb_and_55_kb_destination_paths() {
    let _serial = serial();
    let patch = rename_patch(&[(10, 42_000), (10, 55_000)]);
    let max_rule = VerifyConfig::default().max_rule_match_bytes;
    let (scanned, peak) = heap_peak_of(|| scan_patch_stats(patch.as_slice(), max_rule));
    println!(
        "PERF: parser peak heap (renames to 42,000 and 55,000 byte paths, 10-byte sources) = {} KiB (budget {} KiB)",
        peak / 1024,
        PARSER_HEAP_BUDGET / 1024
    );
    let (counts, added, sections) = scanned.expect("two valid rename sections scan");
    assert_eq!(
        (sections, counts.added, counts.removed, added),
        (2, 2, 2, 8)
    );
    assert!(
        peak <= PARSER_HEAP_BUDGET,
        "parser peak {peak} B over budget"
    );
}

#[test]
fn a_diff_git_header_line_over_64_kib_is_rejected_as_unavailable() {
    let _serial = serial();
    let patch = rename_patch(&[(42_000, 42_000), (55_000, 55_000)]);
    let max_rule = VerifyConfig::default().max_rule_match_bytes;
    let (scanned, peak) = heap_peak_of(|| scan_patch_stats(patch.as_slice(), max_rule));
    println!(
        "PERF: parser peak heap (header cap rejection, 84 KB and 110 KB header lines) = {} KiB (budget {} KiB)",
        peak / 1024,
        PARSER_HEAP_BUDGET / 1024
    );
    assert_eq!(
        scanned.expect_err("the 64 KiB header cap is enforced"),
        v1::VerificationEntryStatus::DiffUnavailable
    );
    assert!(
        peak <= PARSER_HEAP_BUDGET,
        "parser peak {peak} B over budget"
    );
}

/// One valid rename section per `(source length, destination length)`, each with a one-line hunk.
fn rename_patch(paths: &[(usize, usize)]) -> Vec<u8> {
    let name = |len: usize, fill: &str, ext: &str| format!("{}{ext}", fill.repeat(len - ext.len()));
    let mut patch = Vec::new();
    for (index, (src_len, dst_len)) in paths.iter().enumerate() {
        let src = name(*src_len, "s", ".old");
        let dst = name(*dst_len, if index == 0 { "x" } else { "y" }, ".new");
        write!(
            patch,
            "diff --git a/{src} b/{dst}\nsimilarity index 80%\nrename from {src}\nrename to {dst}\nindex 1234567..89abcde 100644\n--- a/{src}\n+++ b/{dst}\n@@ -1 +1 @@\n-old\n+new\n"
        )
        .expect("vec write");
    }
    patch
}

// ---------------------------------------------------------------------------
// Git shapes
// ---------------------------------------------------------------------------

/// base: legacy conflict-marker file, a rename source, a script and a text file; head touches every diff shape.
#[cfg(target_os = "linux")]
fn shapes_repo(root: &Path) -> (PathBuf, String, String) {
    let repo = init_repo(root);
    put(
        &repo,
        "legacy/old.txt",
        "keep\n<<<<<<< HEAD\nlegacy\n=======\nold\n>>>>>>> x\nend\n",
    );
    put(&repo, "a.txt", "one\ntwo\nthree\nfour\nfive\nsix\n");
    put(&repo, "run.sh", "#!/bin/sh\necho hi\n");
    put(&repo, "lib.txt", "lib\n");
    let base = commit_all(&repo, "base");

    fs::remove_file(repo.join("a.txt")).expect("rm");
    put(&repo, "b.txt", "one\ntwo\nTHREE\nfour\nfive\nsix\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).expect("chmod");
        symlink("lib.txt", repo.join("link")).expect("symlink");
    }
    let binary: Vec<u8> = (0..=255u8).cycle().take(4096).collect();
    put(&repo, "data.bin", binary);
    put(&repo, "plus.txt", "++a\n++b\n+++c\n--d\n");
    put(
        &repo,
        "legacy/old.txt",
        "keep\n<<<<<<< HEAD\nlegacy\n=======\nold\n>>>>>>> x\nend\nextra\n",
    );
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{base},vendor/sub"),
        ],
    );
    git(&repo, &["commit", "-q", "-m", "head"]);
    let head = git(&repo, &["rev-parse", "HEAD"]);
    (repo, base, head)
}

#[cfg(target_os = "linux")]
#[test]
fn rename_symlink_mode_submodule_binary_and_plus_lines_are_typed_entries() {
    let _serial = serial();
    let dir = TestDir::new("shapes");
    let (repo, base, head) = shapes_repo(dir.path());
    let config = verify_config(dir.path());
    let outcome = attempt(&repo, &base, &head, &config);
    let entries = entries(&config, &outcome);
    println!("{entries:#?}");
    assert!(
        outcome.passed,
        "metadata changes alone never fail: {outcome:?}"
    );

    let rename = entry(&entries, "b.txt");
    assert_eq!(rename["change_kind"], "R");
    assert!(status_of(rename).ends_with("PASSED"), "{rename}");
    assert!(
        entries.iter().all(|e| e["path"] != "a.txt"),
        "the old path is not a separate entry"
    );
    for (path, reason) in [
        ("run.sh", "mode"),
        ("link", "symlink"),
        ("vendor/sub", "submodule"),
        ("data.bin", "binary"),
    ] {
        let e = entry(&entries, path);
        assert!(status_of(e).ends_with("METADATA_CHANGED"), "{path}: {e}");
        assert_eq!(e["reason"], reason, "{path}");
    }
    assert_eq!(entry(&entries, "run.sh")["old_mode"], "100644");
    assert_eq!(entry(&entries, "run.sh")["new_mode"], "100755");
    assert_eq!(entry(&entries, "link")["new_mode"], "120000");
    assert_eq!(entry(&entries, "vendor/sub")["new_mode"], "160000");
    let plus = entry(&entries, "plus.txt");
    assert!(
        status_of(plus).ends_with("PASSED"),
        "source lines starting with `++`, `+++` and `--` are code, not headers: {plus}"
    );
    let legacy = entry(&entries, "legacy/old.txt");
    assert!(
        status_of(legacy).ends_with("PASSED"),
        "the scanner sees added bytes only, never pre-existing conflict markers: {legacy}"
    );
    // rename: 1 added/1 removed; plus.txt: 4 added; legacy: 1 added; symlink target: 1 added.
    let counts = outcome.manifest.counts;
    assert_eq!(counts.files, entries.len() as u64);
    assert!(counts.added >= 6, "{counts:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn plus_plus_plus_source_line_is_added_code_and_cannot_hide_a_following_marker() {
    let _serial = serial();
    let dir = TestDir::new("plusplus");
    let repo = init_repo(dir.path());
    put(&repo, "keep.txt", "keep\n");
    let base = commit_all(&repo, "base");
    put(
        &repo,
        "evil.txt",
        "++ looks like a header\n<<<<<<< HEAD\nx\n",
    );
    put(
        &repo,
        "evil2.txt",
        "+++ b/innocent.txt\n@@ -1 +1 @@\n<<<<<<< HEAD\n",
    );
    let head = commit_all(&repo, "head");
    let config = verify_config(dir.path());
    let outcome = attempt(&repo, &base, &head, &config);
    assert_eq!(
        outcome.reason.as_deref(),
        Some("FAILED_ENTRIES"),
        "{outcome:?}"
    );
    assert_eq!(outcome.failed_entries_total, 2);
    let paths: BTreeSet<_> = outcome
        .failed_entries
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(paths, BTreeSet::from(["evil.txt", "evil2.txt"]));
    assert_eq!(
        outcome.manifest.counts,
        DiffCounts {
            files: 2,
            added: 6,
            removed: 0
        }
    );
}

#[cfg(target_os = "linux")]
#[test]
fn rename_with_a_one_line_edit_is_one_added_line_and_checks_both_paths_against_the_scope() {
    let _serial = serial();
    let dir = TestDir::new("rename");
    let repo = init_repo(dir.path());
    put(&repo, "a.txt", "one\ntwo\nthree\nfour\nfive\nsix\n");
    let base = commit_all(&repo, "base");
    fs::remove_file(repo.join("a.txt")).expect("rm");
    put(&repo, "b.txt", "one\ntwo\nTHREE\nfour\nfive\nsix\n");
    let head = commit_all(&repo, "head");
    let config = verify_config(dir.path());

    let outcome = attempt(&repo, &base, &head, &config);
    assert!(outcome.passed, "{outcome:?}");
    assert_eq!(
        outcome.manifest.counts,
        DiffCounts {
            files: 1,
            added: 1,
            removed: 1
        },
        "a paired-blob rename, never a full-file addition"
    );
    assert_eq!(entries(&config, &outcome).len(), 1);

    let granted = |paths: &[&str]| AttemptSpec {
        scope: PathScope::Granted(paths.iter().map(|p| (*p).to_owned()).collect()),
        ..spec(&repo, &base, &head)
    };
    let new_only = run_attempt(&granted(&["b.txt"]), &config).expect("attempt");
    assert!(!new_only.passed);
    assert_eq!(
        new_only.reason.as_deref(),
        Some("OUT_OF_SCOPE:a.txt"),
        "old path aborts"
    );
    assert_eq!(new_only.manifest.counts, DiffCounts::default());
    assert!(
        entries(&config, &new_only).is_empty(),
        "an abort discards every entry"
    );
    let old_only = run_attempt(&granted(&["a.txt"]), &config).expect("attempt");
    assert_eq!(old_only.reason.as_deref(), Some("OUT_OF_SCOPE:b.txt"));
    assert!(
        run_attempt(&granted(&["a.txt", "b.txt"]), &config)
            .expect("attempt")
            .passed
    );
}

#[cfg(target_os = "linux")]
#[test]
fn dirty_working_tree_and_untouched_legacy_file_do_not_change_the_result() {
    let _serial = serial();
    let dir = TestDir::new("dirty");
    let (repo, base, head) = shapes_repo(dir.path());
    let config = verify_config(dir.path());
    let clean = attempt(&repo, &base, &head, &config);

    put(&repo, "lib.txt", "<<<<<<< dirty\nuncommitted\n");
    put(&repo, "untracked.txt", "<<<<<<< also dirty\n");
    git(&repo, &["add", "lib.txt"]);
    put(&repo, "lib.txt", "<<<<<<< dirty again\n");
    let status_before = git(
        &repo,
        &["status", "--porcelain=v2", "--untracked-files=all"],
    );
    let dirty = attempt(&repo, &base, &head, &config);

    assert_eq!(dirty.passed, clean.passed);
    assert_eq!(dirty.manifest.counts, clean.manifest.counts);
    let strip = |e: Vec<serde_json::Value>| serde_json::to_string(&e).expect("json");
    assert_eq!(
        strip(entries(&config, &dirty)),
        strip(entries(&config, &clean))
    );
    assert_eq!(
        git(
            &repo,
            &["status", "--porcelain=v2", "--untracked-files=all"]
        ),
        status_before,
        "the bound repo's dirty tree is read-only to verify"
    );
    assert_eq!(
        fs::read_to_string(repo.join("lib.txt")).expect("read"),
        "<<<<<<< dirty again\n"
    );
    assert!(
        entries(&config, &dirty)
            .iter()
            .all(|e| e["path"] != "lib.txt"),
        "uncommitted edits are outside the committed diff"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn committed_gitattributes_textconv_and_binary_markers_cannot_hide_additions() {
    let _serial = serial();
    let dir = TestDir::new("attrs");
    let repo = init_repo(dir.path());
    let converter = dir.path().join("conv.sh");
    fs::write(&converter, "#!/bin/sh\necho clean\n").expect("converter");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&converter, fs::Permissions::from_mode(0o755)).expect("chmod");
    }
    git(
        &repo,
        &[
            "config",
            "diff.conv.textconv",
            &converter.display().to_string(),
        ],
    );
    put(
        &repo,
        ".gitattributes",
        "*.dat diff=conv\nhidden.txt -diff\n",
    );
    put(&repo, "keep.txt", "keep\n");
    let base = commit_all(&repo, "base");
    put(&repo, "a.dat", "<<<<<<< HEAD\nmine\n");
    put(&repo, "hidden.txt", "<<<<<<< HEAD\nmine\n");
    let head = commit_all(&repo, "head");
    let config = verify_config(dir.path());

    let outcome = attempt(&repo, &base, &head, &config);
    assert_eq!(
        outcome.reason.as_deref(),
        Some("FAILED_ENTRIES"),
        "{outcome:?}"
    );
    let paths: BTreeSet<_> = outcome
        .failed_entries
        .iter()
        .map(|f| f.path.as_str())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from(["a.dat", "hidden.txt"]),
        "--no-textconv and the empty attr source expose both files' real bytes"
    );
    let all = entries(&config, &outcome);
    assert!(
        !status_of(entry(&all, "hidden.txt")).ends_with("METADATA_CHANGED"),
        "`-diff` is not honoured"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn literal_pathspec_characters_in_paths_are_taken_verbatim() {
    let _serial = serial();
    let dir = TestDir::new("literal");
    let repo = init_repo(dir.path());
    put(&repo, "keep.txt", "keep\n");
    let base = commit_all(&repo, "base");
    for name in [
        "*.txt",
        "[ab].txt",
        ":(exclude)x.txt",
        "a b.txt",
        "caf\u{e9}.txt",
    ] {
        put(&repo, name, "added\n");
    }
    let head = commit_all(&repo, "head");
    let config = verify_config(dir.path());
    let outcome = attempt(&repo, &base, &head, &config);
    assert!(outcome.passed, "{outcome:?}");
    let all = entries(&config, &outcome);
    assert_eq!(all.len(), 5);
    for name in [
        "*.txt",
        "[ab].txt",
        ":(exclude)x.txt",
        "a b.txt",
        "caf\u{e9}.txt",
    ] {
        assert!(status_of(entry(&all, name)).ends_with("PASSED"), "{name}");
    }
    assert_eq!(outcome.manifest.counts.added, 5);
}

// ---------------------------------------------------------------------------
// git exit mapping: non-zero exit vs an RLIMIT breach
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn big_text(lines: usize) -> String {
    (0..lines).map(|line| line_of(0, line % 1000)).collect()
}

#[cfg(target_os = "linux")]
#[test]
fn nonzero_git_diff_exit_is_diff_unavailable_and_an_rlimit_breach_is_a_memory_limit() {
    let _serial = serial();
    let dir = TestDir::new("limits");
    let repo = init_repo(dir.path());
    put(&repo, "keep.txt", "keep\n");
    let base = commit_all(&repo, "base");
    // 12 MiB of added text: more than a 32 MiB address space can diff, far less than the 1 GiB default.
    let size_lines = 12 * MIB / LINE_BYTES;
    put(&repo, "big.txt", big_text(size_lines));
    let head = commit_all(&repo, "head");
    let config = verify_config(dir.path());

    let healthy = attempt(&repo, &base, &head, &config);
    assert!(healthy.passed, "{healthy:?}");
    assert_eq!(healthy.manifest.counts.added, size_lines as u64);

    let tight = VerifyConfig {
        child_as_limit_bytes: 32 * MIB as u64,
        ..config.clone()
    };
    let memory = attempt(&repo, &base, &head, &tight);
    assert_eq!(
        memory.reason.as_deref(),
        Some("DIFF_MEMORY_LIMIT_EXCEEDED"),
        "{memory:?}"
    );
    assert!(!memory.passed);
    assert!(
        entries(&tight, &memory).is_empty(),
        "partial output is never accepted"
    );

    let starved = VerifyConfig {
        child_as_limit_bytes: 8 * MIB as u64,
        ..config.clone()
    };
    let unavailable = attempt(&repo, &base, &head, &starved);
    assert_eq!(
        unavailable.reason.as_deref(),
        Some("DIFF_UNAVAILABLE"),
        "git cannot even start under 8 MiB: no allocation-failure evidence, so not a memory verdict"
    );

    // A missing blob makes `git diff -p` exit 128 with no memory evidence.
    let loose = git(&repo, &["rev-parse", &format!("{head}:big.txt")]);
    let object = repo
        .join(".git/objects")
        .join(&loose[..2])
        .join(&loose[2..]);
    assert!(object.exists(), "loose object {object:?}");
    fs::remove_file(&object).expect("remove blob");
    let broken = attempt(&repo, &base, &head, &config);
    assert_eq!(
        broken.reason.as_deref(),
        Some("DIFF_UNAVAILABLE"),
        "{broken:?}"
    );
    assert!(!broken.passed);

    let unknown = attempt(&repo, &base, "no-such-rev", &config);
    assert_eq!(unknown.reason.as_deref(), Some("DIFF_UNAVAILABLE"));
}

// ---------------------------------------------------------------------------
// Snapshot mutation proof, budgets
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
#[test]
fn a_verify_command_that_writes_a_tracked_file_is_snapshot_mutated() {
    let _serial = serial();
    let dir = TestDir::new("mutate");
    let repo = init_repo(dir.path());
    put(&repo, "tracked.txt", "one\n");
    let base = commit_all(&repo, "base");
    put(&repo, "tracked.txt", "one\ntwo\n");
    let head = commit_all(&repo, "head");
    let config = verify_config(dir.path());

    let run = |script: &str| {
        let spec = AttemptSpec {
            commands: vec![shell(script)],
            ..spec(&repo, &base, &head)
        };
        run_attempt(&spec, &config).expect("attempt")
    };
    let clean = run(r#"test -f tracked.txt && case "$CARGO_TARGET_DIR" in "$PWD"*) exit 1;; esac"#);
    assert!(clean.passed, "{clean:?}");
    for script in [
        "echo mutated >> tracked.txt",
        "touch untracked.txt",
        "git -c user.name=t -c user.email=t@t commit -q --allow-empty -m x",
    ] {
        let outcome = run(script);
        assert_eq!(
            outcome.reason.as_deref(),
            Some("SNAPSHOT_MUTATED"),
            "{script}"
        );
        assert!(!outcome.passed);
    }
    assert_eq!(
        git(&repo, &["status", "--porcelain"]),
        "",
        "the bound repo is never touched"
    );
    assert_eq!(run("exit 3").reason.as_deref(), Some("COMMAND_FAILED:0"));
    let bloated = AttemptSpec {
        budget: Some(DiffBudget {
            max_files: 0,
            max_added: 0,
        }),
        ..spec(&repo, &base, &head)
    };
    assert_eq!(
        run_attempt(&bloated, &config)
            .expect("attempt")
            .reason
            .as_deref(),
        Some("BUDGET_EXCEEDED")
    );
    assert!(
        fs::read_dir(dir.path().join("verify/wt"))
            .map(|d| d.count())
            .unwrap_or(0)
            == 0,
        "every snapshot is removed"
    );
}

// ---------------------------------------------------------------------------
// Daemon-level flows: PlanVerifyLane → attempt_id → settlement, ReviewSubmit, crash recovery
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
const LANE: &str = "lane-verify-c4";
#[cfg(target_os = "linux")]
const REPO_ID: &str = "atlas-app";

#[cfg(target_os = "linux")]
struct Fixture {
    _dir: TestDir,
    daemon: std::sync::Arc<AkortDaemon>,
    config: VerifyConfig,
    repo: PathBuf,
    base: String,
    head: String,
}

#[cfg(target_os = "linux")]
fn sql_rejection(_: rusqlite::Error) -> akort_daemon_kernel::error::Rejection {
    akort_daemon_kernel::error::issue(IssueCode::Unsupported)
}

#[cfg(target_os = "linux")]
async fn fixture(name: &str) -> Fixture {
    let dir = TestDir::new(name);
    let repo = init_repo(dir.path());
    put(
        &repo,
        "legacy.txt",
        "<<<<<<< HEAD\nold\n=======\nnew\n>>>>>>> x\n",
    );
    put(&repo, "a.txt", "one\ntwo\nthree\nfour\nfive\nsix\n");
    let base = commit_all(&repo, "base");
    fs::remove_file(repo.join("a.txt")).expect("rm");
    put(&repo, "b.txt", "one\ntwo\nTHREE\nfour\nfive\nsix\n");
    let head = commit_all(&repo, "head");
    let state_dir = TestDir::new(&format!("{name}-state"));
    let daemon = open_seeded(&state_dir, clock());
    let config = verify_config(state_dir.path());
    daemon
        .plan_add_node(
            ids::MISSION_LIVE,
            REPO_ID,
            v1::PlanNode {
                id: LANE.into(),
                kind: Some(v1::PlanNodeKind::Lane as i32),
                owner: ids::AGENT_EVENTS.into(),
                ..Default::default()
            },
        )
        .await
        .expect("add lane");
    let repo_root = repo.display().to_string();
    daemon
        .host(move |tx| {
            tx.sql
                .execute(
                    "INSERT INTO project_repo_bindings (project_id, repo_root, updated_at) VALUES (?1, ?2, 'now')",
                    rusqlite::params![ids::PROJECT_ATLAS, repo_root],
                )
                .map_err(sql_rejection)?;
            for path in ["a.txt", "b.txt"] {
                tx.put(v1::FileLock {
                    r#ref: Some(tx.make_ref("file_locks", &format!("{REPO_ID}:{path}"), 1)),
                    repo_id: REPO_ID.into(),
                    canonical_path: path.into(),
                    holder_lane_id: LANE.into(),
                    ..Default::default()
                });
            }
            Ok::<_, akort_daemon_kernel::error::Rejection>(())
        })
        .await
        .expect("host")
        .expect("seed");
    // Keep the state dir alive through the fixture's lifetime.
    std::mem::forget(state_dir);
    Fixture {
        _dir: dir,
        daemon,
        config,
        repo,
        base,
        head,
    }
}

#[cfg(target_os = "linux")]
impl Fixture {
    async fn verify(&self, head: &str) -> v1::Receipt {
        self.daemon
            .submit(
                &owner(),
                v1::PlanVerifyLaneRequest {
                    meta: meta(node(LANE), 0),
                    head_sha: head.into(),
                    baseline_ref: Some(v1::Ref {
                        kind: "baselines".into(),
                        id: self.base.clone(),
                        ..Default::default()
                    }),
                },
            )
            .await
            .expect("verify lane")
    }

    async fn attempt(&self) -> String {
        let receipt = self.verify(&self.head).await;
        assert_accepted(&receipt);
        receipt.result.expect("attestation ref").id
    }

    fn attestation(&self) -> akort_daemon_kernel::state::Attestation {
        self.daemon.read(|s| {
            s.internal.nodes[LANE]
                .attestation
                .clone()
                .expect("attestation")
        })
    }

    fn evidence_revision(&self) -> u64 {
        self.daemon
            .read(|s| s.get::<v1::PlanNode>(LANE).expect("node").evidence_revision)
    }

    fn outbox(&self, attempt: &str) -> String {
        let conn = rusqlite::Connection::open_with_flags(
            self.daemon.database_path(),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("ledger");
        conn.query_row(
            "SELECT state FROM outbox WHERE intent_key = ?1",
            [format!("verify:{attempt}")],
            |row| row.get(0),
        )
        .expect("outbox row")
    }

    fn artifacts(&self) -> usize {
        self.daemon.read(|s| s.rows::<v1::Artifact>().len())
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn same_sha_retry_mints_a_new_attempt_id_and_stale_settles_are_rejected() {
    let _serial = serial();
    let f = fixture("retry").await;
    let first = f.attempt().await;
    assert!(uuid::Uuid::parse_str(&first).is_ok());
    let bound = f.attestation();
    assert_eq!(bound.attempt_id, first);
    assert_eq!(bound.head_sha, f.head);
    assert_eq!(bound.baseline_id, f.base);
    assert_eq!(bound.passed, None);
    assert_eq!(f.evidence_revision(), 1);

    let retry = f.attempt().await;
    assert_ne!(retry, first, "a same-SHA retry is a new attempt");
    assert_eq!(
        f.evidence_revision(),
        1,
        "same head, grant and policy keep evidence_revision"
    );
    assert_eq!(f.outbox(&first), "done", "the superseded intent is retired");

    let first_copy = first.clone();
    let stale = f
        .daemon
        .host(move |tx| settle_attempt(tx, LANE, &first_copy, true))
        .await
        .expect("host");
    assert_eq!(stale.expect_err("stale").code(), Some(IssueCode::StaleTurn));
    let empty = f
        .daemon
        .host(|tx| settle_attempt(tx, LANE, "", true))
        .await
        .expect("host");
    assert_eq!(empty.expect_err("empty").code(), Some(IssueCode::StaleTurn));
    assert_eq!(
        f.attestation().passed,
        None,
        "a stale settle writes nothing"
    );

    let outcome = run_one(&f.daemon, &f.config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(
        outcome.attempt_id, retry,
        "only the current attempt is claimed"
    );
    assert!(outcome.passed, "{outcome:?}");
    let settled = f.attestation();
    assert_eq!(settled.passed, Some(true));
    assert_eq!(
        settled.diffstat,
        Some(DiffCounts {
            files: 1,
            added: 1,
            removed: 1
        })
    );
    assert_eq!(settled.artifact_ref.as_deref(), Some(retry.as_str()));
    assert_eq!(f.outbox(&retry), "done");
    assert!(
        run_one(&f.daemon, &f.config, StopAt::Settled)
            .await
            .expect("idle")
            .is_none(),
        "nothing is left to claim"
    );
    let manifest = read_manifest_counts(&f.config, &outcome.manifest.digest).expect("manifest");
    assert_eq!(Some(manifest), settled.diffstat);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn evidence_revision_survives_review_submit_and_bumps_only_on_head_change() {
    let _serial = serial();
    let f = fixture("review").await;
    f.attempt().await;
    let outcome = run_one(&f.daemon, &f.config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert!(outcome.passed, "{outcome:?}");
    let before = f.attestation();
    assert_eq!(before.evidence_revision, 1);
    assert_eq!(f.evidence_revision(), 1);

    let review = f
        .daemon
        .submit(
            &owner(),
            v1::ReviewSubmitRequest {
                meta: meta(node(LANE), node_revision(&f.daemon, LANE)),
                reviewed_sha: f.head.clone(),
                review_slot_id: "slot-verify-c4".into(),
                review_generation: 0,
                review_round: 0,
                verdict: Some(v1::ReviewVerdict {
                    verdict: Some(v1::Verdict::Approve as i32),
                    blocking_findings: vec![],
                    follow_ups: vec![],
                    batch_ref: None,
                }),
            },
        )
        .await
        .expect("review submit");
    assert_accepted(&review);
    assert_eq!(
        f.evidence_revision(),
        1,
        "ReviewSubmit never rewrites evidence_revision"
    );
    assert_eq!(
        f.attestation(),
        before,
        "the settled attestation is untouched by the review"
    );

    let retry = f.attempt().await;
    assert_ne!(retry, before.attempt_id);
    assert_eq!(
        f.evidence_revision(),
        1,
        "a same-SHA retry after review keeps it too"
    );

    fs::write(f.repo.join("b.txt"), "one\ntwo\nTHREE\nfour\nfive\nSIX\n").expect("edit");
    let next_head = commit_all(&f.repo, "next");
    let bumped = f.verify(&next_head).await;
    assert_accepted(&bumped);
    assert_eq!(
        f.evidence_revision(),
        2,
        "a head change bumps evidence_revision"
    );
    assert_eq!(f.attestation().evidence_revision, 2);
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn crash_between_manifest_fsync_and_commit_settles_exactly_once_on_recovery() {
    let _serial = serial();
    let f = fixture("crash").await;
    let attempt_id = f.attempt().await;
    let outcome = run_one(&f.daemon, &f.config, StopAt::ManifestDurable)
        .await
        .expect("run")
        .expect("claimed");
    assert!(outcome.passed, "{outcome:?}");
    assert_eq!(
        f.outbox(&attempt_id),
        "claimed",
        "the crash left the claim open"
    );
    assert_eq!(f.attestation().passed, None, "nothing was committed");
    assert_eq!(f.artifacts(), 0);
    assert!(
        manifest_path(&f.config, &outcome.manifest.digest)
            .expect("path")
            .exists(),
        "the manifest was fsynced before the crash"
    );
    assert!(
        f.config
            .manifest_root
            .as_ref()
            .expect("root")
            .join("attempts")
            .join(format!("{attempt_id}.json"))
            .exists(),
        "the recovery pointer is durable"
    );

    sweep_orphans(&f.daemon, &f.config, f.daemon.now())
        .await
        .expect("sweep");
    let settled = f.attestation();
    assert_eq!(settled.passed, Some(true));
    assert_eq!(settled.diffstat, Some(outcome.manifest.counts));
    assert_eq!(settled.artifact_ref.as_deref(), Some(attempt_id.as_str()));
    assert_eq!(f.outbox(&attempt_id), "done");
    assert_eq!(f.artifacts(), 1);
    let claim_generation = settled.claim_generation;

    sweep_orphans(&f.daemon, &f.config, f.daemon.now())
        .await
        .expect("second sweep");
    sweep_orphans(
        &f.daemon,
        &f.config,
        f.daemon.now() + chrono::TimeDelta::hours(25),
    )
    .await
    .expect("late sweep");
    assert_eq!(f.attestation(), settled, "recovery settles exactly once");
    assert_eq!(f.attestation().claim_generation, claim_generation);
    assert_eq!(f.artifacts(), 1);
    assert!(
        manifest_path(&f.config, &outcome.manifest.digest)
            .expect("path")
            .exists(),
        "a referenced manifest survives the 24 h orphan sweep"
    );
    assert!(
        run_one(&f.daemon, &f.config, StopAt::Settled)
            .await
            .expect("idle")
            .is_none(),
        "no second claim exists"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn crash_recovery_of_a_superseded_attempt_is_discarded_as_stale() {
    let _serial = serial();
    let f = fixture("stale-crash").await;
    let first = f.attempt().await;
    let outcome = run_one(&f.daemon, &f.config, StopAt::ManifestDurable)
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(outcome.attempt_id, first);
    let second = f.attempt().await;
    assert_ne!(first, second);
    assert_eq!(
        f.outbox(&first),
        "claimed",
        "the crashed claim is not retired by the retry"
    );

    sweep_orphans(&f.daemon, &f.config, f.daemon.now())
        .await
        .expect("sweep");
    assert_eq!(f.outbox(&first), "done", "the stale claim is discarded");
    let current = f.attestation();
    assert_eq!(
        current.attempt_id, second,
        "the current attempt is unaffected"
    );
    assert_eq!(current.passed, None);
    assert_eq!(f.artifacts(), 0, "a stale manifest is never attached");
    assert_eq!(f.outbox(&second), "pending");

    let settled = run_one(&f.daemon, &f.config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert_eq!(settled.attempt_id, second);
    assert_eq!(f.attestation().passed, Some(true));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn out_of_scope_rename_path_settles_failed_through_the_daemon() {
    let _serial = serial();
    let f = fixture("scope").await;
    f.daemon
        .host(|tx| {
            let key = format!("{REPO_ID}:a.txt");
            let mut lock = tx.get::<v1::FileLock>(&key).cloned().expect("lock");
            lock.holder_lane_id = "someone-else".into();
            tx.put(lock);
            Ok::<_, akort_daemon_kernel::error::Rejection>(())
        })
        .await
        .expect("host")
        .expect("regrant");
    f.attempt().await;
    let outcome = run_one(&f.daemon, &f.config, StopAt::Settled)
        .await
        .expect("run")
        .expect("claimed");
    assert!(!outcome.passed);
    assert_eq!(outcome.reason.as_deref(), Some("OUT_OF_SCOPE:a.txt"));
    assert_eq!(f.attestation().passed, Some(false));
    assert_eq!(f.attestation().diffstat, Some(DiffCounts::default()));
}

#[cfg(target_os = "linux")]
#[test]
fn every_directory_a_first_attempt_creates_is_fsynced_with_its_parent() {
    let _serial = serial();
    let dir = TestDir::new("fsync-chain");
    let repo = init_repo(dir.path());
    put(&repo, "a.txt", "one\n");
    let base = commit_all(&repo, "base");
    put(&repo, "a.txt", "one\ntwo\n");
    let head = commit_all(&repo, "head");
    let nested = dir.path().join("deep/er/manifests");
    let config = VerifyConfig {
        snapshot_root: Some(dir.path().join("wt")),
        manifest_root: Some(nested.clone()),
        ..VerifyConfig::default()
    };
    let (outcome, synced) = VerifyConfig::dir_syncs_of(|| attempt(&repo, &base, &head, &config));
    assert!(outcome.passed, "{outcome:?}");
    for created in [
        dir.path().join("deep"),
        dir.path().join("deep/er"),
        nested.clone(),
        nested.join("spool"),
        nested.join("attempts"),
        nested.join("sha256"),
    ] {
        let parent = created.parent().expect("parent").to_owned();
        assert!(
            synced.contains(&created) && synced.contains(&parent),
            "{created:?} and its parent must be fsynced: {synced:?}"
        );
    }
}

#[cfg(target_os = "linux")]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

#[cfg(target_os = "linux")]
fn journal_file(f: &Fixture, attempt_id: &str) -> PathBuf {
    f.config
        .manifest_root
        .as_ref()
        .expect("root")
        .join("attempts")
        .join(format!("{attempt_id}.json"))
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_manifest_metadata_error_keeps_the_claim_and_never_reruns() {
    let _serial = serial();
    let f = fixture("stat-error").await;
    let attempt_id = f.attempt().await;
    let outcome = run_one(&f.daemon, &f.config, StopAt::ManifestDurable)
        .await
        .expect("run")
        .expect("claimed");
    let manifest = manifest_path(&f.config, &outcome.manifest.digest).expect("path");
    let shards = manifest.parent().expect("sha256 dir").to_owned();
    set_mode(&shards, 0o000);
    let swept = sweep_orphans(&f.daemon, &f.config, f.daemon.now()).await;
    let (state, journaled) = (
        f.outbox(&attempt_id),
        journal_file(&f, &attempt_id).exists(),
    );
    set_mode(&shards, 0o755);
    swept.expect("sweep");
    assert_eq!(state, "claimed", "an EACCES stat is not absence");
    assert!(journaled, "the recovery journal is kept for the next pass");
    assert_eq!(f.attestation().passed, None);

    sweep_orphans(&f.daemon, &f.config, f.daemon.now())
        .await
        .expect("retry sweep");
    let settled = f.attestation();
    assert_eq!(settled.passed, Some(true));
    assert_eq!(
        settled.claim_generation, 1,
        "settled from the journal, never re-run"
    );
    assert_eq!(f.outbox(&attempt_id), "done");
    assert_eq!(
        read_manifest_counts(&f.config, &outcome.manifest.digest).ok(),
        settled.diffstat
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn the_orphan_gc_keeps_a_manifest_a_claimed_journal_references() {
    let _serial = serial();
    let f = fixture("gc-claimed").await;
    let attempt_id = f.attempt().await;
    let outcome = run_one(&f.daemon, &f.config, StopAt::ManifestDurable)
        .await
        .expect("run")
        .expect("claimed");
    let manifest = manifest_path(&f.config, &outcome.manifest.digest).expect("path");
    set_mode(&manifest, 0o000);
    let swept = sweep_orphans(
        &f.daemon,
        &f.config,
        chrono::Utc::now() + chrono::TimeDelta::hours(48),
    )
    .await;
    let (state, kept) = (f.outbox(&attempt_id), manifest.exists());
    if kept {
        set_mode(&manifest, 0o644);
    }
    swept.expect("sweep");
    assert_eq!(state, "claimed", "an unreadable manifest keeps the claim");
    assert!(kept, "the GC skips a digest a claimed journal still names");

    sweep_orphans(&f.daemon, &f.config, f.daemon.now())
        .await
        .expect("retry sweep");
    assert_eq!(f.attestation().passed, Some(true));
    assert_eq!(f.attestation().claim_generation, 1, "no re-run");
    assert_eq!(f.outbox(&attempt_id), "done");
}
