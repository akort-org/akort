use super::*;
use akort_ui_session::command_center::{EventClass, Jump, Progress, RecentItem, Severity};

fn recovery(id: &str) -> Need {
    Need::Recovery {
        id: id.to_owned(),
        leads: 2,
        created_at_secs: None,
    }
}

fn ongoing(key: OngoingKey) -> OngoingItem {
    OngoingItem {
        key,
        title: "Search ranking".to_owned(),
        detail: None,
        progress: Progress::Busy,
        needs_you: false,
        actions: Vec::new(),
        jump: Jump::Updates,
    }
}

fn event(id: u64) -> RecentItem {
    RecentItem {
        keys: vec![EventKey::Device(id)],
        at_ms: 1_000,
        severity: Severity::Error,
        class: EventClass::Failure,
        title: "Import failed".to_owned(),
        detail: None,
        times: 1,
        project: None,
        jump: None,
        action: None,
        unread: true,
    }
}

fn recent(listed: u64, total: usize, hidden_unread_failures: usize) -> Rc<RecentView> {
    Rc::new(RecentView {
        items: (0..listed).map(event).collect(),
        total_items: total,
        hidden_unread_failures,
        ..Default::default()
    })
}

#[test]
fn an_empty_model_says_all_quiet_and_nothing_else() {
    assert_eq!(lines(&CenterModel::default()), [Line::AllQuiet]);
    let unknown = CenterModel {
        is_loading: true,
        ..Default::default()
    };
    assert_eq!(lines(&unknown), [Line::Loading]);
}

#[test]
fn sections_keep_their_order_and_name_what_they_leave_out() {
    let model = CenterModel {
        needs: vec![recovery("a")],
        needs_total: 4,
        ongoing: vec![ongoing(OngoingKey::Update)],
        ongoing_total: 1,
        recent: recent(2, 9, 3),
        ..Default::default()
    };
    assert_eq!(
        lines(&model),
        [
            Line::Header(Section::NeedsYou),
            Line::Need(0),
            Line::More(Section::NeedsYou, 3),
            Line::Header(Section::Ongoing),
            Line::Ongoing(0),
            Line::Header(Section::Recent),
            Line::Event(0),
            Line::Event(1),
            Line::More(Section::Recent, 7),
            Line::MoreFailures(3),
        ]
    );
}

#[test]
fn a_journal_that_did_not_load_shows_without_events() {
    let model = CenterModel {
        recent: Rc::new(RecentView {
            load_failed: true,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        lines(&model),
        [Line::Header(Section::Recent), Line::LoadFailed]
    );
}

#[test]
fn the_oldest_date_ends_a_list_that_is_complete() {
    let with_date = |total| {
        let mut view = Rc::unwrap_or_clone(recent(1, total, 0));
        view.showing_since = Some("Showing events since 12 May".to_owned());
        let model = CenterModel {
            recent: Rc::new(view),
            ..Default::default()
        };
        lines(&model).pop()
    };
    assert_eq!(with_date(1), Some(Line::Since));
    assert_eq!(with_date(3), Some(Line::More(Section::Recent, 2)));
}

#[test]
fn jobs_and_threads_are_cut_apart() {
    let threads = (0..9).map(|n| ongoing(OngoingKey::Thread(format!("t{n}"))));
    let jobs = (0..7).map(|n| ongoing(OngoingKey::Import(format!("i{n}"))));
    let cut = cut_ongoing(threads.chain(jobs).collect());
    assert_eq!(cut.len(), DRAWER_MAX_JOBS + DRAWER_MAX_THREADS);
    assert!(!cut[..DRAWER_MAX_JOBS].iter().any(is_thread));
    assert!(cut[DRAWER_MAX_JOBS..].iter().all(is_thread));
}
