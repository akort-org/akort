//! What a launch is told once the keeper is gone: a crash and a shutdown are different answers.

use std::io;

use super::*;

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[tokio::test(start_paused = true)]
async fn a_crashed_keeper_asks_for_a_restart_and_is_logged_once() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let _logging = tracing::subscriber::set_default(subscriber);
    let rig = Rig::started(&[]).await;
    *rig.host.projects_panic.lock() = true;
    for _ in 0..3 {
        let refused = rig.permit("p-1").await.unwrap_err().to_string();
        assert!(
            refused.contains("Memory limits stopped working") && refused.contains("Restart Akort"),
            "{refused}"
        );
    }
    let log = String::from_utf8(log.0.lock().clone()).unwrap();
    assert_eq!(log.matches("resource_keeper_stopped").count(), 1, "{log}");
}

#[test]
fn a_keeper_that_ended_with_its_runtime_says_that_akort_is_shutting_down() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let daemon = runtime();
    let rig = daemon.block_on(Rig::started(&[]));
    drop(daemon);
    let refused = runtime().block_on(rig.permit("p-1")).unwrap_err();
    assert!(refused.to_string().contains("shutting down"), "{refused}");
}

#[tokio::test(start_paused = true)]
async fn after_a_crash_every_limit_is_failed_with_the_values_read_back() {
    let rig = Rig::started(&[("p", 26)]).await;
    rig.launch("q-1").await;
    rig.quiet().await;
    assert_eq!(rig.state("p").limit, LimitState::Applied);
    assert_eq!(rig.state("q").limit, LimitState::None);

    *rig.host.projects_panic.lock() = true;
    rig.permit("p-1").await.unwrap_err();
    rig.wish(&[("p", 20), ("r", 4)]);
    let failed = |max_bytes| ProjectState {
        limit: LimitState::Failed,
        detail: "Memory limits stopped working. Restart Akort to continue.".to_owned(),
        max_bytes,
        high_bytes: None,
    };
    let told = |states: [(&str, Option<u64>); 2]| {
        BTreeMap::from(states.map(|(project, max)| (project.to_owned(), failed(max))))
    };
    let expected = told([("p", Some(26 * GIB)), ("r", None)]);
    assert_eq!(rig.resources.project_states(), expected);

    // A removed limit is still enforced, so it is still told.
    rig.wish(&[("r", 4)]);
    assert_eq!(rig.resources.project_states(), expected);
}
