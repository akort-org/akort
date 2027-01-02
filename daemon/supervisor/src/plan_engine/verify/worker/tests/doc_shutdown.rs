//! A shutdown while git hangs on the diffs behind a check's docs: nothing settles, and the next start does.

use super::doc_staleness::{add_doc, doc_row, hang_git, let_go, stale_since, writer_once_read};
use super::*;
use crate::test_support::StillClock;

/// A check of a lane with a doc to diff, on a daemon whose clock stands still.
struct Check {
    clock: StillClock,
    root: TempDir,
    repo: PathBuf,
    base: String,
    daemon: Arc<AkortDaemon>,
    config: VerifyConfig,
    attempt: String,
    git_config: Vec<u8>,
}

impl Check {
    async fn new(label: &str) -> Self {
        let clock = StillClock::hold();
        let root = TempDir::new(label);
        let (repo, base, head) = rename_repo(&root.0);
        let daemon = verify_daemon(&root.0, &repo, None).await;
        add_doc(&daemon, "owned", &base).await;
        // A conflict path without a grant decides the attempt without git, so the diff for the docs is the first to hang.
        store_baseline(&daemon, &base, &["logo.png"]).await;
        let attempt = verify(&daemon, &base, &head).await;
        Self {
            clock,
            config: config(&root.0),
            git_config: fs::read(repo.join(".git/config")).expect("read config"),
            root,
            repo,
            base,
            daemon,
            attempt,
        }
    }

    /// Asserts that the shutdown took no time, ended git and kept the claim, and that a new daemon's recovery settles it.
    async fn settles_at_the_next_start(self, fifo: &Path, writer: fs::File) {
        let passed = self.clock.passed();
        assert_eq!(passed, Duration::ZERO, "no limit had to pass");
        assert_eq!(outbox_state(&self.daemon, &self.attempt).await, "claimed");
        assert_eq!(attestation(&self.daemon).passed, None);
        let journal = journal_path(&self.config, &self.attempt).expect("journal");
        assert!(journal.exists(), "the kept claim keeps its journal");
        drop(self.clock);
        tokio::time::resume();
        let_go(&writer).await;
        self.daemon.shutdown();

        fs::remove_file(fifo).expect("remove fifo");
        fs::write(fifo, self.git_config).expect("restore config");
        let state = DaemonConfig::new(self.root.0.join("state"));
        let daemon = crate::daemon::test_support::template::open(state).expect("reopen");
        sweep_orphans(&daemon, &self.config, daemon.now())
            .await
            .expect("recovery");
        let settled = attestation(&daemon);
        assert_eq!(
            (settled.passed, settled.claim_generation),
            (Some(false), 1),
            "recovery settles the original claim without a rerun"
        );
        assert_eq!(outbox_state(&daemon, &self.attempt).await, "done");
        assert!(!journal.exists());
        assert_eq!(doc_row(&daemon, "owned").await, stale_since(&self.base));
        daemon.shutdown();
    }
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_ends_a_hanging_diff_and_recovery_settles_the_claim() {
    let check = Check::new("docs-shutdown").await;
    let fifo = hang_git(&check.repo);
    let worker = spawn_verify_worker(check.daemon.clone(), check.config.clone());
    let writer = within(writer_once_read(&fifo)).await;
    check.daemon.signal_shutdown();
    within(worker).await.expect("the worker ends cleanly");
    check.settles_at_the_next_start(&fifo, writer).await;
}

#[tokio::test(start_paused = true)]
async fn a_shutdown_ends_a_recovery_with_a_hanging_diff_and_the_next_one_settles_the_claim() {
    let check = Check::new("docs-recovery-shutdown").await;
    let stranded = run_one(&check.daemon, &check.config, StopAt::ManifestDurable).await;
    stranded.expect("run").expect("claimed");
    let fifo = hang_git(&check.repo);
    let sweep = || sweep_orphans(&check.daemon, &check.config, check.daemon.now());
    let stopping = async {
        let writer = writer_once_read(&fifo).await;
        check.daemon.signal_shutdown();
        writer
    };
    let both = async { tokio::join!(sweep(), stopping) };
    let (stopped, writer) = within(both).await;
    assert_eq!(
        stopped.expect_err("stopped").code(),
        tonic::Code::Unavailable
    );
    // A tick that starts only now must not take over what the stopping worker left.
    let late = within(sweep()).await;
    assert_eq!(late.expect_err("stopped").code(), tonic::Code::Unavailable);
    check.settles_at_the_next_start(&fifo, writer).await;
}
