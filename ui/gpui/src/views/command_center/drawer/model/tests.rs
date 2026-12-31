use std::sync::Arc;

use gpui::TestAppContext;

use super::super::super::rows::{DRAWER_MAX_JOBS, DRAWER_MAX_THREADS};
use super::sections::cut_ongoing;
use super::*;
use akort_ui_session::command_center::{
    EventClass, Jump, Progress, RecentItem, RecentView, Severity,
};
use akort_ui_session::test_support::test_session;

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

fn shown(view: RecentView) -> Rc<RecentSection> {
    Rc::new(RecentSection { view, clearable: 0 })
}

fn recent(listed: u64, total: usize, hidden_unread_failures: usize) -> Rc<RecentSection> {
    shown(RecentView {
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
        needs: Rc::new(NeedsSection {
            items: vec![recovery("a")],
            total: 4,
        }),
        ongoing: Rc::new(OngoingSection {
            items: vec![ongoing(OngoingKey::Update)],
            total: 1,
            memory_line: None,
        }),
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
        recent: shown(RecentView {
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
        let mut view = recent(1, total, 0).view.clone();
        view.showing_since = Some("Showing events since 12 May".to_owned());
        let model = CenterModel {
            recent: shown(view),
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

#[gpui::test]
fn unchanged_inputs_give_the_same_sections_and_each_change_only_its_own(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let kept = SectionCache::default();
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        // The first snapshot tells the session which connection its answers belong to, a change of its own.
        let unlinked = s.answers_revision();
        s.publish_edit_for_test(|_| {}, cx);
        let linked = s.answers_revision();
        assert_ne!(unlinked, linked);
        s.publish_edit_for_test(|_| {}, cx);
        assert_eq!(linked, s.answers_revision(), "the same connection");
        let changed = |s: &DesktopSession, before: &CenterModel| {
            let now = CenterModel::of(s, &kept, false);
            let changed = (
                !Rc::ptr_eq(&now.needs, &before.needs),
                !Rc::ptr_eq(&now.ongoing, &before.ongoing),
                !Rc::ptr_eq(&now.recent, &before.recent),
            );
            (now, changed)
        };
        let first = CenterModel::of(s, &kept, false);
        let (_, same) = changed(s, &first);
        assert_eq!(same, (false, false, false));

        s.publish_edit_for_test(|_| {}, cx);
        let (model, same) = changed(s, &first);
        assert_eq!(same, (false, false, false), "a publish without a change");

        s.publish_edit_for_test(|next| _ = Arc::make_mut(&mut next.activity), cx);
        let (model, events) = changed(s, &model);
        assert_eq!(events, (false, false, true));

        s.publish_edit_for_test(|next| _ = Arc::make_mut(&mut next.requests), cx);
        let (model, requests) = changed(s, &model);
        assert_eq!(requests, (true, false, false));

        s.publish_edit_for_test(|next| _ = Arc::make_mut(&mut next.waves), cx);
        let (model, waves) = changed(s, &model);
        assert_eq!(waves, (false, true, false));

        s.active_mission_id = "another".to_owned();
        let (_, thread) = changed(s, &model);
        assert_eq!(thread, (true, false, false));
    });
}

#[gpui::test]
fn a_request_settled_at_the_host_leaves_the_row_and_its_button_at_once(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let kept = SectionCache::default();
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let request = v1::OwnerRequest {
            r#ref: Some(v1::Ref {
                id: "one".to_owned(),
                revision: 1,
                ..Default::default()
            }),
            body: Some(v1::owner_request::Body::ModelApproval(Default::default())),
            ..Default::default()
        };
        let put = |next: &mut akort_client::StoreSnapshot| {
            next.requests = Arc::new([("one".to_owned(), request)].into());
        };
        s.publish_edit_for_test(put, cx);
        let before = CenterModel::of(s, &kept, false);
        assert_eq!(before.needs.items.len(), 1);

        s.accept_model_denial_for_test("one");
        let after = CenterModel::of(s, &kept, false);
        assert!(
            after.needs.items.is_empty(),
            "the snapshot still has it open"
        );
        assert_eq!(open_request(s, "one"), None);
        assert!(Rc::ptr_eq(&before.ongoing, &after.ongoing));

        s.publish_edit_for_test(|_| {}, cx);
        let later = CenterModel::of(s, &kept, false);
        assert!(
            Rc::ptr_eq(&after.needs, &later.needs),
            "nothing new is known"
        );
    });
}

/// Revision `revision` of an open decision that recommends `option`.
fn decision(revision: u64, option: &str) -> v1::OwnerRequest {
    let body = v1::DecisionBody {
        options: vec![v1::DecisionOption {
            option_key: option.to_owned(),
            label: format!("Choose {option}"),
            recommended: true,
        }],
        ..Default::default()
    };
    v1::OwnerRequest {
        r#ref: Some(v1::Ref {
            id: "one".to_owned(),
            revision,
            ..Default::default()
        }),
        body: Some(v1::owner_request::Body::Decision(body)),
        ..Default::default()
    }
}

#[gpui::test]
fn a_host_check_changes_label_and_action_of_an_open_decision_together(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    let kept = SectionCache::default();
    let first_button = |model: &CenterModel| {
        let Some(need) = model.needs.items.first() else {
            panic!("the decision is listed");
        };
        let Need::Request { step, .. } = need else {
            panic!("it is a request");
        };
        let RequestStep::Answer(RequestPrimaryAction::DecisionOption { option_key, label }) = step
        else {
            panic!("it can be answered at once: {step:?}");
        };
        (label.clone(), option_key.clone(), need.offer())
    };
    let offer = |revision: u64, option: &str| {
        let answer = RequestPrimaryAction::DecisionOption {
            option_key: option.to_owned(),
            label: format!("Choose {option}"),
        };
        Some(Offer::Answer {
            request_id: "one".to_owned(),
            revision,
            step: RequestStep::Answer(answer),
        })
    };
    session.update(cx, |s, cx| {
        s.detach_store_feed();
        let put = |next: &mut akort_client::StoreSnapshot| {
            next.requests = Arc::new([("one".to_owned(), decision(1, "a"))].into());
        };
        s.publish_edit_for_test(put, cx);
        let before = first_button(&CenterModel::of(s, &kept, false));
        assert_eq!(before, ("Choose a".into(), "a".into(), offer(1, "a")));

        s.keep_host_row_for_test("one", decision(2, "b"), cx);
        assert_eq!(s.snapshot.requests["one"], decision(1, "a"), "still old");
        let after = first_button(&CenterModel::of(s, &kept, false));
        assert_eq!(after, ("Choose b".into(), "b".into(), offer(2, "b")));
        let now = open_request(s, "one").and_then(|r| Offer::of_request(s, "one", r));
        assert_eq!(now, offer(2, "b"), "what a click runs is what is painted");
    });
}
