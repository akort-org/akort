use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use akort_daemon_kernel::Io;
use akort_daemon_routing::routing::cliproxy::{AuthFile, CliProxyError, ProxyReader};
use akort_daemon_runtime::daemon::{AkortDaemon, DaemonConfig};
use parking_lot::Mutex;
use rusqlite::params;

use super::{RefreshCursor, refresh_cliproxy_round};

struct RecordingReader {
    calls: Mutex<Vec<String>>,
    always_fail: HashSet<String>,
}

impl RecordingReader {
    fn new(always_fail: impl IntoIterator<Item = String>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            always_fail: always_fail.into_iter().collect(),
        }
    }

    fn take_calls(&self) -> Vec<String> {
        std::mem::take(&mut *self.calls.lock())
    }
}

impl ProxyReader for RecordingReader {
    fn auth_files<'a>(
        &'a self,
        base_url: &'a str,
        _secret_ref: &'a str,
    ) -> Io<'a, Result<Vec<AuthFile>, CliProxyError>> {
        Box::pin(async move {
            self.calls.lock().push(base_url.to_owned());
            if self.always_fail.contains(base_url) {
                Err(CliProxyError::Transport)
            } else {
                Ok(Vec::new())
            }
        })
    }
}

fn proxy_url(index: usize) -> String {
    format!("https://proxy-{index:02}.example.test")
}

#[tokio::test]
async fn t67_twenty_proxies_are_all_read_within_three_rounds_even_when_first_ones_fail() {
    let id = uuid::Uuid::now_v7().simple().to_string();
    let dir = std::env::temp_dir().join(format!("akort-cliproxy-refresh-{id}"));
    std::fs::create_dir_all(&dir).unwrap();
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir)).expect("open daemon");

    daemon
        .host(move |tx| {
            for i in 0..20usize {
                let account_id = format!("p{i:02}");
                let url = proxy_url(i);
                let secret = format!("vault:akort/account/claude/{account_id}/api-key");
                tx.sql
                    .execute(
                        "INSERT INTO account_sources (account_id, provider, provider_account_id, source_kind,
                           priority, enabled, refresh_owner, base_url, secret_ref, generation, created_at_ms, updated_at_ms)
                         VALUES (?1, 'claude', ?1, 'cliproxy', ?2, 1, 'cliproxy', ?3, ?4, 1, 1, 1)",
                        params![account_id, i as i64, url, secret],
                    )
                    .expect("insert proxy row");
            }
            Ok(())
        })
        .await
        .expect("host")
        .expect("commit");

    let failing = (0..4).map(proxy_url);
    let reader = Arc::new(RecordingReader::new(failing));
    let mut cursor = RefreshCursor::default();
    let mut seen = HashSet::new();
    let mut round_batches = Vec::new();

    for _ in 0..3 {
        let applied = tokio::time::timeout(
            Duration::from_secs(10),
            refresh_cliproxy_round(&daemon, Some(reader.clone()), &mut cursor),
        )
        .await
        .expect("refresh round bounded")
        .expect("refresh round succeeds");
        let calls = reader.take_calls();
        assert_eq!(calls.len(), 8);
        seen.extend(calls.iter().cloned());
        round_batches.push((calls, applied));
    }

    assert_eq!(seen.len(), 20, "every proxy must be read within 3 rounds");
    assert_eq!(
        round_batches[0].0,
        (0..8).map(proxy_url).collect::<Vec<_>>()
    );
    assert_eq!(round_batches[0].1, 4, "first 4 failed, next 4 succeeded");
    assert_eq!(
        round_batches[1].0,
        (8..16).map(proxy_url).collect::<Vec<_>>()
    );
    assert_eq!(round_batches[1].1, 8);
    let expected_round_3: Vec<String> = (16..20).chain(0..4).map(proxy_url).collect();
    assert_eq!(round_batches[2].0, expected_round_3);
    assert_eq!(
        round_batches[2].1, 4,
        "wrapped first 4 keep failing in place"
    );

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn t67_first_failure_warns_once_until_target_recovers() {
    let mut cursor = RefreshCursor::default();
    let url = "https://proxy-00.example.test";
    let secret = "vault:akort/account/claude/p00/api-key";

    assert!(cursor.record_outcome(url, secret, false));
    assert!(!cursor.record_outcome(url, secret, false));
    assert!(!cursor.record_outcome(url, secret, true));
    assert!(cursor.record_outcome(url, secret, false));
}
