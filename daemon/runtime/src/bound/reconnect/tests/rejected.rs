//! T64: the public `SetAccountStatus(ACTIVE)` on an account whose login the provider rejected, admission included.

use akort_daemon_kernel::mesh::SecretVault;
use akort_daemon_kernel::mesh::memory_vault::MemoryVault;
use akort_daemon_kernel::outbox::OUTBOX_KIND_SEND;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use super::*;
use crate::routing::accounts::reject_credential;
use crate::state::{AgentHold, AgentMeta, HoldReason, MissionMeta};
use v1::AccountLifecycleStatus::{
    AccountStatusActive as Active, AccountStatusCooldown as Cooldown,
    AccountStatusDisabled as Disabled, AccountStatusDisconnected as Disconnected,
    AccountStatusDraining as Draining,
};

pub const REJECTED: &str = "the provider rejected this login; sign in again";
/// Held for the login of the account, the first in `NeedsYou` and the second `Queued`.
pub const AGENTS: [&str; 2] = ["a1", "a2"];
const ALL: [Status; 5] = [Active, Cooldown, Disconnected, Disabled, Draining];

/// What the proxy answers to `GET /v1/models`.
#[derive(Clone, Copy)]
enum Models {
    /// 200 for the client key, 401 for any other.
    Accepts,
    Status(u16),
    Hangs,
}

/// A CLIProxy whose auth file of the account is on; returns its base URL.
async fn proxy(models: Models) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let base = format!("http://{}", listener.local_addr().expect("address"));
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let Ok(byte) = socket.read_u8().await else {
                        return;
                    };
                    head.push(byte);
                }
                let head = String::from_utf8(head).expect("text");
                let bearer = |key: &str| head.contains(&format!("Bearer {key}\r\n"));
                let files = r#"[{"auth_index":"work","provider":"claude"}]"#;
                let (status, body) = match head.split(' ').nth(1) {
                    Some("/v0/management/auth-files") if bearer("management") => (200, files),
                    Some("/v1/models") => match models {
                        Models::Accepts if bearer("client") => (200, "{}"),
                        Models::Accepts => (401, ""),
                        Models::Status(status) => (status, ""),
                        Models::Hangs => return std::future::pending::<()>().await,
                    },
                    _ => (404, ""),
                };
                let length = body.len();
                let answer = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
                );
                let _ = socket.write_all(answer.as_bytes()).await;
            });
        }
    });
    base
}

/// Puts the account in `status` with its current login rejected, and holds both agents for it.
fn mark(tx: &mut Tx, status: Status) {
    let mut account = tx.get::<v1::Account>(ID).cloned().expect("account");
    account.status = Some(status as i32);
    account.health = Some(v1::AccountHealth::Healthy as i32);
    account.sign_in_required = Some("rejected".into());
    tx.put(account);
    assert!(reject_credential(tx.sql, ID, None).expect("mark the source"));
    tx.internal()
        .missions
        .insert("m1".into(), MissionMeta::default());
    tx.put(v1::Mission {
        r#ref: Some(tx.make_ref("missions", "m1", 1)),
        root_id: AGENTS[0].into(),
        pause_phase: Some(v1::PausePhase::Live as i32),
        ..Default::default()
    });
    let states = [v1::AgentState::NeedsYou, v1::AgentState::Queued];
    for (agent, state) in AGENTS.into_iter().zip(states) {
        tx.put(v1::Agent {
            r#ref: Some(tx.make_ref("agents", agent, 1)),
            thread_id: format!("thread-{agent}"),
            role_key: "implementer".into(),
            state: Some(state as i32),
            ..Default::default()
        });
        let reason = HoldReason::Credential { account: ID.into() };
        let meta = AgentMeta {
            mission_id: "m1".into(),
            turn_id: format!("turn-{agent}"),
            turn_settled: true,
            hold: Some(AgentHold {
                reason,
                since_ms: 0,
            }),
            ..Default::default()
        };
        tx.internal().agents.insert(agent.into(), meta);
    }
}

impl Rig {
    pub async fn mark(&self, status: Status) {
        let marked = self.host(move |tx| {
            mark(tx, status);
            Ok(())
        });
        marked.await.expect("mark the account");
    }

    /// A marked account behind a proxy that answers `models`, with both of its keys stored.
    async fn proxied_marked(models: Models, status: Status) -> Self {
        let vault = Arc::new(MemoryVault::new());
        for (name, key) in [("api-key", "management"), ("client-key/a", "client")] {
            let name = format!("akort/account/claude/{ID}/{name}");
            vault.put(&name, key.as_bytes()).await.expect("store a key");
        }
        let credentials = CredentialConfig {
            vault: Some(vault),
            ..Default::default()
        };
        let rig = Self::keeping(FakeAccountPort::new(Err("no CLI here".into())), credentials);
        let base = proxy(models).await;
        let added = rig.host(move |tx| {
            let management = format!("vault:akort/account/claude/{ID}/api-key");
            let client = format!("vault:akort/account/claude/{ID}/client-key/a");
            tx.sql
                .execute(
                    "INSERT INTO account_sources (account_id, provider, provider_account_id,
                       source_kind, priority, enabled, refresh_owner, base_url, secret_ref,
                       client_secret_ref, generation, created_at_ms, updated_at_ms)
                     VALUES (?1, 'claude', 'up', 'cliproxy', 0, 1, 'cliproxy', ?2, ?3, ?4, 1, 0, 0)",
                    params![ID, base, management, client],
                )
                .expect("insert the source");
            let row = get(tx.sql, ID).expect("read").expect("a source");
            sync_routable_account_in_tx(tx, &row);
            mark(tx, status);
            Ok(())
        });
        added.await.expect("add the account");
        rig
    }

    async fn sends(&self) -> [i64; 2] {
        let counted = self.host(|tx| {
            let sql = "SELECT COUNT(*) FROM outbox WHERE target_id = ?1 AND kind = ?2";
            Ok(AGENTS.map(|agent| {
                tx.sql
                    .query_row(sql, params![agent, OUTBOX_KIND_SEND], |row| row.get(0))
                    .expect("outbox")
            }))
        });
        counted.await.expect("count")
    }

    fn holds(&self) -> [bool; 2] {
        self.daemon
            .read(|state| AGENTS.map(|agent| state.internal.agents[agent].hold.is_some()))
    }

    pub async fn assert_marked(&self, case: &str) {
        let login = self.host(|tx| Ok(credential_state(tx.sql, ID).expect("read")));
        let login = login.await.expect("read").expect("a source");
        assert!(login.is_rejected(), "{case}");
        assert!(self.row().0.sign_in_required.is_some(), "{case}");
        assert_eq!(self.holds(), [true; 2], "{case}");
        assert_eq!(self.sends().await, [0; 2], "{case}");
    }

    /// The mark is gone, and each held agent got exactly one Send.
    pub async fn assert_restored(&self, epoch: u64, case: &str) {
        let login = self.host(|tx| Ok(credential_state(tx.sql, ID).expect("read")));
        let login = login.await.expect("read").expect("a source");
        assert!(!login.is_rejected(), "{case}");
        assert_eq!(login.epoch, epoch, "{case}");
        assert_eq!(self.row().0.sign_in_required, None, "{case}");
        assert_eq!(self.holds(), [false; 2], "{case}");
        assert_eq!(self.sends().await, [1; 2], "{case}");
    }

    async fn assert_turns_on(&self, case: &str) {
        let receipt = self.reconnect().await;
        assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed, "{receipt:?}");
        assert_eq!(self.row().0.status(), Active, "{case}");
    }
}

#[tokio::test]
async fn t64_a_proxy_that_accepts_the_client_key_clears_the_mark_and_wakes_each_agent_once() {
    for status in ALL {
        let rig = Rig::proxied_marked(Models::Accepts, status).await;
        let receipt = rig.reconnect().await;
        assert_eq!(receipt.phase(), v1::ReceiptPhase::Completed, "{receipt:?}");
        let after = match status {
            Cooldown => Cooldown,
            _ => Active,
        };
        assert_eq!(rig.row().0.status(), after, "{status:?}");
        rig.assert_restored(1, &format!("{status:?}")).await;
    }
}

#[tokio::test]
async fn t64_a_refused_or_unclear_client_key_keeps_the_mark_and_the_holds() {
    for (answer, code, reason) in [
        (401, IssueCode::GateBlocked, Some(REJECTED)),
        (403, IssueCode::GateBlocked, Some(REJECTED)),
        (500, IssueCode::Unsupported, None),
    ] {
        for status in ALL {
            let case = format!("{answer} {status:?}");
            let rig = Rig::proxied_marked(Models::Status(answer), status).await;
            match status {
                Disabled | Draining => rig.assert_turns_on(&case).await,
                _ => rig.assert_refused(code, reason).await,
            }
            rig.assert_marked(&case).await;
        }
    }
}

#[tokio::test]
async fn t64_a_proxy_that_never_answers_keeps_the_mark() {
    let rig = Rig::proxied_marked(Models::Hangs, Active).await;
    let limit = CHECK_LIMIT + LIMIT;
    let refused = rig.assert_refused(IssueCode::Unsupported, None);
    tokio::time::timeout(limit, refused).await.expect("bounded");
    rig.assert_marked("no answer").await;
}

#[tokio::test]
async fn t64_a_generation_or_epoch_that_moves_after_the_check_is_a_conflict() {
    for moved in [
        "UPDATE account_sources SET generation = generation + 1",
        "UPDATE account_sources SET credential_epoch = 2, rejected_epoch = 2",
    ] {
        for status in ALL {
            let case = format!("{status:?} {moved}");
            let rig = Rig::proxied_marked(Models::Accepts, status).await;
            let (request, owner) = (rig.request(), Actor::owner());
            let admission = request.admit(&rig.daemon, &owner);
            let admission = admission.expect("a marked account is admitted").await;
            let changed = rig.host(move |tx| {
                assert_eq!(tx.sql.execute(moved, []).expect("move"), 1);
                Ok(())
            });
            changed.await.expect("move the source on");
            let refused = decide(&rig, request, Some(admission)).await.unwrap_err();
            assert_eq!(refused.code(), Some(IssueCode::RevisionConflict), "{case}");
            assert_eq!(rig.row().0.status(), status, "{case}");
            rig.assert_marked(&case).await;
        }
    }
}

#[tokio::test]
async fn t64_a_local_account_is_told_to_sign_in_although_its_login_is_still_there() {
    for status in ALL {
        let case = format!("{status:?}");
        let rig = Rig::new();
        rig.add("claude", ID, SourceBinding::OwnHome).await;
        rig.sign_in(ID, "key=me");
        rig.mark(status).await;
        match status {
            Disabled | Draining => rig.assert_turns_on(&case).await,
            _ => {
                rig.assert_refused(IssueCode::GateBlocked, Some(REJECTED))
                    .await
            }
        }
        rig.assert_marked(&case).await;
    }
}
