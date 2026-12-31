//! A small mission on a real store. Every step commits, then the lifecycle invariants and the mission counts are checked.

use std::sync::Arc;

use akort_daemon_kernel::clock::SystemClock;
use akort_daemon_kernel::storage::{OpenOptions, Store};
use akort_daemon_kernel::test_support::TempDir;
use akort_proto::v1;
use akort_proto::v1::AgentState;
use rusqlite::OptionalExtension;
use tokio::sync::Notify;

use crate::error::Rejection;
use crate::mission::completion::{self, Cause, DeliveryEnd};
use crate::mission::turn_state::start_turn;
use crate::mission::{
    AgentOutboxPayload, OUTBOX_KIND_SEND, citations, control, encode_intent, queue_invariant,
    refresh_mission, set_agent_state, waves,
};
use crate::state::{AgentMeta, MissionMeta, TerminalResult, TurnEnd, WaveMeta, agent_state};
use crate::storage::Tx;

pub const MISSION: &str = "mission";
pub const ROOT: &str = "root";
pub const LEAD: &str = "lead";
pub const A: &str = "a";
pub const B: &str = "b";
pub const C: &str = "c";

pub struct Rig {
    store: Store,
    _dir: TempDir,
}

impl Rig {
    /// `root` over `lead`, both idle and without a finished turn.
    pub async fn open(name: &str) -> Self {
        let dir = TempDir::new(name);
        let options = OpenOptions {
            state_dir: &dir.0,
            environment_id: Some("env"),
            clock: Arc::new(SystemClock),
            outbox_notify: Arc::new(Notify::new()),
            mesh: Default::default(),
        };
        let store = Store::open(options, |_| Ok(())).expect("open store");
        let rig = Self { store, _dir: dir };
        rig.step(|tx| {
            let owner_environment_id = tx.env.to_owned();
            let meta = MissionMeta {
                owner_epoch: 1,
                owner_environment_id,
                ..Default::default()
            };
            tx.internal().missions.insert(MISSION.to_owned(), meta);
            tx.put(v1::Mission {
                r#ref: Some(tx.make_ref("missions", MISSION, 1)),
                root_id: ROOT.to_owned(),
                pause_phase: Some(v1::PausePhase::Live as i32),
                owner_epoch: 1,
                ..Default::default()
            });
            put_agent(tx, ROOT, None, "coordinator");
            put_agent(tx, LEAD, Some(ROOT), "lead");
            refresh_mission(tx, MISSION);
            Ok(())
        })
        .await;
        rig
    }

    /// Commits `work` unless it is refused, then checks what was committed.
    pub async fn attempt<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> Result<R, Rejection> {
        let ran = self.store.run(|writer| writer.internal(work)).await;
        let done = ran.expect("run").expect("storage");
        let checked = self.store.run(|writer| {
            writer.internal(|tx| {
                let faults = queue_invariant::lifecycle_faults(tx);
                assert!(faults.is_empty(), "{faults:#?}");
                let mission = tx.get::<v1::Mission>(MISSION).expect("mission");
                assert_eq!(mission.counts, Some(tx.state().agent_counts(MISSION)));
                Ok(())
            })
        });
        let checked = checked.await.expect("run").expect("storage");
        checked.expect("checked");
        done
    }

    pub async fn step<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Tx) -> Result<R, Rejection> + Send + 'static,
    ) -> R {
        self.attempt(work).await.expect("accepted")
    }

    pub async fn state(&self, agent_id: &'static str) -> AgentState {
        self.step(move |tx| Ok(state_of(tx, agent_id))).await
    }

    /// The waiting notices, each with its key.
    pub async fn inbox(&self, agent_id: &'static str) -> Vec<(String, String)> {
        self.step(move |tx| {
            let wakes = tx.internal_ref().agents[agent_id].system_inbox.iter();
            Ok(wakes.map(|w| (w.key.clone(), w.text.clone())).collect())
        })
        .await
    }

    pub async fn keys(&self, agent_id: &'static str) -> Vec<String> {
        let inbox = self.inbox(agent_id).await;
        inbox.into_iter().map(|(key, _)| key).collect()
    }

    /// Children of the lead, all in `wave` when it is given.
    pub async fn children(&self, ids: &'static [&'static str], wave: Option<&'static str>) {
        self.step(move |tx| {
            for id in ids {
                put_agent(tx, id, Some(LEAD), "implementer");
                let mut agent = tx.get::<v1::Agent>(id).cloned().expect("agent");
                agent.wave_id = wave.map(str::to_owned);
                tx.put(agent);
            }
            refresh_mission(tx, MISSION);
            Ok(())
        })
        .await;
    }

    pub async fn start(&self, agent_id: &'static str) {
        self.step(move |tx| begin(tx, agent_id)).await;
    }

    /// Runs one whole turn that says `text` and completes.
    pub async fn turn(&self, agent_id: &'static str, text: &'static str) {
        self.start(agent_id).await;
        self.end(agent_id, text).await;
    }

    pub async fn end(&self, agent_id: &'static str, text: &'static str) {
        self.step(move |tx| {
            say(tx, agent_id, text);
            end_turn(tx, agent_id, None)
        })
        .await;
    }

    pub async fn end_failed(&self, agent_id: &'static str, reason: &'static str) {
        self.step(move |tx| end_turn(tx, agent_id, Some(reason)))
            .await;
    }

    pub async fn deliver(&self, agent_id: &'static str) -> Option<String> {
        self.step(move |tx| deliver(tx, agent_id)).await
    }

    pub fn close(self) {
        self.store.shutdown();
    }
}

pub fn put_agent(tx: &mut Tx, id: &str, parent: Option<&str>, role: &str) {
    let meta = AgentMeta {
        mission_id: MISSION.to_owned(),
        turn_settled: true,
        ..Default::default()
    };
    tx.internal().agents.insert(id.to_owned(), meta);
    tx.put(v1::Agent {
        r#ref: Some(tx.make_ref("agents", id, 1)),
        parent_id: parent.map(str::to_owned),
        thread_id: format!("thread-{id}"),
        title: format!("Title {id}"),
        role_key: role.to_owned(),
        state: Some(AgentState::Waiting as i32),
        ..Default::default()
    });
}

pub fn put_wave(tx: &mut Tx, id: &str, members: u64, sealed: bool, policy: v1::WaveFailurePolicy) {
    tx.put(v1::Wave {
        r#ref: Some(tx.make_ref("waves", id, 1)),
        parent_id: LEAD.to_owned(),
        generation: 1,
        rule: Some(v1::WaveRule::All as i32),
        required_count: if sealed { members } else { 0 },
        sealed,
        failure_policy: Some(policy as i32),
        ..Default::default()
    });
    let meta = WaveMeta {
        armed: sealed,
        member_count: members,
        ..Default::default()
    };
    tx.internal().wave_meta.insert(id.to_owned(), meta);
}

pub fn state_of(tx: &Tx, agent_id: &str) -> AgentState {
    let agent = tx.get::<v1::Agent>(agent_id).expect("agent");
    agent_state(agent).expect("state")
}

pub fn open_results(tx: &Tx, agent_id: &str) -> Vec<TerminalResult> {
    tx.internal_ref().agents[agent_id].open_results.clone()
}

pub fn begin(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let turn = tx.internal_ref().agents[agent_id].turn_generation + 1;
    start_turn(tx, agent_id, format!("turn-{agent_id}-{turn}"))
}

/// One text row of the agent's current turn.
pub fn say(tx: &mut Tx, agent_id: &str, text: &str) {
    let id = tx.next_id("row");
    let thread_id = format!("thread-{agent_id}");
    let ordinal = citations::next_ordinal(tx, &thread_id).expect("ordinal");
    let turn_id = tx.internal_ref().agents[agent_id].turn_id.clone();
    tx.put(v1::TranscriptItem {
        r#ref: Some(tx.make_ref("transcript", &id, 1)),
        thread_id,
        turn_id,
        ordinal,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            author_id: agent_id.to_owned(),
            text: text.to_owned(),
            author_role: Some(v1::TranscriptSpeakerRole::TranscriptSpeakerAgent as i32),
            ..Default::default()
        })),
        ..Default::default()
    });
}

/// The turn boundary without a pin: settle, continue, return to `Waiting`, then the completion hook.
pub fn end_turn(tx: &mut Tx, agent_id: &str, failed: Option<&str>) -> Result<(), Rejection> {
    let meta = tx.internal().agents.get_mut(agent_id).expect("meta");
    meta.turn_settled = true;
    let end = TurnEnd {
        turn_id: meta.turn_id.clone(),
        turn_generation: meta.turn_generation,
        completed: failed.is_none(),
        reason: failed.map(str::to_owned),
    };
    control::on_turn_end(tx, agent_id)?;
    waves::on_turn_settled(tx, agent_id)?;
    if state_of(tx, agent_id) == AgentState::Running {
        set_agent_state(tx, agent_id, AgentState::Waiting)?;
        refresh_mission(tx, MISSION);
    }
    completion::on_attempt_settled(tx, agent_id, end)
}

/// A message from a person: reopens the agent and leaves its Send in the outbox.
pub fn message(tx: &mut Tx, agent_id: &str) -> Result<bool, Rejection> {
    let reopened = completion::reopen(tx, agent_id, Cause::Message)?;
    let command_id = tx.next_id("send");
    let turn_generation = tx.internal_ref().agents[agent_id].turn_generation + 1;
    let payload = AgentOutboxPayload::Send {
        agent_id: agent_id.to_owned(),
        thread_id: format!("thread-{agent_id}"),
        turn_id: format!("turn-{command_id}"),
        turn_generation,
        payload_text: "message".to_owned(),
        attachments: Vec::new(),
        command_id: command_id.clone(),
        actor: String::new(),
        device_id: String::new(),
        target_bytes: Vec::new(),
        result_ref_bytes: Vec::new(),
        revision: turn_generation,
    };
    let bytes = encode_intent(tx, agent_id, &payload)?;
    let key = format!("send:{command_id}");
    tx.enqueue(key, OUTBOX_KIND_SEND, ("agents", agent_id), bytes);
    Ok(reopened)
}

/// The text of the agent's oldest pending Send as a claim would carry it; the row is done afterwards.
fn take_send(tx: &mut Tx, agent_id: &str) -> Result<Option<(String, Option<String>)>, Rejection> {
    let key: Option<String> = tx
        .sql
        .query_row(
            "SELECT intent_key FROM outbox WHERE kind = ?1 AND target_id = ?2 AND state = 'pending'
             ORDER BY created_cursor, intent_key LIMIT 1",
            [OUTBOX_KIND_SEND, agent_id],
            |row| row.get(0),
        )
        .optional()
        .expect("outbox");
    let Some(key) = key else {
        return Ok(None);
    };
    let mut text = "message".to_owned();
    let carries = waves::copy_into_send(tx, &key, agent_id, &mut text)?;
    close_row(tx, &key);
    Ok(Some((key, carries.then_some(text))))
}

pub fn close_row(tx: &Tx, key: &str) {
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE intent_key = ?1",
            [key],
        )
        .expect("close row");
}

/// Starts the turn of the agent's oldest Send and answers what it carried; `None` when there is none.
pub fn deliver(tx: &mut Tx, agent_id: &str) -> Result<Option<String>, Rejection> {
    let Some((key, text)) = take_send(tx, agent_id)? else {
        return Ok(None);
    };
    if text.is_none() {
        waves::continue_after_failure(tx, agent_id)?;
        completion::on_delivery_ended(tx, agent_id, &key, DeliveryEnd::NothingToSay)?;
        return Ok(text);
    }
    let turn_id = format!("turn-{key}");
    waves::on_send_started(tx, agent_id, &key, &turn_id)?;
    start_turn(tx, agent_id, turn_id)?;
    Ok(text)
}

/// The provider refuses the agent's oldest Send; `false` when there is none.
pub fn refuse(tx: &mut Tx, agent_id: &str, reason: &str) -> Result<bool, Rejection> {
    let Some((key, _)) = take_send(tx, agent_id)? else {
        return Ok(false);
    };
    waves::continue_after_failure(tx, agent_id)?;
    let reason = reason.to_owned();
    completion::on_delivery_ended(tx, agent_id, &key, DeliveryEnd::Refused { reason })?;
    Ok(true)
}

/// A stop by `actor`, down to the ending: marked first, its Sends closed, then finished.
pub fn stop_as(tx: &mut Tx, actor: &'static str, agent_id: &str) -> Result<(), Rejection> {
    let before = tx.actor;
    tx.actor = actor;
    let meta = tx.internal().agents.get_mut(agent_id).expect("meta");
    meta.explicit_stop = true;
    tx.sql
        .execute(
            "UPDATE outbox SET state = 'done' WHERE target_id = ?1",
            [agent_id],
        )
        .expect("close rows");
    let ended = completion::finish(tx, agent_id, AgentState::Stopped, None);
    tx.actor = before;
    ended.map(drop)
}

/// The part of a resume that decides about waiting work.
pub fn resume(tx: &mut Tx, agent_id: &str) -> Result<(), Rejection> {
    let meta = tx.internal().agents.get_mut(agent_id).expect("meta");
    meta.explicit_stop = false;
    meta.turn_settled = true;
    set_agent_state(tx, agent_id, AgentState::Waiting)?;
    waves::on_parent_resumed(tx, agent_id)?;
    refresh_mission(tx, MISSION);
    Ok(())
}

pub fn set_phase(tx: &mut Tx, phase: v1::PausePhase) {
    let mut mission = tx.get::<v1::Mission>(MISSION).cloned().expect("mission");
    mission.pause_phase = Some(phase as i32);
    tx.put(mission);
}
