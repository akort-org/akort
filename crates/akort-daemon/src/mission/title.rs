use std::collections::HashSet;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use akort_proto::chat_ux::{
    normalize_explicit_mission_title, resolve_create_mission_title, resolve_regenerated_title,
    resolve_regenerated_title_from_transcript, select_title_regeneration_prompts,
};
use akort_proto::v1;

use super::{
    bump, conflict_with, expect_revision, meta, mission_of_agent, required, revision, target,
};
use crate::daemon::{Actor, AkortDaemon, SettledHook};
use crate::error::{DaemonError, Rejection, invalid, not_found};
use crate::state::{DaemonState, PendingAutoTitle, ref_id};
use crate::storage::{Accepted, Decision, Tx};
use crate::transcript::{Transcripts, unreadable};

pub type TitleFuture = Pin<Box<dyn Future<Output = Option<String>> + Send>>;

pub trait TitleGenerator: Send + Sync {
    fn generate(&self, prompts: Vec<String>) -> TitleFuture;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct LocalIntentTitleGenerator;

impl TitleGenerator for LocalIntentTitleGenerator {
    fn generate(&self, prompts: Vec<String>) -> TitleFuture {
        Box::pin(async move {
            let refs: Vec<&str> = prompts.iter().map(String::as_str).collect();
            akort_proto::extract_intent_title(&refs)
        })
    }
}

pub(crate) struct InitialMissionTitle {
    pub title: String,
    pub title_locked_by_user: bool,
    pub last_title_regeneration_at_ms: u64,
}

pub(crate) fn resolve_initial_title(
    requested_title: Option<&str>,
    goal: &str,
    now_ms: u64,
) -> Result<InitialMissionTitle, Rejection> {
    let resolved = resolve_create_mission_title(requested_title, goal).map_err(|_| invalid())?;
    Ok(InitialMissionTitle {
        title: resolved.title,
        title_locked_by_user: resolved.title_locked_by_user,
        last_title_regeneration_at_ms: if resolved.generated_from_goal {
            now_ms
        } else {
            0
        },
    })
}

pub(crate) fn rename_mission(tx: &mut Tx, request: &v1::RenameMissionRequest) -> Decision {
    akort_proto::validate_rename_mission_request(request).map_err(|_| invalid())?;
    let mission_id = required(target(&request.meta)?.mission_id.as_ref())?;
    let mut mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    if meta(&request.meta)?.expected_revision != 0 {
        expect_revision(&request.meta, revision(&mission.r#ref))?;
    }
    let normalized = normalize_explicit_mission_title(&request.title).map_err(|_| invalid())?;
    mission.title = normalized;
    mission.title_locked_by_user = true;
    let rev = bump(&mut mission.r#ref);
    let result = mission.r#ref.clone();
    tx.put(mission);
    let mmeta = tx.internal().missions.entry(mission_id).or_default();
    mmeta.auto_title_reserved = false;
    mmeta.auto_title_pending = None;
    mmeta.title_revision += 1;
    Ok(Accepted::completed(rev, result))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedMissionTitle {
    pub mission_rev: u64,
    pub title: String,
    pub title_locked_by_user: bool,
    pub title_revision: u64,
}

#[derive(Debug, Default, Clone)]
pub(crate) struct AdmittedRegenerate {
    pub candidate: Option<String>,
    pub observed_max_ordinal: u64,
    pub observed: Option<ObservedMissionTitle>,
}

pub(crate) async fn admit_regenerate_mission_title(
    daemon: &AkortDaemon,
    _actor: &Actor,
    request: &v1::RegenerateMissionTitleRequest,
) -> Result<AdmittedRegenerate, Rejection> {
    let Some(mission_id) = request
        .meta
        .as_ref()
        .and_then(|m| m.target.as_ref())
        .and_then(|t| t.mission_id.as_deref())
        .filter(|id| !id.is_empty())
    else {
        return Ok(AdmittedRegenerate::default());
    };
    let mission_id = mission_id.to_owned();
    let observe = move |state: &DaemonState, sql: &rusqlite::Connection| {
        let (prompts, max_ordinal) =
            collect_root_prompts(state, Transcripts::new(state, sql), &mission_id)?;
        let observed = state.get::<v1::Mission>(&mission_id).map(|mission| {
            let title_revision = state
                .internal
                .missions
                .get(&mission_id)
                .map(|m| m.title_revision)
                .unwrap_or(0);
            ObservedMissionTitle {
                mission_rev: revision(&mission.r#ref),
                title: mission.title.clone(),
                title_locked_by_user: mission.title_locked_by_user,
                title_revision,
            }
        });
        Ok((prompts, max_ordinal, observed))
    };
    let (prompts, max_ordinal, observed) = daemon
        .read_snapshot(observe, |observed, _| observed)
        .await
        .map_err(unreadable)?;
    if prompts.is_empty() {
        return Ok(AdmittedRegenerate {
            candidate: None,
            observed_max_ordinal: max_ordinal,
            observed,
        });
    }
    let candidate = daemon
        .title_generator()
        .generate(prompts)
        .await
        .map(|raw| {
            akort_proto::sanitize_mission_title(
                &raw,
                akort_proto::MAX_GENERATED_MISSION_TITLE_CHARS,
            )
        })
        .filter(|title| !title.is_empty() && !akort_proto::is_placeholder_title(title));
    Ok(AdmittedRegenerate {
        candidate,
        observed_max_ordinal: max_ordinal,
        observed,
    })
}

pub(crate) fn regenerate_mission_title(
    tx: &mut Tx,
    request: &v1::RegenerateMissionTitleRequest,
) -> Decision {
    regenerate_mission_title_admitted(tx, request, Ok(AdmittedRegenerate::default()))
}

pub(crate) fn regenerate_mission_title_admitted(
    tx: &mut Tx,
    request: &v1::RegenerateMissionTitleRequest,
    admitted: Result<AdmittedRegenerate, Rejection>,
) -> Decision {
    akort_proto::validate_regenerate_mission_title_request(request).map_err(|_| invalid())?;
    let mission_id = required(target(&request.meta)?.mission_id.as_ref())?;
    let mut mission = tx
        .get::<v1::Mission>(&mission_id)
        .cloned()
        .ok_or_else(not_found)?;
    if meta(&request.meta)?.expected_revision != 0 {
        expect_revision(&request.meta, revision(&mission.r#ref))?;
    }
    let admitted = admitted?;
    if let Some(obs) = &admitted.observed {
        let cur_title_rev = tx
            .internal_ref()
            .missions
            .get(&mission_id)
            .map(|m| m.title_revision)
            .unwrap_or(0);
        if mission.title != obs.title
            || mission.title_locked_by_user != obs.title_locked_by_user
            || cur_title_rev != obs.title_revision
        {
            return Err(conflict_with(
                v1::IssueCode::RevisionConflict,
                mission.r#ref.clone().unwrap_or_default(),
            ));
        }
    }
    let (items, max_ordinal) =
        root_transcript_items(tx.state(), tx.transcripts(), &mission_id).map_err(unreadable)?;
    let generated = if admitted.observed_max_ordinal == max_ordinal {
        admitted.candidate
    } else {
        None
    };
    let next_title = generated.unwrap_or_else(|| {
        resolve_regenerated_title_from_transcript(transcript_title_entries(&items), &mission.title)
    });
    mission.title = next_title;
    mission.title_locked_by_user = false;
    mission.last_title_regeneration_at_ms = tx.now.timestamp_millis().max(0) as u64;
    let rev = bump(&mut mission.r#ref);
    let result = mission.r#ref.clone();
    tx.put(mission);
    let mmeta = tx.internal().missions.entry(mission_id).or_default();
    mmeta.auto_title_reserved = false;
    mmeta.auto_title_pending = None;
    mmeta.title_revision += 1;
    Ok(Accepted::completed(rev, result))
}

fn root_transcript_items(
    state: &DaemonState,
    transcripts: Transcripts<'_>,
    mission_id: &str,
) -> Result<(Vec<v1::TranscriptItem>, u64), DaemonError> {
    let Some(mission) = state.get::<v1::Mission>(mission_id) else {
        return Ok((Vec::new(), 0));
    };
    let Some(root) = state.get::<v1::Agent>(&mission.root_id) else {
        return Ok((Vec::new(), 0));
    };
    let items = transcripts.thread_range(&root.thread_id, 0..=u64::MAX)?;
    let max_ordinal = items.last().map(|item| item.ordinal).unwrap_or(0);
    Ok((items, max_ordinal))
}

fn transcript_title_entries(items: &[v1::TranscriptItem]) -> impl Iterator<Item = (bool, &str)> {
    items.iter().filter_map(|item| {
        if super::waves::is_undelivered_wake(item) {
            return None;
        }
        let v1::transcript_item::Body::Text(seg) = item.body.as_ref()? else {
            return None;
        };
        if super::waves::is_system_notice(seg) {
            return None;
        }
        let is_owner =
            seg.author_role == Some(v1::TranscriptSpeakerRole::TranscriptSpeakerOwner as i32);
        Some((is_owner, seg.text.as_str()))
    })
}

fn collect_root_prompts(
    state: &DaemonState,
    transcripts: Transcripts<'_>,
    mission_id: &str,
) -> Result<(Vec<String>, u64), DaemonError> {
    let (items, max_ordinal) = root_transcript_items(state, transcripts, mission_id)?;
    let prompts = select_title_regeneration_prompts(transcript_title_entries(&items))
        .into_iter()
        .map(str::to_owned)
        .collect();
    Ok((prompts, max_ordinal))
}

pub(crate) fn reserve_auto_title_in_tx(
    tx: &mut Tx,
    agent_id: &str,
    result: Option<&v1::Ref>,
    prompt_text: &str,
) {
    if prompt_text.trim().is_empty() {
        return;
    }
    let Some(result_ref) = result.filter(|r| !r.id.is_empty()) else {
        return;
    };
    let Some(mission_id) = mission_of_agent(tx.state(), agent_id) else {
        return;
    };
    let Some(mission) = tx.get::<v1::Mission>(&mission_id).cloned() else {
        return;
    };
    if mission.title_locked_by_user || !akort_proto::is_placeholder_title(&mission.title) {
        return;
    }
    let mmeta = tx.internal().missions.entry(mission_id).or_default();
    if mmeta.auto_title_reserved && mmeta.auto_title_pending.is_some() {
        return;
    }
    mmeta.auto_title_reserved = true;
    mmeta.auto_title_pending = Some(PendingAutoTitle {
        trigger_ref_id: result_ref.id.clone(),
        observed_rev: revision(&mission.r#ref),
        observed_title: mission.title,
        observed_title_rev: mmeta.title_revision,
        prompt: prompt_text.to_owned(),
    });
}

struct ActiveTitleJobGuard {
    jobs: Arc<parking_lot::Mutex<HashSet<String>>>,
    mission_id: String,
}

impl Drop for ActiveTitleJobGuard {
    fn drop(&mut self) {
        self.jobs.lock().remove(&self.mission_id);
    }
}

fn spawn_auto_title_if_idle(
    daemon: Arc<AkortDaemon>,
    runtime: &tokio::runtime::Handle,
    mission_id: String,
    pending: PendingAutoTitle,
) -> bool {
    let jobs = daemon.active_title_jobs();
    if !jobs.lock().insert(mission_id.clone()) {
        return false;
    }
    let guard = ActiveTitleJobGuard {
        jobs,
        mission_id: mission_id.clone(),
    };
    runtime.spawn(async move {
        let _guard = guard;
        run_auto_title(daemon, mission_id, pending).await;
    });
    true
}

pub(crate) fn recover_pending_auto_titles(daemon: &Arc<AkortDaemon>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let pending_jobs: Vec<(String, PendingAutoTitle)> = daemon.read(|state| {
        state
            .internal
            .missions
            .iter()
            .filter_map(|(mission_id, mmeta)| {
                let pending = mmeta.auto_title_pending.as_ref()?;
                let mission = state.get::<v1::Mission>(mission_id)?;
                if mission.title_locked_by_user
                    || !akort_proto::is_placeholder_title(&mission.title)
                {
                    return None;
                }
                Some((mission_id.clone(), pending.clone()))
            })
            .collect()
    });
    for (mission_id, pending) in pending_jobs {
        spawn_auto_title_if_idle(Arc::clone(daemon), &runtime, mission_id, pending);
    }
}

pub(crate) fn send_auto_title_settled(daemon: &AkortDaemon) -> Option<SettledHook> {
    let weak = daemon.self_weak()?;
    let runtime = tokio::runtime::Handle::try_current().ok()?;
    Some(Box::new(move |receipt| {
        if !matches!(
            receipt.phase.map(v1::ReceiptPhase::try_from),
            Some(Ok(v1::ReceiptPhase::Accepted | v1::ReceiptPhase::Completed))
        ) {
            return;
        }
        let Some(result) = receipt.result.clone() else {
            return;
        };
        let Some(daemon) = weak.upgrade() else {
            return;
        };
        // The writer thread runs this hook, so the snapshot read waits for its connection elsewhere.
        let spawner = runtime.clone();
        runtime.spawn(async move {
            let trigger = move |state: &DaemonState, sql: &rusqlite::Connection| {
                reserved_auto_title_trigger(state, Transcripts::new(state, sql), &result)
            };
            match daemon.read_snapshot(trigger, |found, _| found).await {
                Ok(Some((mission_id, pending))) => {
                    spawn_auto_title_if_idle(daemon, &spawner, mission_id, pending);
                }
                Ok(None) => {}
                Err(error) => {
                    tracing::error!(%error, "auto title trigger unreadable; its title waits for the next send or restart");
                }
            }
        });
    }))
}

fn reserved_auto_title_trigger(
    state: &DaemonState,
    transcripts: Transcripts<'_>,
    result: &v1::Ref,
) -> Result<Option<(String, PendingAutoTitle)>, DaemonError> {
    let thread_id = match result.kind.as_str() {
        "transcript" => transcripts.get(&result.id)?.map(|item| item.thread_id),
        "queue" => state
            .get::<v1::QueueItem>(&result.id)
            .map(|item| item.thread_id.clone()),
        _ => None,
    };
    Ok(thread_id.and_then(|thread_id| reserved_auto_title_of(state, &thread_id)))
}

/// The still-open auto title of the mission whose agent owns `thread_id`.
fn reserved_auto_title_of(
    state: &DaemonState,
    thread_id: &str,
) -> Option<(String, PendingAutoTitle)> {
    let agent_id = state
        .rows::<v1::Agent>()
        .values()
        .find(|agent| agent.thread_id == thread_id)
        .map(|agent| ref_id(&agent.r#ref))?;
    let mission_id = mission_of_agent(state, &agent_id)?;
    let mission = state.get::<v1::Mission>(&mission_id)?;
    if mission.title_locked_by_user || !akort_proto::is_placeholder_title(&mission.title) {
        return None;
    }
    let mmeta = state.internal.missions.get(&mission_id)?;
    let pending = mmeta.auto_title_pending.as_ref()?;
    Some((mission_id, pending.clone()))
}

async fn run_auto_title(daemon: Arc<AkortDaemon>, mission_id: String, pending: PendingAutoTitle) {
    let candidate = daemon
        .title_generator()
        .generate(vec![pending.prompt.clone()])
        .await
        .map(|raw| {
            akort_proto::sanitize_mission_title(
                &raw,
                akort_proto::MAX_GENERATED_MISSION_TITLE_CHARS,
            )
        })
        .filter(|title| !title.is_empty() && !akort_proto::is_placeholder_title(title))
        .or_else(|| {
            let fallback = resolve_regenerated_title(&[pending.prompt.as_str()], "");
            (!fallback.is_empty() && !akort_proto::is_placeholder_title(&fallback))
                .then_some(fallback)
        });
    let _ = daemon
        .host(move |tx| {
            finish_auto_generated_title(tx, &mission_id, &pending, candidate.as_deref())
        })
        .await;
}

fn finish_auto_generated_title(
    tx: &mut Tx,
    mission_id: &str,
    pending: &PendingAutoTitle,
    title: Option<&str>,
) -> Result<(), Rejection> {
    let still_owner = tx
        .internal_ref()
        .missions
        .get(mission_id)
        .and_then(|m| m.auto_title_pending.as_ref())
        .is_some_and(|cur| cur.trigger_ref_id == pending.trigger_ref_id);
    if !still_owner {
        return Ok(());
    }
    if let Some(mmeta) = tx.internal().missions.get_mut(mission_id) {
        mmeta.auto_title_reserved = false;
        mmeta.auto_title_pending = None;
    }
    let Some(title) = title else {
        return Ok(());
    };
    let Some(mut mission) = tx.get::<v1::Mission>(mission_id).cloned() else {
        return Ok(());
    };
    let cur_title_rev = tx
        .internal_ref()
        .missions
        .get(mission_id)
        .map(|m| m.title_revision)
        .unwrap_or(0);
    if mission.title_locked_by_user
        || !akort_proto::is_placeholder_title(&mission.title)
        || mission.title != pending.observed_title
        || cur_title_rev != pending.observed_title_rev
    {
        return Ok(());
    }
    mission.title = title.to_owned();
    mission.last_title_regeneration_at_ms = tx.now.timestamp_millis().max(0) as u64;
    bump(&mut mission.r#ref);
    tx.put(mission);
    tx.internal()
        .missions
        .entry(mission_id.to_owned())
        .or_default()
        .title_revision += 1;
    Ok(())
}
