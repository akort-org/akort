//! Test helpers that need no daemon.

use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, mpsc};
use std::task::Poll;
use std::time::Duration;

use akort_proto::v1::CapabilitySupport;
use chrono::{DateTime, TimeZone, Utc};

use crate::provider_catalog::{
    AdapterFamily, CatalogEntry, EndpointRules, HomeContract, ProviderBadge, ProviderCapabilities,
    ProviderCatalog, ProviderMeta,
};
use crate::session::SessionKey;

/// The environment a default daemon runs as.
pub const ENV_LOCAL: &str = "env-local";

/// An instant on the seeded demo day.
pub fn at(hour: u32, minute: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, 5, hour, minute, 0).unwrap()
}

pub struct TempDir(pub PathBuf);

impl TempDir {
    pub fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!("akort-{label}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Holds tokio's paused clock: tokio jumps to the next timer when its runtime is idle, even while the store's own thread works, but never while a `spawn_blocking` task runs, so this keeps one running.
pub struct StillClock {
    since: tokio::time::Instant,
    _running: mpsc::Sender<()>,
}

impl StillClock {
    /// Real time after which the clock runs again, so that a hanging test fails on its own limits.
    const HANG: Duration = Duration::from_secs(120);

    /// For a current-thread runtime whose time is paused; from now on only `tokio::time::advance` moves it.
    pub fn hold() -> Self {
        let (running, stop) = mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || stop.recv_timeout(Self::HANG));
        Self {
            since: tokio::time::Instant::now(),
            _running: running,
        }
    }

    pub fn passed(&self) -> Duration {
        self.since.elapsed()
    }
}

/// Polls `future` once; false once it has ended.
pub async fn still_pending<F: Future + ?Sized>(mut future: Pin<&mut F>) -> bool {
    std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx).is_pending())).await
}

pub fn key(agent: &str, harness: &str, account: &str) -> SessionKey {
    SessionKey {
        agent_id: agent.into(),
        harness_key: harness.into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
    }
}

/// "quill-1" has every login hook and seals its bearer; "sable-1" has only an endpoint and does not.
pub fn two_made_up_providers() -> Arc<ProviderCatalog> {
    let badge = ProviderBadge {
        letters: "Qu",
        fill: 0x00_10_20,
        edge: 0x30_40_50,
        text: 0xff_ff_ff,
    };
    let quill = CatalogEntry {
        meta: ProviderMeta {
            harness_key: "quill-1",
            account_key: "quill_1",
            label: "Quill",
            account_label: "Quill",
            subscription: Some("Quill subscription"),
            terminal_command: Some("quill"),
            badge,
            family: AdapterFamily::NativeCli,
            turn_support: [CapabilitySupport::Supported; 9],
            turn_notes: &[],
            seals_agent_bearer: true,
            uncopyable_traces: &[],
        },
        capabilities: ProviderCapabilities::from_hooks(true, true, true, false, true),
        home: HomeContract::Env("QUILL_HOME"),
        endpoint: None,
        held: None,
        preferred_models: &[],
    };
    let sable = CatalogEntry {
        meta: ProviderMeta {
            harness_key: "sable-1",
            account_key: "sable_1",
            label: "Sable",
            account_label: "Sable endpoint",
            subscription: None,
            terminal_command: None,
            badge: ProviderBadge {
                letters: "Sa",
                ..badge
            },
            family: AdapterFamily::LocalOpenAiCompatible,
            turn_support: [CapabilitySupport::Unknown; 9],
            turn_notes: &[("cost", "Sable reports no cost.")],
            seals_agent_bearer: false,
            uncopyable_traces: &[],
        },
        capabilities: ProviderCapabilities::from_hooks(false, false, false, true, false),
        home: HomeContract::None,
        endpoint: Some(EndpointRules {
            accepts_stored_key: false,
            custom: true,
            cliproxy: false,
        }),
        held: None,
        preferred_models: &[],
    };
    Arc::new(ProviderCatalog::new(vec![quill, sable]).expect("the made-up keys differ"))
}

/// For a test whose rig isn't on this computer. It fails where rigs are required, as in every gate.
pub fn without_rig(why: impl std::fmt::Display) {
    assert!(
        std::env::var_os("AKORT_REQUIRE_RIGS").is_none(),
        "AKORT_REQUIRE_RIGS: {why}"
    );
    eprintln!("SKIPPED: {why}");
}

#[cfg(test)]
mod tests {
    use super::without_rig;

    const CHILD: &str = "AKORT_MISSING_RIG_CHILD";

    #[test]
    #[ignore = "only started by a_missing_rig_fails_only_where_rigs_are_required"]
    fn missing_rig_child() {
        // A run of all ignored tests starts it too, and there nothing is missing.
        if std::env::var_os(CHILD).is_some() {
            without_rig("missing test rig");
        }
    }

    #[test]
    fn a_missing_rig_fails_only_where_rigs_are_required() {
        let exe = std::env::current_exe().expect("current test binary");
        let run = |require: bool| {
            let mut cmd = std::process::Command::new(&exe);
            cmd.args([
                "--ignored",
                "--exact",
                "--nocapture",
                "test_support::tests::missing_rig_child",
            ]);
            cmd.env(CHILD, "1");
            if require {
                cmd.env("AKORT_REQUIRE_RIGS", "1");
            } else {
                cmd.env_remove("AKORT_REQUIRE_RIGS");
            }
            let out = cmd.output().expect("run missing_rig_child");
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            (out.status.success(), combined)
        };

        let (ok_with, out_with) = run(true);
        assert!(
            !ok_with,
            "expected failure with AKORT_REQUIRE_RIGS:\n{out_with}"
        );
        assert!(
            out_with.contains("AKORT_REQUIRE_RIGS: missing test rig"),
            "missing rig reason in output:\n{out_with}"
        );

        let (ok_without, out_without) = run(false);
        assert!(
            ok_without,
            "expected pass without AKORT_REQUIRE_RIGS:\n{out_without}"
        );
        assert!(
            out_without.contains("SKIPPED: missing test rig"),
            "missing SKIPPED line in output:\n{out_without}"
        );
    }
}
