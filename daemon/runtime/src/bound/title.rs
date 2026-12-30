use std::sync::Arc;

use akort_chat_ux::resolve_regenerated_title;
use akort_daemon_mission::mission::revision;
use akort_daemon_mission::mission::title::{
    ActiveTitleJobGuard, AdmittedRegenerate, ObservedMissionTitle, collect_root_prompts,
    finish_auto_generated_title, reserved_auto_title_trigger,
};
use akort_proto::v1;

use crate::daemon::{Actor, AkortDaemon, SettledHook};
use crate::error::Rejection;
use crate::state::{DaemonState, PendingAutoTitle};
use crate::transcript::{Transcripts, unreadable};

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
            collect_root_prompts(state, Transcripts::new(sql), &mission_id)?;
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
            akort_chat_ux::sanitize_mission_title(
                &raw,
                akort_chat_ux::MAX_GENERATED_MISSION_TITLE_CHARS,
            )
        })
        .filter(|title| !title.is_empty() && !akort_chat_ux::is_placeholder_title(title));
    Ok(AdmittedRegenerate {
        candidate,
        observed_max_ordinal: max_ordinal,
        observed,
    })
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
                    || !akort_chat_ux::is_placeholder_title(&mission.title)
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
                reserved_auto_title_trigger(state, Transcripts::new(sql), &result)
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

async fn run_auto_title(daemon: Arc<AkortDaemon>, mission_id: String, pending: PendingAutoTitle) {
    let candidate = daemon
        .title_generator()
        .generate(vec![pending.prompt.clone()])
        .await
        .map(|raw| {
            akort_chat_ux::sanitize_mission_title(
                &raw,
                akort_chat_ux::MAX_GENERATED_MISSION_TITLE_CHARS,
            )
        })
        .filter(|title| !title.is_empty() && !akort_chat_ux::is_placeholder_title(title))
        .or_else(|| {
            let fallback = resolve_regenerated_title(&[pending.prompt.as_str()], "");
            (!fallback.is_empty() && !akort_chat_ux::is_placeholder_title(&fallback))
                .then_some(fallback)
        });
    let _ = daemon
        .host(move |tx| {
            finish_auto_generated_title(tx, &mission_id, &pending, candidate.as_deref())
        })
        .await;
}
