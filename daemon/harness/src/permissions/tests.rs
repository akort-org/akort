//! One implementer in a running turn on a warm session, asked about through the real broker and a real database.

#[cfg(unix)]
mod attachments;
mod cards;
mod ends;
mod policy;

use std::time::Duration;

use akort_proto::v1::request_answer::Answer;
use akort_proto::v1::{self, AgentState, ApprovalDecision, RuntimeMode};
use akort_providers::permission::{PermissionTicket, ToolEffect};

use super::*;
use crate::daemon::test_support::{self as ts, TempDir};
use crate::session::{HandleState, SessionKey};
use crate::state::{
    ActiveAttempt, AgentMeta, AttemptKey, AttemptKind, AttemptPhase, MissionMeta, agent_state,
};

const AGENT: &str = "worker";
const MISSION: &str = "mission";
const SESSION_GEN: i64 = 1;
/// Far above what a commit takes; only a missed answer reaches it.
const WAIT: Duration = Duration::from_secs(20);

struct Rig {
    _dir: TempDir,
    daemon: Arc<AkortDaemon>,
    hub: PermissionHub,
}

fn attempt(turn_generation: u64) -> TurnAttempt {
    TurnAttempt {
        intent_key: format!("intent-{turn_generation}"),
        turn_id: format!("turn-{turn_generation}"),
        turn_generation,
    }
}

fn ask_key(ask: &str) -> AskKey {
    AskKey {
        agent_id: AGENT.into(),
        session_gen: SESSION_GEN,
        attempt: attempt(1),
        provider_request_ref: format!("\"{ask}\""),
    }
}

fn ask(id: &str, tool: &str, effect: ToolEffect) -> PermissionAsk {
    PermissionAsk {
        key: ask_key(id),
        stream_seq: Some(7),
        tool: tool.into(),
        effect,
        paths: Vec::new(),
        input_json: r#"{"command":"cargo test"}"#.into(),
    }
}

fn bash(id: &str) -> PermissionAsk {
    ask(id, "Bash", ToolEffect::Execute)
}

fn session() -> SessionKey {
    ts::key(AGENT, "claude", "acct-1")
}

fn active(turn_generation: u64, session_gen: i64) -> ActiveAttempt {
    let TurnAttempt {
        intent_key,
        turn_id,
        turn_generation,
    } = attempt(turn_generation);
    let session = session();
    ActiveAttempt {
        intent_key,
        turn_id,
        turn_generation,
        kind: AttemptKind::Send,
        key: AttemptKey {
            harness_key: session.harness_key,
            provider_key: session.provider_key,
            account_key: session.account_key,
        },
        session_gen,
        session_bind_token: "bind".into(),
        pin_generation: 1,
        phase: AttemptPhase::Accepted {
            provider_turn_id: None,
        },
    }
}

impl Rig {
    async fn new(label: &str, role: &'static str, mode: Option<RuntimeMode>) -> Self {
        let dir = TempDir::new(label);
        let daemon = ts::open(&dir, ts::clock());
        let rig = Self {
            hub: PermissionHub::new(daemon.clone()),
            _dir: dir,
            daemon,
        };
        rig.tx(move |tx| {
            let env = tx.env.to_owned();
            tx.internal().missions.insert(
                MISSION.into(),
                MissionMeta {
                    owner_epoch: 1,
                    owner_environment_id: env,
                    ..Default::default()
                },
            );
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                root_id: AGENT.into(),
                title: "Mission".into(),
                pause_phase: Some(v1::PausePhase::Live as i32),
                owner_epoch: 1,
                ..Default::default()
            });
            tx.internal().agents.insert(
                AGENT.into(),
                AgentMeta {
                    mission_id: MISSION.into(),
                    turn_id: attempt(1).turn_id,
                    turn_generation: 1,
                    active_attempt: Some(active(1, SESSION_GEN)),
                    ..Default::default()
                },
            );
            tx.put(v1::Agent {
                r#ref: Some(tx.make_ref("agents", AGENT, 1)),
                thread_id: "thread".into(),
                title: "Worker".into(),
                role_key: role.into(),
                state: Some(AgentState::Running as i32),
                ..Default::default()
            });
            Ok(())
        })
        .await;
        ts::seed(&rig.daemon, ts::handle(&session(), HandleState::Warm)).await;
        rig.set_mode(mode).await;
        rig
    }

    async fn asking(label: &str) -> Self {
        Self::new(label, "implementer", Some(RuntimeMode::ApprovalRequired)).await
    }

    async fn tx<R: Send + 'static>(
        &self,
        body: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        self.daemon.host(body).await.expect("host").expect("tx")
    }

    async fn set_mode(&self, mode: Option<RuntimeMode>) {
        self.tx(move |tx| {
            let mission = tx.internal().missions.get_mut(MISSION).expect("mission");
            mission.runtime_mode = mode.map(|mode| mode as i32);
            Ok(())
        })
        .await;
    }

    async fn set_active(&self, active: Option<ActiveAttempt>) {
        self.tx(move |tx| {
            let agent = tx.internal().agents.get_mut(AGENT).expect("agent");
            agent.active_attempt = active;
            Ok(())
        })
        .await;
    }

    async fn decided(&self, ask: PermissionAsk) -> Verdict {
        match self.hub.record(ask).await {
            Recorded::Decided(verdict) => verdict,
            Recorded::Waiting(_) => panic!("a card was written"),
        }
    }

    async fn waiting(&self, ask: PermissionAsk) -> Box<dyn PermissionTicket> {
        match self.hub.record(ask).await {
            Recorded::Waiting(ticket) => ticket,
            Recorded::Decided(verdict) => panic!("decided without the owner: {verdict:?}"),
        }
    }

    fn cards(&self) -> Vec<v1::OwnerRequest> {
        self.daemon
            .read(|state| state.rows::<v1::OwnerRequest>().values().cloned().collect())
    }

    fn open_cards(&self) -> usize {
        let cards = self.cards();
        cards
            .iter()
            .filter(|card| card.resolution.is_none())
            .count()
    }

    /// Answers the only open card as the owner's app does.
    async fn try_answer(&self, answer: Answer) -> Result<(), Option<v1::IssueCode>> {
        let cards = self.cards();
        let mut open = cards.iter().filter(|card| card.resolution.is_none());
        let request_id = crate::state::ref_id(&open.next().expect("an open card").r#ref);
        assert!(open.next().is_none(), "one card is open");
        self.tx(move |tx| {
            let request = v1::AnswerRequestRequest {
                meta: Some(v1::CommandMeta::default()),
                request_id,
                answer: Some(v1::RequestAnswer {
                    answer: Some(answer),
                }),
            };
            let answered = crate::mission::answer_request(tx, &request);
            Ok(answered.map(drop).map_err(|refused| refused.code()))
        })
        .await
    }

    async fn answer(&self, answer: Answer) {
        self.try_answer(answer).await.expect("answered");
    }

    async fn decide(&self, decision: ApprovalDecision) {
        self.answer(Answer::Approval(decision as i32)).await;
    }

    fn state(&self) -> Option<AgentState> {
        self.daemon
            .read(|state| state.get::<v1::Agent>(AGENT).and_then(agent_state))
    }

    async fn outstanding(&self) -> Vec<OutstandingAsk> {
        self.hub.outstanding(AGENT, SESSION_GEN).await
    }

    async fn queued_sends(&self) -> i64 {
        self.tx(|tx| {
            let sql = "SELECT COUNT(*) FROM outbox WHERE target_id = ?1";
            let count = tx.sql.query_row(sql, [AGENT], |row| row.get(0));
            Ok(count.expect("outbox"))
        })
        .await
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        self.daemon.shutdown();
    }
}

async fn verdict(ticket: Box<dyn PermissionTicket>) -> Verdict {
    let verdict = tokio::time::timeout(WAIT, ticket.verdict()).await;
    verdict.expect("the ticket ended")
}
