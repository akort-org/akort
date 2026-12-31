use std::sync::Mutex;

use akort_daemon_workspace::artifacts::write_artifact_blob;
use tracing_subscriber::layer::{Context, SubscriberExt};

use super::*;
use crate::daemon::test_support::TempDir;

/// The `code` of every warning.
#[derive(Clone, Default)]
struct Codes(Arc<Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Codes {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        event.record(&mut CodeField(&self.0));
    }
}

struct CodeField<'a>(&'a Mutex<Vec<String>>);

impl tracing::field::Visit for CodeField<'_> {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        if field.name() == "code" {
            self.0.lock().expect("codes").push(value.to_owned());
        }
    }

    fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
}

fn open_logged(dir: &TempDir) -> (Arc<AkortDaemon>, Vec<String>) {
    let codes = Codes::default();
    let subscriber = tracing_subscriber::registry().with(codes.clone());
    let _default = tracing::subscriber::set_default(subscriber);
    // While only one dispatcher exists, a parallel test's thread without it would mute these callsites for all.
    let _second = tracing::Dispatch::new(tracing_subscriber::registry());
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir.0)).expect("the daemon starts");
    let codes = codes.0.lock().expect("codes").clone();
    (daemon, codes)
}

#[tokio::test]
async fn a_start_keeps_the_claimed_blobs_a_row_names_and_deletes_the_others() {
    let dir = TempDir::new("claims-at-start");
    let (daemon, _) = open_logged(&dir);
    let attached = write_artifact_blob(&dir.0, b"attached").expect("blob");
    let lost = write_artifact_blob(&dir.0, b"lost").expect("blob");
    let digest = format!("sha256:{attached}");
    daemon
        .host(move |tx| {
            tx.put(v1::Artifact {
                r#ref: Some(tx.make_ref("artifacts", "design@1", 1)),
                digest,
                ..Default::default()
            });
            Ok(())
        })
        .await
        .expect("host")
        .expect("accepted");
    daemon.shutdown();
    drop(daemon);
    let store = dir.0.join("artifacts").join("sha256");
    for digest in [&attached, &lost] {
        std::fs::write(store.join(format!(".claim-00-{digest}")), b"").expect("claim");
    }

    let (daemon, codes) = open_logged(&dir);
    assert!(
        codes.iter().any(|code| code == "design_blob_reclaimed"),
        "{codes:?}"
    );
    let left: Vec<_> = std::fs::read_dir(&store)
        .expect("store")
        .map(|entry| entry.expect("entry").file_name())
        .collect();
    assert_eq!(left, [attached.as_str()]);
    daemon.shutdown();
}

#[test]
fn a_start_goes_on_when_the_claims_cannot_be_read() {
    let dir = TempDir::new("claims-unreadable");
    std::fs::write(dir.0.join("artifacts"), b"not a folder").expect("plant");
    let (daemon, codes) = open_logged(&dir);
    assert!(
        codes.iter().any(|code| code == "artifact_claims_unsettled"),
        "{codes:?}"
    );
    daemon.shutdown();
}
