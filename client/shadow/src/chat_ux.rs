use super::commands::{blocked, is_terminal, non_empty, state_of, truncate_preview};
use super::world::{QueuedSendRec, World, bump, ref_id, ref_rev, ts};
use super::{Committed, Ctx, Outcome, Rejection, Shared, check_revision, issue};
use crate::v1::event::Change;
use crate::{ClientError, v1};

type R<T> = Result<T, ClientError>;

pub(super) fn now_ms(w: &World) -> u64 {
    u64::try_from(w.now.timestamp_millis()).unwrap_or(0)
}

pub(super) fn resolve_create_mission_title(
    req_title: Option<&str>,
    goal: &str,
    now_ms: u64,
) -> Result<(String, bool, u64), Rejection> {
    let resolved = akort_chat_ux::resolve_create_mission_title(req_title, goal)
        .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    let regen_ms = if resolved.generated_from_goal {
        now_ms
    } else {
        0
    };
    Ok((resolved.title, resolved.title_locked_by_user, regen_ms))
}

pub(super) fn maybe_auto_title_mission(w: &mut World, mission_id: &str, body_text: &str) {
    let should_generate = w.missions.get(mission_id).is_some_and(|rec| {
        !rec.mission.title_locked_by_user && akort_chat_ux::is_placeholder_title(&rec.mission.title)
    });
    if !should_generate {
        return;
    }
    let Some(generated) = akort_chat_ux::extract_intent_title(&[body_text]) else {
        return;
    };
    let ts_ms = now_ms(w);
    let updated = {
        let Some(rec) = w.missions.get_mut(mission_id) else {
            return;
        };
        rec.mission.title = generated.clone();
        rec.mission.last_title_regeneration_at_ms = ts_ms;
        bump(&mut rec.mission.r#ref);
        rec.mission.clone()
    };
    w.labels.insert(mission_id.to_owned(), generated);
    w.emit(Change::Mission(updated));
}

pub(super) fn emit_context_cleared_marker(w: &mut World, agent_id: &str, cmd_id: &str) -> v1::Ref {
    let (thread_id, turn_id, wave_id) = {
        let rec = &w.agents[agent_id];
        (
            rec.agent.thread_id.clone(),
            rec.current_turn.clone(),
            rec.agent.wave_id.clone().unwrap_or_default(),
        )
    };
    let ordinal = w
        .transcript
        .values()
        .filter(|i| i.thread_id == thread_id)
        .map(|i| i.ordinal)
        .max()
        .unwrap_or(0)
        + 1;
    let item_id = w.next_id("ti");
    let item = v1::TranscriptItem {
        r#ref: Some(w.r("transcript_item", &item_id, 1)),
        thread_id,
        turn_id,
        wave_id,
        ordinal,
        occurred_at: ts(w.now),
        body: Some(v1::transcript_item::Body::Marker(v1::MarkerNotice {
            marker_id: format!("{}{cmd_id}", akort_chat_ux::CONTEXT_CLEARED_MARKER_PREFIX),
            label: akort_chat_ux::CONTEXT_CLEARED_MARKER_LABEL.to_owned(),
        })),
        attachments: Vec::new(),
        citations: Vec::new(),
    };
    let r = item.r#ref.clone().unwrap_or_default();
    w.transcript.insert(item_id, item.clone());
    w.emit(Change::TranscriptItem(item));
    if let Some(rec) = w.agents.get_mut(agent_id) {
        rec.context_generation += 1;
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn enqueue_send_item(
    w: &mut World,
    ctx: &Ctx,
    thread: &str,
    req_message_ref: &Option<v1::Ref>,
    body: Vec<u8>,
    citations: Vec<v1::MessageCitation>,
    attachments: Vec<v1::Attachment>,
    fresh_context: bool,
) -> Outcome {
    let text = String::from_utf8(body).map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    let id = w.next_id("queue");
    let text_preview = truncate_preview(text.as_bytes());
    let message_ref = match req_message_ref.clone() {
        Some(r) if r.kind == "staged_batch" => Some(r),
        _ => {
            let body_id = format!("body-{id}");
            w.bodies.insert(body_id.clone(), text.as_bytes().to_vec());
            Some(w.r("message", &body_id, 1))
        }
    };
    let order_key = format!("q{:08}", w.seq);
    let item = v1::QueueItem {
        r#ref: Some(w.r("queue_item", &id, 1)),
        thread_id: thread.to_owned(),
        order_key,
        message_ref,
        origin_device: ctx.device_id.clone(),
        held: false,
        claim_id: None,
        text_preview,
    };
    let r = item.r#ref.clone().unwrap_or_default();
    w.queued_send_meta.insert(
        id.clone(),
        QueuedSendRec {
            body: text,
            citations,
            attachments,
            fresh_context,
        },
    );
    w.queue.insert(id, item.clone());
    w.emit(Change::QueueItem(item));
    Ok(Committed::completed(r))
}

fn can_promote_queued(w: &World, agent_id: &str, allow_settled_running: bool) -> bool {
    let Some(rec) = w.agents.get(agent_id) else {
        return false;
    };
    let state = state_of(&rec.agent);
    if rec.explicit_stop || state == Some(v1::AgentState::Stopped) {
        return false;
    }
    let paused = w.missions.get(&rec.mission_id).is_some_and(|m| {
        m.mission
            .pause_phase
            .is_some_and(|p| p != v1::PausePhase::Live as i32)
    });
    if paused || w.unacked_sends.contains_key(agent_id) {
        return false;
    }
    let armed_barrier = w
        .waves
        .values()
        .any(|wave| wave.parent_id == agent_id && wave.wake_receipt.is_none());
    if armed_barrier {
        return false;
    }
    match state {
        Some(v1::AgentState::Waiting) => true,
        Some(v1::AgentState::Running) => allow_settled_running && rec.turn_settled,
        _ => false,
    }
}

pub(super) fn promote_next_queued_send(
    w: &mut World,
    agent_id: &str,
    allow_settled_running: bool,
) -> bool {
    if !can_promote_queued(w, agent_id, allow_settled_running) {
        return false;
    }
    let (thread, mission_id) = {
        let rec = &w.agents[agent_id];
        (rec.agent.thread_id.clone(), rec.mission_id.clone())
    };
    let next_id = w
        .thread_queue(&thread)
        .into_iter()
        .find(|item| !item.held && item.claim_id.is_none())
        .map(|item| ref_id(&item.r#ref).to_owned());
    let Some(item_id) = next_id else {
        return false;
    };
    let rec = w.queued_send_mut(&item_id).clone();
    w.delete_queue(&item_id);
    if rec.fresh_context {
        emit_context_cleared_marker(w, agent_id, &item_id);
    }
    let turn = w.next_id("turn");
    w.append_transcript_full(
        &thread,
        &turn,
        "owner",
        rec.body.clone(),
        rec.attachments,
        rec.citations,
    );
    maybe_auto_title_mission(w, &mission_id, &rec.body);
    w.update_agent(agent_id, |agent| {
        agent.current_turn = turn;
        agent.turn_generation += 1;
        agent.turn_settled = false;
        agent.agent.state = Some(v1::AgentState::Running as i32);
    });
    true
}

/// The daemon's `reopen` for a message: an ended agent waits again before its turn starts; a Stopped one stays stopped.
fn reopen_for_message(w: &mut World, agent_id: &str) {
    let ended = matches!(
        state_of(&w.agents[agent_id].agent),
        Some(v1::AgentState::Done | v1::AgentState::Failed)
    );
    if ended {
        w.update_agent(agent_id, |rec| {
            rec.agent.state = Some(v1::AgentState::Waiting as i32);
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn dispatch_owner_turn(
    w: &mut World,
    ctx: &Ctx,
    agent_id: &str,
    mission_id: &str,
    thread: &str,
    text: String,
    attachments: Vec<v1::Attachment>,
    citations: Vec<v1::MessageCitation>,
) -> Outcome {
    reopen_for_message(w, agent_id);
    let turn = w.next_id("turn");
    let r = w.append_transcript_full(thread, &turn, "owner", text.clone(), attachments, citations);
    maybe_auto_title_mission(w, mission_id, &text);
    let next_turn_gen = w.agents[agent_id].turn_generation + 1;
    let receipt_key = Some(super::receipt_key(&ctx.device_id, &ctx.request_id));
    w.unacked_sends.insert(
        agent_id.to_owned(),
        super::world::UnackedSend { turn, receipt_key },
    );
    w.ack_authorized_send(agent_id);
    Ok(Committed {
        phase: v1::ReceiptPhase::Accepted,
        revision: next_turn_gen,
        result: Some(w.r("transcript", &r.id, 1)),
    })
}

/// Runs a new mission's goal as its root agent's first turn.
pub(super) fn dispatch_goal(w: &mut World, agent_id: &str, goal: &str) {
    let rec = &w.agents[agent_id];
    let (thread, turn) = (rec.agent.thread_id.clone(), rec.current_turn.clone());
    w.append_transcript(&thread, &turn, "owner", goal.to_owned());
    w.unacked_sends.insert(
        agent_id.to_owned(),
        super::world::UnackedSend {
            turn,
            receipt_key: None,
        },
    );
    w.ack_authorized_send(agent_id);
}

/// The fences of every Send mode: the mission's owner epoch and the agent's revision, each unset at 0.
fn check_send_fences(w: &World, ctx: &Ctx, agent_id: &str) -> Result<(), Rejection> {
    let rec = &w.agents[agent_id];
    if ctx.target.owner_epoch != 0 {
        let current = w.missions.get(&rec.mission_id).map_or(0, |m| m.owner_epoch);
        check_revision(ctx.target.owner_epoch, current)?;
    }
    if ctx.expected_revision != 0 {
        check_revision(ctx.expected_revision, ref_rev(&rec.agent.r#ref))?;
    }
    Ok(())
}

pub(super) fn execute_send(w: &mut World, ctx: &Ctx, req: &v1::SendRequest) -> Outcome {
    akort_proto::validate_send_request(req).map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
    let delivery_mode =
        akort_proto::optional_enum::<v1::SendDeliveryMode>("delivery_mode", req.delivery_mode)
            .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;

    let agent_id = w.ctx_agent(ctx)?;
    check_send_fences(w, ctx, &agent_id)?;
    let attachments = w.send_attachments(&req.attachment_refs)?;
    let stored_target = w.agent_stored_target(&agent_id);
    let (thread, mission_id, state) = {
        let rec = &w.agents[&agent_id];
        (
            rec.agent.thread_id.clone(),
            rec.mission_id.clone(),
            state_of(&rec.agent),
        )
    };
    let armed_barrier = w
        .waves
        .values()
        .any(|wave| wave.parent_id == agent_id && wave.wake_receipt.is_none());
    let idle = is_terminal(state) || (state == Some(v1::AgentState::Waiting) && !armed_barrier);
    let can_dispatch =
        idle && w.thread_queue(&thread).is_empty() && !w.unacked_sends.contains_key(&agent_id);

    match delivery_mode {
        None => {
            if !can_dispatch {
                return Err(blocked(w, "busy", &agent_id, 1));
            }
            let body = w.body_of_scoped(
                &req.message_ref,
                v1::StagePurpose::MessageBody,
                &stored_target,
            )?;
            let text = String::from_utf8_lossy(&body).into_owned();
            if req.fresh_context {
                emit_context_cleared_marker(w, &agent_id, &ctx.request_id);
            }
            dispatch_owner_turn(
                w,
                ctx,
                &agent_id,
                &mission_id,
                &thread,
                text,
                attachments,
                req.citations.clone(),
            )
        }
        Some(v1::SendDeliveryMode::Auto) => {
            let body = w.body_of_scoped(
                &req.message_ref,
                v1::StagePurpose::MessageBody,
                &stored_target,
            )?;
            let text = String::from_utf8_lossy(&body).into_owned();
            if can_dispatch {
                if req.fresh_context {
                    emit_context_cleared_marker(w, &agent_id, &ctx.request_id);
                }
                dispatch_owner_turn(
                    w,
                    ctx,
                    &agent_id,
                    &mission_id,
                    &thread,
                    text,
                    attachments,
                    req.citations.clone(),
                )
            } else {
                maybe_auto_title_mission(w, &mission_id, &text);
                let outcome = enqueue_send_item(
                    w,
                    ctx,
                    &thread,
                    &req.message_ref,
                    body,
                    req.citations.clone(),
                    attachments,
                    req.fresh_context,
                )?;
                promote_next_queued_send(w, &agent_id, false);
                Ok(outcome)
            }
        }
        Some(v1::SendDeliveryMode::Queue) => {
            let body = w.body_of_scoped(
                &req.message_ref,
                v1::StagePurpose::MessageBody,
                &stored_target,
            )?;
            let text = String::from_utf8_lossy(&body).into_owned();
            maybe_auto_title_mission(w, &mission_id, &text);
            let outcome = enqueue_send_item(
                w,
                ctx,
                &thread,
                &req.message_ref,
                body,
                req.citations.clone(),
                attachments,
                req.fresh_context,
            )?;
            promote_next_queued_send(w, &agent_id, false);
            Ok(outcome)
        }
        Some(v1::SendDeliveryMode::Steer) => {
            if let Some(expected) = &req.expected_turn_id {
                super::commands::require_current_turn(w, &agent_id, expected)?;
                if state != Some(v1::AgentState::Running) {
                    return Err(issue(v1::IssueCode::StaleTurn));
                }
            }
            if state != Some(v1::AgentState::Running) {
                return Err(blocked(w, "not_running", &agent_id, 1));
            }
            let body = w.body_of_scoped(
                &req.message_ref,
                v1::StagePurpose::MessageBody,
                &stored_target,
            )?;
            let text = String::from_utf8_lossy(&body).into_owned();
            let turn = w.agents[&agent_id].current_turn.clone();
            let r = w.append_transcript_full(
                &thread,
                &turn,
                "owner",
                text.clone(),
                attachments,
                req.citations.clone(),
            );
            maybe_auto_title_mission(w, &mission_id, &text);
            Ok(Committed::completed(w.r("transcript", &r.id, 1)))
        }
        Some(v1::SendDeliveryMode::Restart) => {
            if let Some(expected) = &req.expected_turn_id {
                super::commands::require_current_turn(w, &agent_id, expected)?;
            }
            let body = w.body_of_scoped(
                &req.message_ref,
                v1::StagePurpose::MessageBody,
                &stored_target,
            )?;
            let text = String::from_utf8_lossy(&body).into_owned();
            w.cancel_unacked_send(&agent_id, "restart");
            if req.fresh_context {
                emit_context_cleared_marker(w, &agent_id, &ctx.request_id);
            }
            if let Some(rec) = w.agents.get_mut(&agent_id) {
                rec.explicit_stop = false;
                rec.recovery_paused = false;
                rec.agent.overlay = None;
                if state == Some(v1::AgentState::Stopped) {
                    rec.agent.state = Some(v1::AgentState::Done as i32);
                }
            }
            dispatch_owner_turn(
                w,
                ctx,
                &agent_id,
                &mission_id,
                &thread,
                text,
                attachments,
                req.citations.clone(),
            )
        }
    }
}

fn resolve_mission_id(w: &World, ctx: &Ctx) -> Option<String> {
    non_empty(&ctx.target.mission_id)
        .or_else(|| non_empty(&ctx.target.entity_id))
        .filter(|id| w.missions.contains_key(*id))
        .map(str::to_owned)
}

impl Shared {
    pub(crate) fn rename_mission(&self, req: v1::RenameMissionRequest) -> R<v1::Receipt> {
        self.command("rename_mission", &req, req.meta.as_ref(), |w, ctx| {
            akort_chat_ux::validate_rename_mission_request(&req)
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            let title = akort_chat_ux::normalize_explicit_mission_title(&req.title)
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            let id = resolve_mission_id(w, ctx).ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            let rec = w
                .missions
                .get_mut(&id)
                .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
            if ctx.expected_revision != 0 {
                check_revision(ctx.expected_revision, ref_rev(&rec.mission.r#ref))?;
            }
            rec.mission.title = title.clone();
            rec.mission.title_locked_by_user = true;
            bump(&mut rec.mission.r#ref);
            let mission = rec.mission.clone();
            let r = mission.r#ref.clone().unwrap_or_default();
            w.labels.insert(id, title);
            w.emit(Change::Mission(mission));
            Ok(Committed::completed(r))
        })
    }

    pub(crate) fn regenerate_mission_title(
        &self,
        req: v1::RegenerateMissionTitleRequest,
    ) -> R<v1::Receipt> {
        self.command(
            "regenerate_mission_title",
            &req,
            req.meta.as_ref(),
            |w, ctx| {
                akort_chat_ux::validate_regenerate_mission_title_request(&req)
                    .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
                let id =
                    resolve_mission_id(w, ctx).ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                let (current_rev, root_id, existing_title) = {
                    let rec = w
                        .missions
                        .get(&id)
                        .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                    (
                        ref_rev(&rec.mission.r#ref),
                        rec.mission.root_id.clone(),
                        rec.mission.title.clone(),
                    )
                };
                if ctx.expected_revision != 0 {
                    check_revision(ctx.expected_revision, current_rev)?;
                }
                let root_thread = w.agents.get(&root_id).map(|a| a.agent.thread_id.clone());
                let mut rows: Vec<(u64, bool, &str)> = root_thread
                    .as_deref()
                    .map(|tid| {
                        w.transcript
                            .values()
                            .filter(|item| item.thread_id == tid)
                            .filter_map(|item| match item.body.as_ref() {
                                Some(v1::transcript_item::Body::Text(seg))
                                    if seg.author_role
                                        != Some(
                                            v1::TranscriptSpeakerRole::TranscriptSpeakerSystem
                                                as i32,
                                        ) =>
                                {
                                    let is_owner = seg.author_id == "owner"
                                        || seg.author_role
                                            == Some(
                                                v1::TranscriptSpeakerRole::TranscriptSpeakerOwner
                                                    as i32,
                                            );
                                    Some((item.ordinal, is_owner, seg.text.as_str()))
                                }
                                _ => None,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                rows.sort_by_key(|(ordinal, _, _)| *ordinal);
                let new_title = akort_chat_ux::resolve_regenerated_title_from_transcript(
                    rows.into_iter().map(|(_, is_owner, text)| (is_owner, text)),
                    &existing_title,
                );
                let ts_ms = now_ms(w);
                let rec = w
                    .missions
                    .get_mut(&id)
                    .ok_or_else(|| issue(v1::IssueCode::NotFound))?;
                rec.mission.title = new_title.clone();
                rec.mission.title_locked_by_user = false;
                rec.mission.last_title_regeneration_at_ms = ts_ms;
                bump(&mut rec.mission.r#ref);
                let mission = rec.mission.clone();
                let r = mission.r#ref.clone().unwrap_or_default();
                w.labels.insert(id, new_title);
                w.emit(Change::Mission(mission));
                Ok(Committed::completed(r))
            },
        )
    }

    pub(crate) fn clear_context(&self, req: v1::ClearContextRequest) -> R<v1::Receipt> {
        self.command("clear_context", &req, req.meta.as_ref(), |w, ctx| {
            akort_chat_ux::validate_clear_context_request(&req)
                .map_err(|_| issue(v1::IssueCode::InvalidArgument))?;
            let agent_id = w.ctx_agent(ctx)?;
            if state_of(&w.agents[&agent_id].agent) == Some(v1::AgentState::Running)
                || w.unacked_sends.contains_key(&agent_id)
            {
                return Err(blocked(w, "busy", &agent_id, 1));
            }
            let marker_ref = emit_context_cleared_marker(w, &agent_id, &ctx.request_id);
            Ok(Committed::completed(marker_ref))
        })
    }
}

#[cfg(test)]
mod tests;
