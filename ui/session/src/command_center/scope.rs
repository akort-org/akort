//! Which requests a surface lists, and where a request opens.

use std::collections::HashSet;

use gpui::Context;

use crate::session::{
    CommandCenterView, DesktopSession, ManagementView, PanelTab, resolve_agent_route_view,
};
use crate::v1;

#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InboxFilter {
    #[default]
    All,
    Blocking,
    Approvals,
    Ci,
}

impl InboxFilter {
    pub const ALL: [InboxFilter; 4] = [
        InboxFilter::All,
        InboxFilter::Blocking,
        InboxFilter::Approvals,
        InboxFilter::Ci,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Blocking => "Blocking",
            Self::Approvals => "Approvals",
            Self::Ci => "CI",
        }
    }

    /// Resolved approvals and connected browser tabs belong to these filters.
    pub const fn shows_history(self) -> bool {
        matches!(self, Self::All | Self::Approvals)
    }

    pub fn matches(self, req: &v1::OwnerRequest) -> bool {
        match self {
            Self::All => true,
            Self::Blocking => req.blocking,
            Self::Approvals => request_matches_approvals_filter(req),
            Self::Ci => matches!(req.body, Some(v1::owner_request::Body::FailedCi(_))),
        }
    }
}

pub fn request_matches_approvals_filter(req: &v1::OwnerRequest) -> bool {
    matches!(
        req.body,
        Some(
            v1::owner_request::Body::Approval(_)
                | v1::owner_request::Body::Grant(_)
                | v1::owner_request::Body::ModelApproval(_)
                | v1::owner_request::Body::BrowserOrigin(_)
        )
    )
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum NeedsScope {
    All,
    Project(String),
    Thread(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TabScope {
    ThisThread,
    AllThreads,
}

pub const TAB_SCOPE: TabScope = TabScope::ThisThread;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RequestPlace {
    Page,
    ThreadTab(String),
}

/// A request that its inbox shows and chooses when it draws next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reveal {
    pub request_id: String,
    /// The only inbox that may use it.
    pub place: RequestPlace,
}

pub(crate) fn request_id(request: &v1::OwnerRequest) -> &str {
    request.r#ref.as_ref().map_or("", |r| r.id.as_str())
}

/// Paused leads count until their batch is dismissed or resolved. A seen banner is only hidden.
pub(super) fn has_paused_leads(session: &DesktopSession) -> bool {
    session.snapshot.recovery_batches.values().any(|batch| {
        batch.unresolved_count > 0
            && !session
                .snapshot
                .dismissed_recoveries
                .contains(&batch.recovery_id)
    })
}

fn request_matches_scope(
    session: &DesktopSession,
    request: &v1::OwnerRequest,
    scope: &NeedsScope,
) -> bool {
    match scope {
        NeedsScope::All => true,
        NeedsScope::Project(project_id) => {
            let target = project_id.trim();
            !target.is_empty()
                && session
                    .snapshot
                    .needs_you_source(request)
                    .mission_id
                    .and_then(|id| session.snapshot.missions.get(id))
                    .is_some_and(|mission| mission.project_id.trim() == target)
        }
        NeedsScope::Thread(mission_id) => {
            !mission_id.is_empty()
                && session.snapshot.needs_you_source(request).mission_id
                    == Some(mission_id.as_str())
        }
    }
}

fn agent_matches_scope(session: &DesktopSession, agent_id: &str, scope: &NeedsScope) -> bool {
    match scope {
        NeedsScope::All => true,
        NeedsScope::Project(project_id) => {
            let target = project_id.trim();
            !target.is_empty()
                && session
                    .snapshot
                    .agent_mission(agent_id)
                    .and_then(|mid| session.snapshot.missions.get(&mid))
                    .is_some_and(|mission| mission.project_id.trim() == target)
        }
        NeedsScope::Thread(mission_id) => {
            !mission_id.is_empty()
                && session.snapshot.agent_mission(agent_id).as_deref() == Some(mission_id.as_str())
        }
    }
}

impl DesktopSession {
    /// What the surface on screen lists. On the page: the project filter. In the tab: `TAB_SCOPE`.
    pub fn needs_scope(&self) -> NeedsScope {
        if self.visible_management() == Some(ManagementView::Home) {
            self.page_needs_scope()
        } else {
            self.tab_needs_scope()
        }
    }

    pub fn page_needs_scope(&self) -> NeedsScope {
        match self
            .center
            .project
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
        {
            Some(project_id) => NeedsScope::Project(project_id.to_owned()),
            None => NeedsScope::All,
        }
    }

    pub fn tab_needs_scope(&self) -> NeedsScope {
        match TAB_SCOPE {
            TabScope::ThisThread => NeedsScope::Thread(self.active_mission_id.clone()),
            TabScope::AllThreads => NeedsScope::All,
        }
    }

    pub fn requests_in(&self, scope: &NeedsScope) -> Vec<&v1::OwnerRequest> {
        self.owner_requests()
            .into_iter()
            .filter(|request| request_matches_scope(self, request, scope))
            .collect()
    }

    pub fn request_in_scope(&self, request: &v1::OwnerRequest, scope: &NeedsScope) -> bool {
        request_matches_scope(self, request, scope)
    }

    pub fn request_id_in_scope(&self, req_id: &str, scope: &NeedsScope) -> bool {
        match scope {
            NeedsScope::All => true,
            NeedsScope::Project(_) | NeedsScope::Thread(_) => self
                .snapshot
                .requests
                .get(req_id)
                .is_some_and(|req| request_matches_scope(self, req, scope)),
        }
    }

    /// Open requests in the active Needs you scope that match `center.inbox_filter`.
    pub fn inbox_requests(&self) -> Vec<&v1::OwnerRequest> {
        let filter = self.center.inbox_filter;
        self.requests_in(&self.needs_scope())
            .into_iter()
            .filter(|request| filter.matches(request))
            .collect()
    }

    pub fn set_inbox_filter(&mut self, filter: InboxFilter, cx: &mut Context<Self>) {
        if self.center.inbox_filter != filter {
            self.center.inbox_filter = filter;
            cx.notify();
        }
    }

    /// Agents on a fallback route within `scope`, excluding any that already have an open request.
    pub fn failback_agents_in(&self, scope: &NeedsScope) -> Vec<String> {
        let open = self.requests_in(scope);
        let sources: HashSet<&str> = open.iter().map(|req| req.source_id.as_str()).collect();
        self.snapshot
            .agents
            .keys()
            .filter(|id| {
                !sources.contains(id.as_str())
                    && resolve_agent_route_view(&self.snapshot, id).can_switch_back
                    && agent_matches_scope(self, id, scope)
            })
            .cloned()
            .collect()
    }

    /// `ThreadTab` only when the request names a loaded, non-archived thread; otherwise `Page`.
    pub fn request_place(&self, request_id: &str) -> RequestPlace {
        let Some(request) = self
            .owner_requests()
            .into_iter()
            .find(|req| self::request_id(req) == request_id)
            .or_else(|| self.snapshot.requests.get(request_id))
        else {
            return RequestPlace::Page;
        };
        let Some(mission_id) = self.snapshot.needs_you_source(request).mission_id else {
            return RequestPlace::Page;
        };
        match self.snapshot.missions.get(mission_id) {
            Some(mission) if !mission.archived => RequestPlace::ThreadTab(mission_id.to_owned()),
            _ => RequestPlace::Page,
        }
    }

    pub fn open_request(&mut self, request_id: &str, cx: &mut Context<Self>) {
        let Some(request) = self
            .owner_requests()
            .into_iter()
            .find(|req| self::request_id(req) == request_id)
        else {
            self.push_error_toast("Request is no longer available", None, cx);
            return;
        };
        let clear_project = self.center.project.as_ref().is_some_and(|project_id| {
            !request_matches_scope(self, request, &NeedsScope::Project(project_id.clone()))
        });
        let clear_inbox_filter = !self.center.inbox_filter.matches(request);
        let place = self.request_place(request_id);
        self.center.drawer_open = false;
        if clear_inbox_filter {
            self.center.inbox_filter = InboxFilter::All;
        }
        match place.clone() {
            RequestPlace::Page => {
                if clear_project {
                    self.center.project = None;
                }
                self.open_command_center(CommandCenterView::NeedsYou, cx);
            }
            RequestPlace::ThreadTab(mission_id) => {
                if self.active_mission_id != mission_id {
                    self.select_mission(mission_id, cx);
                }
                self.set_tab(PanelTab::NeedsYou, cx);
            }
        }
        self.center.reveal_request = Some(Reveal {
            request_id: request_id.to_owned(),
            place,
        });
    }

    /// The request to reveal, while the inbox it is meant for is the one shown.
    pub fn pending_reveal(&self) -> Option<&str> {
        let reveal = self.center.reveal_request.as_ref()?;
        self.shows_inbox_of(reveal)
            .then_some(reveal.request_id.as_str())
    }

    fn shows_inbox_of(&self, reveal: &Reveal) -> bool {
        match &reveal.place {
            RequestPlace::Page => {
                let request = self.snapshot.requests.get(&reveal.request_id);
                self.visible_management() == Some(ManagementView::Home)
                    && self.center.view == CommandCenterView::NeedsYou
                    && request.is_none_or(|r| self.request_in_scope(r, &self.page_needs_scope()))
            }
            RequestPlace::ThreadTab(mission_id) => {
                !self.full_page_open()
                    && !self.panel_collapsed
                    && self.inline_agent.is_none()
                    && self.active_tab == PanelTab::NeedsYou
                    && self.active_mission_id == *mission_id
            }
        }
    }

    /// Runs with every change of state, so that a reveal never waits for a later visit.
    pub(crate) fn drop_left_reveal(&mut self) {
        if self.center.reveal_request.is_some() && self.pending_reveal().is_none() {
            self.center.reveal_request = None;
        }
    }

    pub fn take_reveal_request(&mut self) -> Option<String> {
        self.drop_left_reveal();
        let reveal = self.center.reveal_request.take()?;
        Some(reveal.request_id)
    }
}

pub fn needs_count(session: &DesktopSession, scope: &NeedsScope) -> usize {
    let requests = session.requests_in(scope).len();
    let recovery = usize::from(*scope == NeedsScope::All && has_paused_leads(session));
    requests.saturating_add(recovery)
}

pub fn trigger_needs_count(session: &DesktopSession) -> usize {
    needs_count(session, &NeedsScope::All)
}

pub fn sidebar_needs_count(session: &DesktopSession) -> usize {
    needs_count(session, &NeedsScope::All)
}

pub fn page_needs_count(session: &DesktopSession) -> usize {
    needs_count(session, &session.page_needs_scope())
}

pub fn tab_needs_count(session: &DesktopSession) -> usize {
    needs_count(session, &session.tab_needs_scope())
}
