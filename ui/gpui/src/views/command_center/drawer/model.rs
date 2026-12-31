//! What the drawer shows, compared to decide whether it repaints, and the order of its lines.

use std::cell::RefCell;
use std::rc::Rc;

use super::super::rows::{
    DRAWER_MAX_EVENTS, DRAWER_MAX_JOBS, DRAWER_MAX_REQUESTS, DRAWER_MAX_THREADS,
};
use crate::v1;
use akort_ui_session::command_center::recent::RecentInputs;
use akort_ui_session::command_center::{
    Action, EventKey, NeedsKey, NeedsScope, OngoingItem, OngoingKey, RecentFilter, RecentQuery,
    RecentView, RequestPrimaryAction, SECTION_ORDER, Section, needs_items, ongoing, recent,
    safe_primary_action,
};
use akort_ui_session::session::{AnswerNotice, DesktopSession};

#[cfg(test)]
mod tests;

/// A row by what it shows, never by its place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RowKey {
    Need(NeedsKey),
    Ongoing(OngoingKey),
    /// The newest event of a row that folds several.
    Event(EventKey),
}

/// What the first button of a request does now.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RequestStep {
    /// An answer is on its way, so nothing else can be sent.
    Sending,
    CheckAgain,
    SendAgain,
    Answer(RequestPrimaryAction),
    /// Only Review can settle it.
    Review,
}

impl RequestStep {
    pub(crate) fn of(session: &DesktopSession, id: &str, request: &v1::OwnerRequest) -> Self {
        if session.can_check_again(id) {
            Self::CheckAgain
        } else if session.is_answering(id) {
            Self::Sending
        } else if session.can_send_again(id) {
            Self::SendAgain
        } else {
            safe_primary_action(request).map_or(Self::Review, Self::Answer)
        }
    }
}

/// What the first button of a row does, as painted; it runs only while the row still offers exactly this.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Offer {
    Answer {
        request_id: String,
        /// Rises with every change of the question.
        revision: u64,
        step: RequestStep,
    },
    Run(Action),
}

impl Offer {
    pub(crate) fn of_request(
        session: &DesktopSession,
        id: &str,
        request: &v1::OwnerRequest,
    ) -> Option<Self> {
        Self::answer(id, request, RequestStep::of(session, id, request))
    }

    fn answer(id: &str, request: &v1::OwnerRequest, step: RequestStep) -> Option<Self> {
        let does_nothing = matches!(step, RequestStep::Sending | RequestStep::Review);
        (!does_nothing).then(|| Self::Answer {
            request_id: id.to_owned(),
            revision: request.r#ref.as_ref().map_or(0, |r| r.revision),
            step,
        })
    }

    /// `None` for an action that stops or cancels something.
    pub(crate) fn run(action: Option<&Action>) -> Option<Self> {
        action
            .filter(|action| is_safe(action))
            .cloned()
            .map(Self::Run)
    }
}

fn is_safe(action: &Action) -> bool {
    match action {
        Action::Stop(_) | Action::CancelImport(_) | Action::CancelUpdate => false,
        Action::RetryImport(_)
        | Action::StageUpdate(_)
        | Action::OpenUpdates
        | Action::Pause(_)
        | Action::Resume(_)
        | Action::ResumeRecovery(_)
        | Action::RunSchedule(_) => true,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Need {
    Request {
        id: String,
        request: Box<v1::OwnerRequest>,
        thread_title: Option<String>,
        step: RequestStep,
        notice: Option<AnswerNotice>,
    },
    Recovery {
        id: String,
        leads: u64,
        created_at_secs: Option<i64>,
    },
}

impl Need {
    fn of(session: &DesktopSession, key: NeedsKey) -> Option<Self> {
        let snapshot = &session.snapshot;
        match key {
            NeedsKey::Request(id) => {
                let request = snapshot.requests.get(&id)?;
                let source = snapshot.needs_you_source(request);
                Some(Self::Request {
                    thread_title: source
                        .mission_title
                        .or(source.agent_title)
                        .map(str::to_owned),
                    step: RequestStep::of(session, &id, request),
                    notice: session.answer_notice(&id),
                    request: Box::new(request.clone()),
                    id,
                })
            }
            NeedsKey::Recovery(id) => {
                let batch = snapshot.recovery_batches.get(&id)?;
                Some(Self::Recovery {
                    leads: batch.unresolved_count,
                    created_at_secs: batch.created_at.as_ref().map(|at| at.seconds),
                    id,
                })
            }
        }
    }

    pub(crate) fn key(&self) -> NeedsKey {
        match self {
            Self::Request { id, .. } => NeedsKey::Request(id.clone()),
            Self::Recovery { id, .. } => NeedsKey::Recovery(id.clone()),
        }
    }

    pub(crate) fn offer(&self) -> Option<Offer> {
        match self {
            Self::Request {
                id, request, step, ..
            } => Offer::answer(id, request, step.clone()),
            Self::Recovery { id, .. } => Offer::run(Some(&Action::ResumeRecovery(id.clone()))),
        }
    }
}

/// Every project, whatever the page is filtered to.
pub(crate) fn drawer_query() -> RecentQuery {
    RecentQuery {
        filter: RecentFilter::All,
        project: None,
        limit: Some(DRAWER_MAX_EVENTS),
    }
}

/// The last events shown and what they were made from.
struct LatestEvents {
    inputs: RecentInputs,
    view: Rc<RecentView>,
    clearable: usize,
}

impl LatestEvents {
    fn is_of(&self, session: &DesktopSession) -> bool {
        self.inputs == recent::inputs(session)
    }

    fn of(session: &DesktopSession) -> Self {
        let (feed, marks) = (&session.snapshot.activity, &session.center.marks);
        let rows = feed.rows.keys().filter(|id| !marks.is_dismissed(id));
        Self {
            clearable: rows.count() + session.center.log.len(),
            view: Rc::new(recent::view(session, &drawer_query())),
            inputs: recent::inputs(session),
        }
    }
}

/// Keeps the events between two looks, because reading them costs about a millisecond.
#[derive(Default)]
pub(crate) struct EventCache(RefCell<Option<LatestEvents>>);

impl EventCache {
    fn read(&self, session: &DesktopSession) -> (Rc<RecentView>, usize) {
        let mut latest = self.0.borrow_mut();
        if !latest.as_ref().is_some_and(|old| old.is_of(session)) {
            *latest = Some(LatestEvents::of(session));
        }
        latest
            .as_ref()
            .map(|events| (Rc::clone(&events.view), events.clearable))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct CenterModel {
    pub(crate) needs: Vec<Need>,
    pub(crate) needs_total: usize,
    /// Jobs, then threads, each cut to its own limit.
    pub(crate) ongoing: Vec<OngoingItem>,
    pub(crate) ongoing_total: usize,
    pub(crate) recent: Rc<RecentView>,
    /// Events that Clear would dismiss, also those beyond the limit.
    pub(crate) clearable: usize,
    pub(crate) can_reload: bool,
    /// The journal is not known yet, so an empty list proves nothing.
    pub(crate) is_loading: bool,
    pub(crate) reduce_motion: bool,
}

impl CenterModel {
    pub(crate) fn of(session: &DesktopSession, events: &EventCache, reduce_motion: bool) -> Self {
        let needs = needs_items(session, &NeedsScope::All, DRAWER_MAX_REQUESTS);
        let ongoing = ongoing::items(session, None);
        let (recent, clearable) = events.read(session);
        Self {
            needs_total: needs.total,
            needs: needs
                .items
                .into_iter()
                .filter_map(|key| Need::of(session, key))
                .collect(),
            ongoing_total: ongoing.len(),
            ongoing: cut_ongoing(ongoing),
            can_reload: recent.load_failed && session.can_reload_activity(),
            is_loading: session.snapshot.activity.loads == 0 && !recent.load_failed,
            recent,
            clearable,
            reduce_motion,
        }
    }
}

pub(crate) fn is_thread(item: &OngoingItem) -> bool {
    matches!(item.key, OngoingKey::Thread(_))
}

fn cut_ongoing(items: Vec<OngoingItem>) -> Vec<OngoingItem> {
    let (threads, jobs): (Vec<_>, Vec<_>) = items.into_iter().partition(is_thread);
    let jobs = jobs.into_iter().take(DRAWER_MAX_JOBS);
    jobs.chain(threads.into_iter().take(DRAWER_MAX_THREADS))
        .collect()
}

/// One child of the scroll area. Numbers of rows are places in the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Line {
    Header(Section),
    Need(usize),
    Ongoing(usize),
    Event(usize),
    /// So many rows of this section are not listed.
    More(Section, usize),
    MoreFailures(usize),
    LoadFailed,
    Refused,
    Since,
    /// Fills the area while there is nothing to list yet.
    Loading,
    AllQuiet,
}

impl Line {
    pub(crate) fn gap_above(self, is_first: bool) -> f32 {
        match self {
            _ if is_first => 0.0,
            Self::Header(_) => 16.0,
            Self::Need(_) => 8.0,
            _ => 4.0,
        }
    }

    pub(crate) fn key(self, model: &CenterModel) -> Option<RowKey> {
        match self {
            Self::Need(at) => model.needs.get(at).map(|need| RowKey::Need(need.key())),
            Self::Ongoing(at) => {
                let item = model.ongoing.get(at)?;
                Some(RowKey::Ongoing(item.key.clone()))
            }
            Self::Event(at) => {
                let item = model.recent.items.get(at)?;
                item.keys.first().cloned().map(RowKey::Event)
            }
            _ => None,
        }
    }

    /// What the first button of the row does.
    pub(crate) fn offer(self, model: &CenterModel) -> Option<Offer> {
        match self {
            Self::Need(at) => model.needs.get(at)?.offer(),
            Self::Ongoing(at) => Offer::run(model.ongoing.get(at)?.actions.first()),
            Self::Event(at) => Offer::run(model.recent.items.get(at)?.action.as_ref()),
            _ => None,
        }
    }
}

/// The lines from top to bottom; a section without anything to say is left out.
pub(crate) fn lines(model: &CenterModel) -> Vec<Line> {
    let mut lines = Vec::new();
    for section in SECTION_ORDER {
        match section {
            Section::NeedsYou => push_needs(model, &mut lines),
            Section::Ongoing => push_ongoing(model, &mut lines),
            Section::Recent => push_recent(model, &mut lines),
        }
    }
    if lines.is_empty() {
        lines.push(if model.is_loading {
            Line::Loading
        } else {
            Line::AllQuiet
        });
    }
    lines
}

fn push_more(section: Section, total: usize, listed: usize, lines: &mut Vec<Line>) {
    if total > listed {
        lines.push(Line::More(section, total - listed));
    }
}

fn push_needs(model: &CenterModel, lines: &mut Vec<Line>) {
    if model.needs.is_empty() {
        return;
    }
    lines.push(Line::Header(Section::NeedsYou));
    lines.extend((0..model.needs.len()).map(Line::Need));
    push_more(
        Section::NeedsYou,
        model.needs_total,
        model.needs.len(),
        lines,
    );
}

fn push_ongoing(model: &CenterModel, lines: &mut Vec<Line>) {
    if model.ongoing.is_empty() {
        return;
    }
    lines.push(Line::Header(Section::Ongoing));
    lines.extend((0..model.ongoing.len()).map(Line::Ongoing));
    push_more(
        Section::Ongoing,
        model.ongoing_total,
        model.ongoing.len(),
        lines,
    );
}

fn push_recent(model: &CenterModel, lines: &mut Vec<Line>) {
    let view = &model.recent;
    if view.items.is_empty() && !view.load_failed && view.refused_note.is_none() {
        return;
    }
    lines.push(Line::Header(Section::Recent));
    if view.load_failed {
        lines.push(Line::LoadFailed);
    }
    if view.refused_note.is_some() {
        lines.push(Line::Refused);
    }
    lines.extend((0..view.items.len()).map(Line::Event));
    push_more(Section::Recent, view.total_items, view.items.len(), lines);
    if view.hidden_unread_failures > 0 {
        lines.push(Line::MoreFailures(view.hidden_unread_failures));
    } else if view.showing_since.is_some() && view.total_items == view.items.len() {
        lines.push(Line::Since);
    }
}
