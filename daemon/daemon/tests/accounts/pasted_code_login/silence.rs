// SPDX-License-Identifier: AGPL-3.0-only
//! Neither the code nor the link of a sign-in reaches a log, a receipt or the state dir.

use std::io;
use std::sync::{Arc, OnceLock};

use akort_daemon_routing::routing::accounts::{self, LocalLoginOutcome};
use akort_proto::v1::AccountLoginState as S;
use parking_lot::Mutex;

use super::host::{CODE, Host, LIMIT, SIGNS_IN, files_outside_accounts};

#[derive(Clone, Default)]
pub(crate) struct Log(pub(crate) Arc<Mutex<Vec<u8>>>);

impl io::Write for Log {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Everything this process logs from now on, on every thread.
pub(crate) fn log() -> Log {
    static LOG: OnceLock<Log> = OnceLock::new();
    let start = || {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::set_global_default(subscriber).expect("the only log of this binary");
        log
    };
    LOG.get_or_init(start).clone()
}

fn holds(bytes: &[u8], needle: &str) -> bool {
    let needle = needle.as_bytes();
    bytes.windows(needle.len()).any(|window| window == needle)
}

/// Each secret as text, as hex and as the list of numbers that `Debug` makes of bytes.
fn secrets() -> Vec<String> {
    let texts = [
        CODE,
        "AbPastedCode",
        "WrongPasted",
        "BadForm55",
        "LinkStateToken91",
        "OnlyNoise66",
    ];
    let shown = |text: &str| {
        let numbers = format!("{:?}", text.as_bytes());
        let numbers = numbers.trim_matches(['[', ']']).to_owned();
        [text.to_owned(), hex::encode(text), numbers]
    };
    texts.into_iter().flat_map(shown).collect()
}

fn assert_silent(what: &str, bytes: &[u8]) {
    for secret in secrets() {
        assert!(!holds(bytes, &secret), "{what} holds {secret:?}");
    }
}

fn assert_disk_silent(host: &Host, id: &str) {
    let files = files_outside_accounts(&host.state);
    for (path, bytes) in &files {
        assert_silent(&path.display().to_string(), bytes);
    }
    let seen = files.iter().any(|(_, bytes)| holds(bytes, id));
    assert!(seen, "the scan sees the ledger that holds the launch");
}

#[tokio::test]
async fn a_code_and_a_link_leave_no_trace_outside_the_account_home() {
    let log = log();
    let host = Host::new("pasted-silent").await;
    host.cli_runs(SIGNS_IN, "me@x.test", LIMIT);
    let good = LocalLoginOutcome::Succeeded;
    let bad = LocalLoginOutcome::Failed { exit_code: Some(1) };
    for (name, code, expected) in [("Wrong", "4/0WrongPasted", bad), ("Work", CODE, good)] {
        let login = host.start(name).await;
        host.refusal(&akort_proto::new_request_id(), Some(code))
            .await;
        host.reaches(login.id(), S::AwaitingCode).await;
        assert_disk_silent(&host, login.id());
        host.paste(login.id(), code).await;
        let second = host.refusal(login.id(), Some(code)).await;
        assert_silent("a refusal", second.1.as_bytes());
        let (outcome, receipt) = host.ended(&login).await;
        assert_eq!(outcome, expected);
        assert_disk_silent(&host, login.id());
        let late = host.refusal(login.id(), Some(code)).await;
        let status = accounts::local_login_status(host.daemon.state_dir(), &login.session);
        let kept = format!("{late:?} {receipt:?} {status:?}");
        assert_silent("what is kept", kept.as_bytes());
    }
    // Refused for its form, on its way through the server.
    let id = akort_proto::new_request_id();
    let refused = host.refusal(&id, Some("4/BadForm55\nCode")).await;
    assert_eq!(refused.0, tonic::Code::InvalidArgument);
    assert_silent("a refusal", refused.1.as_bytes());
    host.cli_runs(
        "echo OnlyNoise66; echo OnlyNoise66 >&2; exit 1",
        "me@x.test",
        LIMIT,
    );
    let login = host.start("Noise").await;
    let ended = host.ended(&login).await;
    assert_eq!(ended.0, LocalLoginOutcome::Failed { exit_code: Some(1) });
    assert_silent("what is kept", format!("{ended:?}").as_bytes());
    assert_disk_silent(&host, login.id());
    host.daemon.shutdown();
    for (path, bytes) in files_outside_accounts(&host.state) {
        assert_silent(&path.display().to_string(), &bytes);
    }

    let log = log.0.lock();
    for known in [
        "the sign-in waits for a pasted code",
        "TRACE",
        "h2::codec::framed_read",
    ] {
        assert!(holds(&log, known), "the capture sees {known:?}");
    }
    assert_silent("the log", &log);
}
