//! A host shared by an account's agents picks up a new login once none of them has a session on it.

use super::*;
use crate::home_tests::{LiveMockBackend, TestEnv, launch_session, session_key};

const OLD: AccountStamp = AccountStamp {
    generation: 1,
    credential_epoch: 1,
};
const NEW: AccountStamp = AccountStamp {
    generation: 1,
    credential_epoch: 2,
};

/// The loopback mock behind one host per account instead of one per agent.
struct Shared(LiveMockBackend);

impl ServeBackend for Shared {
    fn start<'a>(
        &'a self,
        workdir: &'a Path,
        port: u16,
        password: &'a str,
        env: &'a BTreeMap<String, String>,
    ) -> Io<'a, Result<(), PoolError>> {
        Box::pin(async move {
            let serve = AgentServe {
                agent_id: "shared",
                instance_id: "shared",
                worktree: workdir,
                workdir,
                runtime_home: workdir,
                port,
                password,
                env,
                mcp_endpoint: None,
                checkout_dirs: &[],
            };
            self.0.start_for_agent(&serve).await.map(drop)
        })
    }

    fn identify(&self, pid: u32) -> Option<HostPid> {
        self.0.identify(pid)
    }

    fn is_alive(&self, pid: &HostPid) -> bool {
        self.0.is_alive(pid)
    }

    fn liveness(&self, pid: &HostPid) -> Liveness {
        self.0.liveness(pid)
    }

    fn stop<'a>(&'a self, pid: &'a HostPid) -> Io<'a, Result<(), PoolError>> {
        self.0.stop(pid)
    }
}

#[tokio::test]
async fn a_shared_host_on_an_older_login_is_joined_while_busy_and_replaced_once_idle() {
    let env = TestEnv::new("opencode-older-login");
    env.register_auth("acct", br#"{"openai":{"type":"api","key":"sk"}}"#)
        .await;
    let backend = Arc::new(Shared(LiveMockBackend::new()));
    let app = OpenCodeServe::with_backend(env.cfg(BTreeMap::new()), backend);
    let open = async |agent: &str, account: Option<AccountStamp>| {
        let mut spec = env.spec();
        spec.account = account;
        launch_session(&app, &session_key(agent, "acct"), &spec)
            .await
            .unwrap()
    };

    let a = open("agent-1", Some(OLD)).await;
    let b = open("agent-2", Some(NEW)).await;
    assert_eq!(b.control_channel_uri, a.control_channel_uri, "a is open");
    assert_eq!(app.launched_account(&b), Some(OLD));

    app.terminate(&a).await.unwrap();
    app.terminate(&b).await.unwrap();
    let unstamped = open("agent-1", None).await;
    assert_eq!(unstamped.control_channel_uri, a.control_channel_uri);
    app.terminate(&unstamped).await.unwrap();

    let new = open("agent-1", Some(NEW)).await;
    assert_ne!(new.control_channel_uri, a.control_channel_uri);
    assert_eq!(app.launched_account(&new), Some(NEW));
}
