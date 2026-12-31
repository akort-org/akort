//! The Needs you section: requests and paused leads.

use std::collections::BTreeSet;

use crate::command_center::NeedsKey;
use crate::command_center::scope::{NeedsScope, request_id};
use crate::session::{CommandCenterView, DesktopSession, ManagementView};
use crate::v1;
use crate::v1::owner_request::Body;
use crate::v1::prompt_action::Behavior;

#[cfg(test)]
mod tests;

pub const DRAWER_NEEDS_LIMIT: usize = 3;

impl DesktopSession {
    /// Ids of the requests and recovery batches drawn in the drawer or on the page.
    pub fn listed_requests(&self) -> BTreeSet<String> {
        if self.center.drawer_open {
            return ids_of(items(self, &NeedsScope::All, DRAWER_NEEDS_LIMIT));
        }
        if self.visible_management() != Some(ManagementView::Home) {
            return BTreeSet::new();
        }
        let scope = self.page_needs_scope();
        let mut listed = match self.center.view {
            CommandCenterView::Overview => ids_of(items(self, &scope, OVERVIEW_NEEDS)),
            CommandCenterView::NeedsYou => {
                let requests = self.inbox_requests().into_iter();
                let batch = (scope == NeedsScope::All)
                    .then(|| self.snapshot.recovery_banner())
                    .flatten();
                requests
                    .map(|request| request_id(request).to_owned())
                    .chain(batch.map(|batch| batch.recovery_id))
                    .collect()
            }
            CommandCenterView::Ongoing | CommandCenterView::Recent => BTreeSet::new(),
        };
        // A card can be listed and not built; only a page that has just opened gets the benefit of the doubt.
        match self.drawn_requests() {
            Some(drawn) => listed.retain(|id| drawn.contains(id)),
            None if self.has_drawn_report() => listed.clear(),
            None => {}
        }
        listed
    }

    /// Whether `request_id` (a request or recovery batch id) is drawn in the drawer or on the page.
    pub fn request_is_listed(&self, request_id: &str) -> bool {
        !request_id.is_empty() && self.listed_requests().contains(request_id)
    }
}

fn ids_of(needs: NeedsView) -> BTreeSet<String> {
    let ids = needs.items.into_iter().map(|key| match key {
        NeedsKey::Request(id) | NeedsKey::Recovery(id) => id,
    });
    ids.collect()
}

/// Items of the section that Overview on the page draws.
pub const OVERVIEW_NEEDS: usize = 4;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeedsView {
    pub items: Vec<NeedsKey>,
    pub total: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RequestPrimaryAction {
    DecisionOption { option_key: String, label: String },
    ActionPrompt(v1::PromptAction),
}

impl RequestPrimaryAction {
    pub fn label(&self) -> &str {
        match self {
            Self::DecisionOption { label, .. } => label.as_str(),
            Self::ActionPrompt(action) => action.label.trim(),
        }
    }
}

fn is_open_thread_prompt(
    session: &DesktopSession,
    request: &v1::OwnerRequest,
    surface: v1::PromptSurface,
) -> bool {
    let Some(Body::ActionPrompt(prompt)) = request.body.as_ref() else {
        return false;
    };
    if prompt.surface != Some(surface as i32) {
        return false;
    }
    session
        .snapshot
        .needs_you_source(request)
        .mission_id
        .is_none_or(|id| id == session.active_mission_id)
}

/// Items of the Needs you section for `scope`, truncated to `limit`, with the full count.
pub fn items(session: &DesktopSession, scope: &NeedsScope, limit: usize) -> NeedsView {
    let requests = session.requests_in(scope);
    let recovery_id = (*scope == NeedsScope::All)
        .then(|| {
            session
                .snapshot
                .recovery_banner()
                .map(|banner| banner.recovery_id)
        })
        .flatten();
    let total = requests
        .len()
        .saturating_add(usize::from(recovery_id.is_some()));

    let mut promoted: Vec<String> = Vec::new();
    for surface in [v1::PromptSurface::Modal, v1::PromptSurface::Banner] {
        for req in &requests {
            if !is_open_thread_prompt(session, req, surface) {
                continue;
            }
            let id = request_id(req);
            if !id.is_empty() && !promoted.iter().any(|seen| seen == id) {
                promoted.push(id.to_owned());
            }
        }
    }

    let mut keys = Vec::with_capacity(total.min(limit));
    for id in &promoted {
        if keys.len() >= limit {
            break;
        }
        keys.push(NeedsKey::Request(id.clone()));
    }
    for req in requests {
        if keys.len() >= limit {
            break;
        }
        let id = request_id(req);
        if !promoted.iter().any(|seen| seen == id) {
            keys.push(NeedsKey::Request(id.to_owned()));
        }
    }
    if keys.len() < limit
        && let Some(id) = recovery_id
    {
        keys.push(NeedsKey::Recovery(id));
    }

    NeedsView { items: keys, total }
}

pub fn recommended_decision_option(decision: &v1::DecisionBody) -> Option<&v1::DecisionOption> {
    decision
        .options
        .iter()
        .find(|o| o.recommended && !o.option_key.is_empty() && !o.label.trim().is_empty())
}

fn known_action_style(action: &v1::PromptAction) -> Option<v1::PromptActionStyle> {
    let style = action
        .style
        .and_then(|raw| v1::PromptActionStyle::try_from(raw).ok());
    if style.is_none() {
        tracing::warn!(
            action_id = %action.action_id,
            style = ?action.style,
            "action prompt button has no known style; never confirmed as primary action"
        );
    }
    style
}

/// The unambiguous action the keyboard confirms; never a link, danger, unknown style, or multi-choice.
pub fn primary_resolve_action(prompt: &v1::ActionPromptBody) -> Option<&v1::PromptAction> {
    use v1::PromptActionStyle::{Ghost, Primary, Secondary};
    let mut primaries = Vec::new();
    let mut others = Vec::new();
    for action in &prompt.actions {
        if !matches!(action.behavior, Some(Behavior::Resolve(true))) {
            continue;
        }
        if action.action_id.is_empty() || action.label.trim().is_empty() {
            continue;
        }
        match known_action_style(action) {
            Some(Primary) => primaries.push(action),
            Some(Secondary | Ghost) => others.push(action),
            _ => {}
        }
    }
    match (primaries.as_slice(), others.as_slice()) {
        ([only], _) => Some(*only),
        ([], [only]) => Some(*only),
        _ => None,
    }
}

/// The one safe primary action a compact card or keyboard shortcut may run, if the request has one.
pub fn safe_primary_action(request: &v1::OwnerRequest) -> Option<RequestPrimaryAction> {
    match request.body.as_ref()? {
        Body::Decision(decision) => {
            let option = recommended_decision_option(decision)?;
            Some(RequestPrimaryAction::DecisionOption {
                option_key: option.option_key.clone(),
                label: option.label.trim().to_owned(),
            })
        }
        Body::ActionPrompt(prompt) => primary_resolve_action(prompt)
            .cloned()
            .map(RequestPrimaryAction::ActionPrompt),
        Body::Approval(_)
        | Body::Grant(_)
        | Body::FailedCi(_)
        | Body::Escalation(_)
        | Body::ModelApproval(_)
        | Body::BrowserOrigin(_) => None,
    }
}
