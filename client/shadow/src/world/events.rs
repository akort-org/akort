use super::*;

impl World {
    pub(crate) fn scope_of(&self, change: &Change) -> EventScope {
        let non_empty = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        let (collection, project_id, mission_id, thread_id) = match change {
            Change::Project(project) => (
                Collection::Projects,
                non_empty(ref_id(&project.r#ref)),
                None,
                None,
            ),
            Change::Agent(agent) => (
                Collection::Agents,
                None,
                self.agent_mission(ref_id(&agent.r#ref)),
                Some(agent.thread_id.clone()),
            ),
            Change::Mission(mission) => (
                Collection::Missions,
                non_empty(&mission.project_id),
                Some(ref_id(&mission.r#ref).to_owned()),
                None,
            ),
            Change::Wave(wave) => (
                Collection::Waves,
                None,
                self.agent_mission(&wave.parent_id),
                None,
            ),
            Change::QueueItem(item) => (
                Collection::Queue,
                None,
                self.thread_mission(&item.thread_id),
                Some(item.thread_id.clone()),
            ),
            Change::TranscriptItem(item) => (
                Collection::Transcript,
                None,
                self.thread_mission(&item.thread_id),
                Some(item.thread_id.clone()),
            ),
            Change::OwnerRequest(request) => (
                Collection::Requests,
                None,
                self.agent_mission(&request.source_id),
                None,
            ),
            Change::PlanNode(node) => (Collection::Plan, None, self.node_mission(&node.id), None),
            Change::Finding(finding) => (
                Collection::Plan,
                None,
                self.node_mission(&finding.lane_id),
                None,
            ),
            Change::Edge(edge) => (
                Collection::Plan,
                None,
                self.node_mission(&edge.dependent_id)
                    .or_else(|| self.node_mission(&edge.prerequisite_id)),
                None,
            ),
            Change::Pin(pin) => (
                Collection::Routing,
                None,
                self.agent_mission(&pin.agent_id),
                None,
            ),
            Change::RouteEvent(route) => (
                Collection::Routing,
                None,
                self.agent_mission(&route.agent_id),
                None,
            ),
            Change::Account(_) | Change::QuotaWindow(_) => (Collection::Routing, None, None, None),
            Change::Environment(_) | Change::ConnectionRoute(_) => {
                (Collection::Environments, None, None, None)
            }
            Change::PullRequest(pr) => (
                Collection::Prs,
                None,
                (!pr.lane_id.is_empty())
                    .then(|| self.node_mission(&pr.lane_id))
                    .flatten(),
                None,
            ),
            Change::Receipt(receipt) => {
                let target = receipt.target.as_ref();
                let pick = |f: fn(&v1::Target) -> &Option<String>| {
                    target.and_then(|t| f(t).as_deref()).and_then(non_empty)
                };
                (
                    Collection::Receipts,
                    pick(|t| &t.project_id),
                    pick(|t| &t.mission_id),
                    pick(|t| &t.thread_id),
                )
            }
            Change::ScheduledTask(task) => (
                Collection::ScheduledTasks,
                non_empty(&task.project_id),
                None,
                None,
            ),
            Change::Activity(row) => return activity::scope_of_row(row),
            Change::RecoveryBatch(_) => (Collection::Recovery, None, None, None),
            Change::RecoveryLead(lead) => (
                Collection::Recovery,
                None,
                self.agent_mission(&lead.lead_id),
                None,
            ),
            Change::Deleted(r) | Change::Invalidated(r) => {
                if let Some(row) = self.journal.row_of(r) {
                    return activity::scope_of_row(row);
                }
                let (proj, miss, thread) = match r.kind.as_str() {
                    "projects" => (non_empty(&r.id), None, None),
                    "mission" | "missions" => (self.mission_project(&r.id), non_empty(&r.id), None),
                    "agent" | "agents" => (
                        None,
                        self.agent_mission(&r.id),
                        self.agents.get(&r.id).map(|a| a.agent.thread_id.clone()),
                    ),
                    "plan_node" | "plan_nodes" => (None, self.node_mission(&r.id), None),
                    "todo" | "todos" => (
                        None,
                        self.todos
                            .get(&r.id)
                            .and_then(|t| self.agent_mission(&t.agent_id)),
                        None,
                    ),
                    "review_thread" | "review_threads" => (
                        None,
                        self.threads
                            .get(&r.id)
                            .and_then(|t| self.prs.get(&t.pr_id))
                            .filter(|pr| !pr.lane_id.is_empty())
                            .and_then(|pr| self.node_mission(&pr.lane_id)),
                        None,
                    ),
                    "wave" | "waves" => (
                        None,
                        self.waves
                            .get(&r.id)
                            .and_then(|w| self.agent_mission(&w.parent_id)),
                        None,
                    ),
                    "queue_item" | "queue" => (
                        None,
                        self.queue
                            .get(&r.id)
                            .and_then(|q| self.thread_mission(&q.thread_id)),
                        self.queue.get(&r.id).map(|q| q.thread_id.clone()),
                    ),
                    "transcript_item" | "transcript" => (
                        None,
                        self.transcript
                            .get(&r.id)
                            .and_then(|t| self.thread_mission(&t.thread_id)),
                        self.transcript.get(&r.id).map(|t| t.thread_id.clone()),
                    ),
                    "owner_request" | "requests" => (
                        None,
                        self.requests
                            .get(&r.id)
                            .and_then(|req| self.agent_mission(&req.source_id)),
                        None,
                    ),
                    "finding" | "findings" => (
                        None,
                        self.findings
                            .get(&r.id)
                            .and_then(|f| self.node_mission(&f.lane_id)),
                        None,
                    ),
                    "pull_request" | "prs" => (
                        None,
                        self.prs
                            .get(&r.id)
                            .filter(|pr| !pr.lane_id.is_empty())
                            .and_then(|pr| self.node_mission(&pr.lane_id)),
                        None,
                    ),
                    "scheduled_tasks" => (
                        self.scheduled_tasks
                            .get(&r.id)
                            .and_then(|task| non_empty(&task.project_id)),
                        None,
                        None,
                    ),
                    _ => (None, None, None),
                };
                (collection_of_kind(&r.kind), proj, miss, thread)
            }
        };
        let project_id = project_id.or_else(|| {
            mission_id
                .as_deref()
                .and_then(|mission_id| self.mission_project(mission_id))
        });
        EventScope {
            collection,
            project_id,
            mission_id,
            thread_id,
        }
    }

    /// Appends one event at the next cursor and delivers it to every matching live interest in order.
    pub fn emit(&mut self, change: Change) -> u64 {
        let scope = self.scope_of(&change);
        self.emit_with_scope(change, scope)
    }

    pub(crate) fn emit_with_scope(&mut self, change: Change, scope: EventScope) -> u64 {
        self.head += 1;
        let cursor = self.head;
        let event_request_id = match &change {
            Change::Receipt(r) if !r.client_request_id.is_empty() => {
                Some(r.client_request_id.clone())
            }
            _ => self.request_id.clone(),
        };
        let event = v1::Event {
            event_id: format!("{}:{cursor}", self.epoch),
            client_request_id: event_request_id,
            change: Some(change),
        };
        let logged = Logged {
            cursor,
            event,
            scope,
        };
        self.deliver(&logged);
        self.log.push_back(logged);
        while self.log.len() > LOG_RETENTION {
            if let Some(dropped) = self.log.pop_front() {
                self.log_floor = dropped.cursor;
            }
        }
        cursor
    }

    pub(crate) fn settle_receipt(&mut self, device_id: &str, mut receipt: v1::Receipt) {
        if receipt.client_request_id.is_empty() {
            return;
        }
        let cursor = self.head + 1;
        receipt.committed_at = Some(self.cursor(cursor));
        let key = super::super::receipt_key(device_id, &receipt.client_request_id);
        if let Some(stored) = self.receipts.get_mut(&key) {
            stored.receipt = receipt.clone();
        }
        self.emit(Change::Receipt(receipt));
    }

    fn deliver(&mut self, logged: &Logged) {
        for session in &mut self.sessions {
            if session.closed {
                continue;
            }
            for (interest_id, interest) in &mut session.interests {
                if !interest.matches(&logged.scope) {
                    continue;
                }
                if let Some(from) = interest.overflow_from {
                    let gap = frame_gap(
                        interest_id,
                        interest.generation,
                        from,
                        logged.cursor,
                        "overflow",
                    );
                    match session.tx.try_send(Ok(gap)) {
                        Ok(()) => interest.overflow_from = None,
                        Err(mpsc::error::TrySendError::Full(_)) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => session.closed = true,
                    }
                    continue;
                }
                let delta = v1::ServerFrame {
                    frame: Some(Frame::Delta(v1::DeltaFrame {
                        cursor: logged.cursor,
                        interest_id: interest_id.clone(),
                        generation: interest.generation,
                        event: Some(logged.event.clone()),
                    })),
                };
                match session.tx.try_send(Ok(delta)) {
                    Ok(()) => interest.last_sent = logged.cursor,
                    Err(mpsc::error::TrySendError::Full(_)) => {
                        interest.overflow_from = Some(interest.last_sent);
                    }
                    Err(mpsc::error::TrySendError::Closed(_)) => session.closed = true,
                }
            }
        }
        self.sessions.retain(|s| !s.closed);
    }
}
