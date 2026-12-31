//! Command palette section and search-hit entries.

use std::collections::HashMap;

use gpui::SharedString;

use crate::v1;
use akort_ui_kit::shortcuts::{chord, shift_chord};
use akort_ui_kit::theme::{self, AgentState};
use akort_ui_session::session::DesktopSession;
use akort_ui_session::thread_recency::{Recency, cached_thread_recency};

use super::{
    PaletteAction, PaletteEntry, PaletteProjectIcon, active_context_thread_id, active_scope,
    capitalize_role, project_display_name,
};

fn request_title(req: &v1::OwnerRequest) -> String {
    match req.body.as_ref() {
        Some(v1::owner_request::Body::Decision(d)) => d.question.clone(),
        Some(v1::owner_request::Body::Escalation(e)) => e.question.clone(),
        Some(v1::owner_request::Body::Grant(g)) => {
            if g.reason.is_empty() {
                format!("Grant write access on {}", g.repo_id)
            } else {
                g.reason.clone()
            }
        }
        Some(v1::owner_request::Body::Approval(a)) => a.summary.clone(),
        Some(v1::owner_request::Body::FailedCi(c)) => {
            format!("CI check failed: {}", c.check_name)
        }
        Some(v1::owner_request::Body::ModelApproval(m)) => {
            let binding = m.binding.clone().unwrap_or_default();
            format!(
                "Allow {} ({})",
                binding.selected_model, binding.reasoning_effort
            )
        }
        Some(v1::owner_request::Body::BrowserOrigin(b)) => b.summary.clone(),
        Some(v1::owner_request::Body::ActionPrompt(prompt)) => prompt.title.clone(),
        None => "Pending owner request".to_owned(),
    }
}

pub fn build_palette_sections(
    session: &DesktopSession,
) -> (Vec<(String, Vec<PaletteEntry>, bool)>, u64) {
    let (scope, needle) = active_scope(&session.command_palette_query);
    let needle_lower = needle.to_ascii_lowercase();
    let matches_query =
        |text: &str| needle_lower.is_empty() || text.to_ascii_lowercase().contains(&needle_lower);

    let mut active_agents: Vec<&v1::Agent> = session
        .snapshot
        .agents
        .values()
        .filter(|a| {
            matches!(
                DesktopSession::agent_state(a),
                Some(AgentState::Running | AgentState::Waiting | AgentState::NeedsYou)
            )
        })
        .collect();
    active_agents.sort_by(|a, b| {
        let rank = |st: Option<AgentState>| match st {
            Some(AgentState::NeedsYou) => 0u8,
            Some(AgentState::Running) => 1,
            Some(AgentState::Waiting) => 2,
            _ => 3,
        };
        rank(DesktopSession::agent_state(a))
            .cmp(&rank(DesktopSession::agent_state(b)))
            .then_with(|| a.title.cmp(&b.title))
    });

    let project_labels: HashMap<String, String> = session
        .all_projects()
        .into_iter()
        .filter_map(|p| {
            let id = p.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
            if id.is_empty() {
                return None;
            }
            let name = if p.name.trim().is_empty() {
                project_display_name(&id)
            } else {
                p.name.trim().to_owned()
            };
            Some((id, name))
        })
        .collect();
    let resolve_project_label = |project_id: &str| -> String {
        project_labels
            .get(project_id)
            .cloned()
            .unwrap_or_else(|| project_display_name(project_id))
    };

    let running_count = session
        .active_mission()
        .and_then(|m| m.counts)
        .map_or(active_agents.len() as u64, |c| c.running);
    let active_project_label = session
        .active_mission()
        .map(|m| resolve_project_label(&m.project_id))
        .unwrap_or_else(|| "Workspace".to_owned());
    let thread_breadcrumb = session.active_mission().map_or_else(
        || active_project_label.clone(),
        |m| format!("{active_project_label} · {}", m.title),
    );

    let mut sections: Vec<(String, Vec<PaletteEntry>, bool)> = Vec::new();
    let mut seen_actions: Vec<PaletteAction> = Vec::new();

    if scope.is_none() || scope == Some("t:") {
        let recency = cached_thread_recency(&session.snapshot);
        let mut threads: Vec<(&String, &v1::Mission, Recency)> = session
            .snapshot
            .missions
            .iter()
            .filter(|(_, m)| !m.archived)
            .map(|(id, m)| (id, m, recency.get(id).copied().unwrap_or_default()))
            .collect();
        threads.sort_by(|(a_id, a_m, a_ts), (b_id, b_m, b_ts)| {
            b_ts.cmp(a_ts)
                .then_with(|| {
                    (b_id.as_str() == session.active_mission_id)
                        .cmp(&(a_id.as_str() == session.active_mission_id))
                })
                .then_with(|| a_m.title.cmp(&b_m.title))
                .then_with(|| a_id.cmp(b_id))
        });

        let mut thread_entries = Vec::new();
        for (id, thread, _) in threads
            .into_iter()
            .filter(|(_, t, _)| {
                matches_query(&t.title) || matches_query(&resolve_project_label(&t.project_id))
            })
            .take(if scope == Some("t:") { 6 } else { 2 })
        {
            let proj = resolve_project_label(&thread.project_id);
            let action = PaletteAction::SelectThread(id.clone());
            seen_actions.push(action.clone());
            thread_entries.push(PaletteEntry {
                id: format!("palette-thread-{id}"),
                icon: "layers",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: thread.title.clone(),
                status: None,
                shortcut: None,
                metric: "Thread".to_owned(),
                breadcrumb: format!("{proj} · {}", thread.title),
                action,
            });
        }
        if !thread_entries.is_empty() {
            let label = if scope == Some("t:") {
                "THREADS".to_owned()
            } else {
                "RECENT".to_owned()
            };
            sections.push((label, thread_entries, false));
        }
    }

    if scope.is_none() {
        let mut needs_entries = Vec::new();
        for req in session.snapshot.open_requests().into_iter().take(6) {
            let title = request_title(req);
            let source = session.snapshot.needs_you_source(req);
            let agent_name = source.agent_title.unwrap_or("Agent");
            let thread_name = source.mission_title.unwrap_or("Thread");
            if !matches_query(&title) && !matches_query(agent_name) && !matches_query("needs you") {
                continue;
            }
            let req_id = req
                .r#ref
                .as_ref()
                .map_or_else(|| req.source_id.clone(), |r| r.id.clone());
            needs_entries.push(PaletteEntry {
                id: format!("palette-needs-{req_id}"),
                icon: "inbox",
                icon_color: AgentState::NeedsYou.color(),
                project_icon: None,
                title,
                status: Some(AgentState::NeedsYou),
                shortcut: None,
                metric: if req.blocking {
                    "Blocking".to_owned()
                } else {
                    "Needs you".to_owned()
                },
                breadcrumb: format!("{thread_name} · {agent_name}"),
                action: PaletteAction::OpenNeedsYou,
            });
            if needs_entries.len() >= 2 {
                break;
            }
        }
        if !needs_entries.is_empty() {
            sections.push(("NEEDS YOU".to_owned(), needs_entries, false));
        }
    }

    if scope.is_none() || scope == Some("@") {
        let mut agent_entries = Vec::new();
        for agent in active_agents
            .iter()
            .copied()
            .filter(|a| matches_query(&a.title) || matches_query(&a.role_key))
            .take(if scope == Some("@") { 6 } else { 2 })
        {
            let id = agent
                .r#ref
                .as_ref()
                .map_or_else(|| agent.title.clone(), |r| r.id.clone());
            let state = DesktopSession::agent_state(agent).unwrap_or(AgentState::Running);
            let role_label = capitalize_role(&agent.role_key);
            let parent_crumb = agent
                .parent_id
                .as_deref()
                .and_then(|pid| session.agent(pid))
                .map(|p| format!("{} · {role_label}", p.title))
                .unwrap_or_else(|| format!("{thread_breadcrumb} · {role_label}"));
            let action = PaletteAction::OpenAgentInline(id.clone());
            seen_actions.push(action.clone());
            agent_entries.push(PaletteEntry {
                id: format!("palette-agent-{id}"),
                icon: theme::role_icon_name(&agent.role_key),
                icon_color: theme::BODY,
                project_icon: None,
                title: agent.title.clone(),
                status: Some(state),
                shortcut: None,
                metric: role_label,
                breadcrumb: parent_crumb,
                action,
            });
        }
        if !agent_entries.is_empty() {
            sections.push((
                format!("ACTIVE AGENTS · {running_count}"),
                agent_entries,
                true,
            ));
        }
    }

    if scope.is_none() || scope == Some("#") {
        let mut prs: Vec<(&String, &v1::PullRequest)> = session.snapshot.prs.iter().collect();
        prs.sort_by(|(_, a), (_, b)| {
            (b.unresolved_count > 0)
                .cmp(&(a.unresolved_count > 0))
                .then_with(|| b.watched.cmp(&a.watched))
                .then_with(|| b.number.cmp(&a.number))
        });
        let mut pr_entries = Vec::new();
        for (id, pr) in prs {
            let label = format!("#{} {}", pr.number, pr.branch);
            if !matches_query(&label) && !matches_query(&pr.repo_id) && !matches_query("pr") {
                continue;
            }
            let action = PaletteAction::OpenPr(id.clone());
            seen_actions.push(action.clone());
            pr_entries.push(PaletteEntry {
                id: format!("palette-pr-{id}"),
                icon: "git-pull-request",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: label,
                status: None,
                shortcut: None,
                metric: pr.head_sha.clone(),
                breadcrumb: format!("{} · Pull request", pr.repo_id),
                action,
            });
            if pr_entries.len() >= if scope == Some("#") { 6 } else { 2 } {
                break;
            }
        }
        if !pr_entries.is_empty() || scope == Some("#") {
            sections.push(("PRS".to_owned(), pr_entries, false));
        }
    }

    if scope == Some("~") {
        let mut harness_entries = Vec::new();
        for (id, account) in session.snapshot.accounts.iter().take(6) {
            let label = format!("{} · {}", account.harness_key, account.label);
            if !matches_query(&label) {
                continue;
            }
            let pins = session.snapshot.pins_on(id);
            harness_entries.push(PaletteEntry {
                id: format!("palette-harness-{id}"),
                icon: "cpu",
                icon_color: theme::MUTED,
                project_icon: None,
                title: label,
                status: None,
                shortcut: None,
                metric: format!("{pins} pins"),
                breadcrumb: "Settings / Accounts".to_owned(),
                action: PaletteAction::OpenAccount(id.clone()),
            });
        }
        sections.push(("HARNESSES".to_owned(), harness_entries, false));
    }

    if scope.is_none() && !needle_lower.is_empty() {
        let mut matched_projects: Vec<(bool, String, String, u64, v1::Project)> = session
            .all_projects()
            .into_iter()
            .filter_map(|project| {
                let r = project.r#ref.as_ref()?;
                let pid = r.id.trim().to_owned();
                if pid.is_empty() {
                    return None;
                }
                let title = if project.name.trim().is_empty() {
                    project_display_name(&pid)
                } else {
                    project.name.trim().to_owned()
                };
                if !matches_query(&title) && !matches_query(&pid) {
                    return None;
                }
                let archived = project.settings.as_ref().is_some_and(|s| s.archived);
                Some((archived, title, pid, r.revision, project))
            })
            .collect();
        matched_projects.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        let mut proj_entries = Vec::new();
        for (archived, title, pid, revision, project) in matched_projects {
            let first_thread = session
                .snapshot
                .missions
                .iter()
                .find(|(_, m)| !m.archived && m.project_id == pid)
                .map(|(id, _)| id.clone());
            let action = if archived {
                PaletteAction::OpenProjectSettings(pid.clone())
            } else {
                first_thread
                    .map(PaletteAction::SelectThread)
                    .unwrap_or_else(|| PaletteAction::OpenNewThreadForProject(pid.clone()))
            };
            if seen_actions.contains(&action) {
                continue;
            }
            seen_actions.push(action.clone());
            proj_entries.push(PaletteEntry {
                id: format!("palette-project-{pid}"),
                icon: "folder",
                icon_color: theme::ACCENT,
                project_icon: Some(PaletteProjectIcon {
                    id: pid.clone(),
                    name: title.clone(),
                    settings: project.settings.clone(),
                    revision,
                }),
                title,
                status: None,
                shortcut: None,
                metric: if archived {
                    "Archived".to_owned()
                } else {
                    "Project".to_owned()
                },
                breadcrumb: if archived {
                    format!("{pid} · Archived")
                } else {
                    pid
                },
                action,
            });
            if proj_entries.len() >= 4 {
                break;
            }
        }
        if !proj_entries.is_empty() {
            sections.push(("PROJECTS".to_owned(), proj_entries, false));
        }

        let mut sched_tasks: Vec<&v1::ScheduledTask> =
            session.snapshot.scheduled_tasks.values().collect();
        sched_tasks.sort_by_key(|t| (!t.enabled, t.title.to_lowercase(), t.id.clone()));
        let mut sched_entries = Vec::new();
        for task in sched_tasks {
            let summary =
                akort_ui_session::schedule_form::format_trigger_summary(task.trigger.as_ref());
            if !matches_query(&task.title)
                && !matches_query(&task.prompt)
                && !matches_query(&summary)
            {
                continue;
            }
            let action = PaletteAction::SelectSchedule(task.id.clone());
            if seen_actions.contains(&action) {
                continue;
            }
            seen_actions.push(action.clone());
            let status_label = akort_ui_session::schedule_form::schedule_status(task)
                .spec()
                .0;
            sched_entries.push(PaletteEntry {
                id: format!("palette-schedule-{}", task.id),
                icon: "clock",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: task.title.clone(),
                status: None,
                shortcut: None,
                metric: status_label.to_owned(),
                breadcrumb: summary,
                action,
            });
            if sched_entries.len() >= 4 {
                break;
            }
        }
        if !sched_entries.is_empty() {
            sections.push(("SCHEDULES".to_owned(), sched_entries, false));
        }
    }

    if scope.is_none() || scope == Some("d:") {
        let mut doc_entries = Vec::new();
        for (idx, hit) in session.palette_doc_hits.iter().take(6).enumerate() {
            let title = if hit.heading.trim().is_empty() {
                hit.rel_path.clone()
            } else {
                format!("{} · {}", hit.heading, hit.rel_path)
            };
            let breadcrumb = if hit.snippet.trim().is_empty() {
                hit.rel_path.clone()
            } else {
                hit.snippet.trim().to_owned()
            };
            doc_entries.push(PaletteEntry {
                id: format!("palette-doc-{idx}-{}-{}", hit.doc_id, hit.heading),
                icon: "file-text",
                icon_color: theme::ACCENT,
                project_icon: None,
                title,
                status: None,
                shortcut: None,
                metric: "Doc".to_owned(),
                breadcrumb,
                action: PaletteAction::OpenDocs,
            });
        }
        if scope == Some("d:") && doc_entries.is_empty() {
            doc_entries.push(PaletteEntry {
                id: "palette-doc-open".to_owned(),
                icon: "file-text",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Open Docs".to_owned(),
                status: None,
                shortcut: Some(shift_chord("D")),
                metric: "Docs".to_owned(),
                breadcrumb: "Subsystem docs and review guides".to_owned(),
                action: PaletteAction::OpenDocs,
            });
        }
        if !doc_entries.is_empty() {
            sections.push(("DOCS".to_owned(), doc_entries, false));
        }
    }

    if !needle_lower.is_empty() && scope != Some("d:") {
        let mut search_entries = Vec::new();
        for hit in &session.palette_search_hits {
            if let Some(entry) = palette_entry_from_search_hit(hit, &seen_actions) {
                seen_actions.push(entry.action.clone());
                search_entries.push(entry);
                if search_entries.len() >= 6 {
                    break;
                }
            }
        }
        if !search_entries.is_empty() {
            sections.push(("SEARCH".to_owned(), search_entries, false));
        }
    }

    if scope.is_none() || scope == Some(">") {
        let pause_label = if session.is_paused() {
            "Resume thread"
        } else {
            "Pause thread"
        };
        let mut cmd_entries = Vec::new();
        if matches_query("New thread") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-new-thread".to_owned(),
                icon: "plus",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "New thread".to_owned(),
                status: None,
                shortcut: Some(chord("N")),
                metric: "Thread".to_owned(),
                breadcrumb: "Start a new thread in a worktree or branch".to_owned(),
                action: PaletteAction::OpenNewThread,
            });
        }
        if matches_query("New project") || matches_query("create project") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-new-project".to_owned(),
                icon: "folder",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "New project".to_owned(),
                status: None,
                shortcut: None,
                metric: "Project".to_owned(),
                breadcrumb: "Bind a local repository or workspace".to_owned(),
                action: PaletteAction::OpenCreateProject,
            });
        }
        if matches_query("Docs") || matches_query("documentation") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-docs".to_owned(),
                icon: "file-text",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Docs".to_owned(),
                status: None,
                shortcut: Some(shift_chord("D")),
                metric: "Docs".to_owned(),
                breadcrumb: "Subsystem map and review guides".to_owned(),
                action: PaletteAction::OpenDocs,
            });
        }
        if matches_query("Open Schedules")
            || matches_query("schedules")
            || matches_query("cron")
            || matches_query("timer")
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-open-schedules".to_owned(),
                icon: "clock",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Open Schedules".to_owned(),
                status: None,
                shortcut: Some(shift_chord("S")),
                metric: "Schedules".to_owned(),
                breadcrumb: "View and manage recurring and one-shot tasks".to_owned(),
                action: PaletteAction::OpenSchedules,
            });
        }
        if matches_query("New Schedule")
            || matches_query("create schedule")
            || matches_query("schedule task")
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-new-schedule".to_owned(),
                icon: "clock",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "New Schedule".to_owned(),
                status: None,
                shortcut: None,
                metric: "Schedules".to_owned(),
                breadcrumb: "Create a recurring or one-shot scheduled task".to_owned(),
                action: PaletteAction::NewSchedule,
            });
        }
        if matches_query("Import existing work") || matches_query("import wizard") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-import".to_owned(),
                icon: "archive",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Import existing work".to_owned(),
                status: None,
                shortcut: Some(shift_chord("I")),
                metric: "Import".to_owned(),
                breadcrumb: "Preview, stage, and commit imported sessions".to_owned(),
                action: PaletteAction::OpenImportModal,
            });
        }
        if matches_query("Design Inspector") || matches_query("design gate") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-design-inspector".to_owned(),
                icon: "drafting-compass",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Design Inspector".to_owned(),
                status: None,
                shortcut: Some(shift_chord("E")),
                metric: "Design".to_owned(),
                breadcrumb: "Inspect artifacts, layers, and design gates".to_owned(),
                action: PaletteAction::OpenDesignInspector,
            });
        }
        if matches_query("Switch model / hand off") || matches_query("route picker") {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-switch-model".to_owned(),
                icon: "arrow-left-right",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Switch model / hand off".to_owned(),
                status: None,
                shortcut: Some(chord("M")),
                metric: "Handoff".to_owned(),
                breadcrumb: "Context handoff · Switch model, harness, or account".to_owned(),
                action: PaletteAction::OpenRoutePicker,
            });
        }
        if matches_query(pause_label) || matches_query("pause tree") || matches_query("resume tree")
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-pause-tree".to_owned(),
                icon: if session.is_paused() { "play" } else { "pause" },
                icon_color: theme::MUTED,
                project_icon: None,
                title: pause_label.to_owned(),
                status: None,
                shortcut: Some(shift_chord("P")),
                metric: "Thread".to_owned(),
                breadcrumb: thread_breadcrumb.clone(),
                action: PaletteAction::TogglePauseTree,
            });
        }
        if session.active_mission().is_some()
            && (matches_query("Regenerate title") || matches_query("auto title"))
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-regenerate-title".to_owned(),
                icon: "rotate-cw",
                icon_color: theme::ACCENT,
                project_icon: None,
                title: "Regenerate title".to_owned(),
                status: None,
                shortcut: None,
                metric: "Thread".to_owned(),
                breadcrumb: format!("{thread_breadcrumb} · Auto-generate title"),
                action: PaletteAction::RegenerateMissionTitle,
            });
        }
        if active_context_thread_id(session).is_some()
            && (matches_query("Clear context")
                || matches_query("/clear")
                || matches_query("fresh session"))
        {
            cmd_entries.push(PaletteEntry {
                id: "palette-cmd-clear-context".to_owned(),
                icon: "rotate-ccw",
                icon_color: theme::MUTED,
                project_icon: None,
                title: "Clear context".to_owned(),
                status: None,
                shortcut: None,
                metric: "Thread".to_owned(),
                breadcrumb: akort_chat_ux::CONTEXT_CLEARED_MARKER_LABEL.to_owned(),
                action: PaletteAction::ClearContext,
            });
        }
        if !cmd_entries.is_empty() || scope == Some(">") {
            sections.push(("COMMANDS".to_owned(), cmd_entries, false));
        }
    }

    (sections, running_count)
}

fn palette_entry_from_search_hit(
    hit: &v1::SearchHit,
    seen_actions: &[PaletteAction],
) -> Option<PaletteEntry> {
    let kind = hit
        .kind
        .and_then(|raw| v1::SearchKind::try_from(raw).ok())?;
    let ref_id = hit.r#ref.as_ref().map(|r| r.id.clone()).unwrap_or_default();
    let (icon, icon_color, metric, action) = match kind {
        v1::SearchKind::Mission => (
            "layers",
            theme::ACCENT,
            "Thread",
            PaletteAction::SelectThread(ref_id.clone()),
        ),
        v1::SearchKind::Agent => (
            hit.role_key.as_deref().map_or("cpu", theme::role_icon_name),
            theme::BODY,
            "Agent",
            PaletteAction::OpenAgentInline(ref_id.clone()),
        ),
        v1::SearchKind::Pr => (
            "git-pull-request",
            theme::ACCENT,
            "PR",
            PaletteAction::OpenPr(ref_id.clone()),
        ),
        v1::SearchKind::Request => (
            "inbox",
            AgentState::NeedsYou.color(),
            "Needs you",
            PaletteAction::OpenNeedsYou,
        ),
        v1::SearchKind::Setting => (
            "settings",
            theme::MUTED,
            "Settings",
            PaletteAction::OpenSettings,
        ),
        v1::SearchKind::Stage => (
            "list-checks",
            theme::MUTED,
            "Stage",
            PaletteAction::OpenDetailsStages,
        ),
        v1::SearchKind::Harness
        | v1::SearchKind::Model
        | v1::SearchKind::Pool
        | v1::SearchKind::Account => (
            "cpu",
            theme::MUTED,
            "Route",
            match kind {
                v1::SearchKind::Harness => PaletteAction::OpenProvider(ref_id.clone()),
                v1::SearchKind::Account => PaletteAction::OpenAccount(ref_id.clone()),
                v1::SearchKind::Model => PaletteAction::OpenModels,
                _ => PaletteAction::OpenAccounts,
            },
        ),
        v1::SearchKind::Command => {
            let action = match ref_id.as_str() {
                "cmd-pause-tree" | "cmd-resume-tree" => PaletteAction::TogglePauseTree,
                "cmd-open-pr" => PaletteAction::OpenPr(String::new()),
                _ => return None,
            };
            ("zap", theme::MUTED, "Command", action)
        }
    };
    if seen_actions.contains(&action) {
        return None;
    }
    let state = AgentState::from_wire(hit.state);
    let title = hit
        .label
        .replace("mission", "thread")
        .replace("Mission", "Thread");
    let breadcrumb = if hit.breadcrumb.trim().is_empty() {
        metric.to_owned()
    } else {
        hit.breadcrumb
            .replace("mission", "thread")
            .replace("Mission", "Thread")
    };
    Some(PaletteEntry {
        id: format!("palette-search-{}-{ref_id}", kind as i32),
        icon,
        icon_color,
        project_icon: None,
        title,
        status: state,
        shortcut: hit.shortcut_key.clone().map(SharedString::from),
        metric: metric.to_owned(),
        breadcrumb,
        action,
    })
}
