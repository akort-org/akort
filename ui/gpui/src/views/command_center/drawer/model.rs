//! What the drawer shows, compared to decide whether it repaints, and the order of its lines.

use std::rc::Rc;

use super::super::rows::DRAWER_MAX_EVENTS;
use crate::v1;
use akort_ui_session::command_center::{
    Action, EventKey, NeedsKey, NeedsScope, OngoingItem, OngoingKey, RecentFilter, RecentQuery,
    RequestPrimaryAction, SECTION_ORDER, Section, recent, safe_primary_action,
};
use akort_ui_session::session::{AnswerNotice, DesktopSession};
use akort_ui_work::needs_you::request_id;

mod sections;
#[cfg(test)]
mod tests;

pub(crate) use sections::SectionCache;
use sections::{NeedsInputs, NeedsSection, OngoingInputs, OngoingSection, RecentSection};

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

/// The newest version of an open request, for the row as well as for its button.
pub(crate) fn open_request<'a>(
    session: &'a DesktopSession,
    id: &str,
) -> Option<&'a v1::OwnerRequest> {
    let open = session.requests_in(&NeedsScope::All);
    open.into_iter().find(|request| request_id(request) == id)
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
                let request = open_request(session, &id)?;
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

#[derive(Debug, Clone, Default)]
pub(crate) struct CenterModel {
    pub(crate) needs: Rc<NeedsSection>,
    pub(crate) ongoing: Rc<OngoingSection>,
    pub(crate) recent: Rc<RecentSection>,
    pub(crate) can_reload: bool,
    /// The journal is not known yet, so an empty list proves nothing.
    pub(crate) is_loading: bool,
    pub(crate) reduce_motion: bool,
}

impl PartialEq for CenterModel {
    fn eq(&self, other: &Self) -> bool {
        fn same<S: PartialEq>(one: &Rc<S>, two: &Rc<S>) -> bool {
            Rc::ptr_eq(one, two) || one == two
        }
        same(&self.needs, &other.needs)
            && same(&self.ongoing, &other.ongoing)
            && same(&self.recent, &other.recent)
            && self.can_reload == other.can_reload
            && self.is_loading == other.is_loading
            && self.reduce_motion == other.reduce_motion
    }
}

impl CenterModel {
    pub(crate) fn of(session: &DesktopSession, kept: &SectionCache, reduce_motion: bool) -> Self {
        let recent = kept.recent.read(
            |inputs| *inputs == recent::inputs(session),
            || (recent::inputs(session), RecentSection::of(session)),
        );
        let load_failed = recent.view.load_failed;
        Self {
            needs: kept.needs.read(
                |inputs| inputs.are_of(session),
                || (NeedsInputs::of(session), NeedsSection::of(session)),
            ),
            ongoing: kept.ongoing.read(
                |inputs| inputs.are_of(session),
                || (OngoingInputs::of(session), OngoingSection::of(session)),
            ),
            can_reload: load_failed && session.can_reload_activity(),
            is_loading: session.snapshot.activity.loads == 0 && !load_failed,
            recent,
            reduce_motion,
        }
    }
}

pub(crate) fn is_thread(item: &OngoingItem) -> bool {
    matches!(item.key, OngoingKey::Thread(_))
}

/// One child of the scroll area. Numbers of rows are places in the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Line {
    Header(Section),
    Need(usize),
    OngoingMemory,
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
            Self::Need(at) => model
                .needs
                .items
                .get(at)
                .map(|need| RowKey::Need(need.key())),
            Self::Ongoing(at) => {
                let item = model.ongoing.items.get(at)?;
                Some(RowKey::Ongoing(item.key.clone()))
            }
            Self::Event(at) => {
                let item = model.recent.view.items.get(at)?;
                item.keys.first().cloned().map(RowKey::Event)
            }
            _ => None,
        }
    }

    /// What the first button of the row does.
    pub(crate) fn offer(self, model: &CenterModel) -> Option<Offer> {
        match self {
            Self::Need(at) => model.needs.items.get(at)?.offer(),
            Self::Ongoing(at) => Offer::run(model.ongoing.items.get(at)?.actions.first()),
            Self::Event(at) => Offer::run(model.recent.view.items.get(at)?.action.as_ref()),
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
    if model.needs.items.is_empty() {
        return;
    }
    lines.push(Line::Header(Section::NeedsYou));
    lines.extend((0..model.needs.items.len()).map(Line::Need));
    push_more(
        Section::NeedsYou,
        model.needs.total,
        model.needs.items.len(),
        lines,
    );
}

fn push_ongoing(model: &CenterModel, lines: &mut Vec<Line>) {
    if model.ongoing.items.is_empty() && model.ongoing.memory_line.is_none() {
        return;
    }
    lines.push(Line::Header(Section::Ongoing));
    if model.ongoing.memory_line.is_some() {
        lines.push(Line::OngoingMemory);
    }
    lines.extend((0..model.ongoing.items.len()).map(Line::Ongoing));
    push_more(
        Section::Ongoing,
        model.ongoing.total,
        model.ongoing.items.len(),
        lines,
    );
}

fn push_recent(model: &CenterModel, lines: &mut Vec<Line>) {
    let view = &model.recent.view;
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
