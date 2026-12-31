use gpui::TestAppContext;

use crate::command_center::{
    Action, Jump, OngoingKey, Progress, RecentQuery, ongoing, pulse, recent,
};
use crate::session::HistoryImportPhase::{self, Cancelled, Failed, Queued, Running, Succeeded};
use crate::session::{DesktopSession, Failure};
use crate::test_support::test_session;

fn list(session: &mut DesktopSession, phases: &[HistoryImportPhase]) {
    for phase in phases {
        let id = format!("{phase:?}");
        session.history_import.put_staged(&id, "Codex", *phase);
    }
}

#[gpui::test]
fn each_phase_is_shown_as_specified(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, _| {
        list(s, &[Queued, Running, Succeeded, Failed, Cancelled]);
        let jobs = ongoing::jobs(s);
        let keys: Vec<_> = jobs.iter().map(|job| &job.key).collect();
        let import = |id: &str| OngoingKey::Import(id.to_owned());
        assert_eq!(keys, [&import("Queued"), &import("Running")]);

        let [waiting, running] = &jobs[..] else {
            panic!("two jobs");
        };
        assert_eq!(waiting.detail.as_deref(), Some("Waiting"));
        assert_eq!(waiting.progress, Progress::Idle);
        assert_eq!(waiting.actions, [Action::CancelImport("Queued".into())]);
        assert_eq!(running.title, "Importing Codex");
        assert_eq!((&running.detail, running.progress), (&None, Progress::Busy));
        assert!(running.actions.is_empty(), "a commit cannot be stopped");
        assert!(jobs.iter().all(|job| job.jump == Jump::Imports));
        assert!(
            ongoing::items(s, Some("project"))
                .iter()
                .all(|item| { !matches!(item.key, OngoingKey::Import(_)) })
        );
    });
}

#[gpui::test]
fn progress_is_counted_only_with_both_counts_of_the_host(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, _| {
        let counted = Progress::Counted { done: 3, total: 9 };
        for (done, total, expected) in [
            (None, None, Progress::Busy),
            (Some(3), None, Progress::Busy),
            (None, Some(9), Progress::Busy),
            (Some(3), Some(9), counted),
        ] {
            let source = s.history_import.put_staged("m", "Codex", Running);
            (source.done, source.total) = (done, total);
            assert_eq!(ongoing::jobs(s)[0].progress, expected);
        }
    });
}

#[gpui::test]
fn the_trigger_names_and_counts_only_the_running_import(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, _| {
        let threads = pulse(s).running;
        list(s, &[Queued, Failed]);
        assert_eq!((pulse(s).running, pulse(s).job), (threads, None));
        list(s, &[Running]);
        let shown = pulse(s);
        assert_eq!(shown.running, threads + 1);
        let job = shown.job.expect("a headline");
        assert_eq!(
            (job.label.as_ref(), job.animating),
            ("Importing Codex", true)
        );
    });
}

#[gpui::test]
fn a_failure_offers_retry_only_while_its_import_can_be_retried(cx: &mut TestAppContext) {
    let session = test_session(cx, false);
    session.update(cx, |s, cx| {
        for (phase, is_offered) in [
            (Failed, true),
            (Queued, false),
            (Running, false),
            (Cancelled, true),
        ] {
            let before = recent::inputs(s);
            assert!(before == recent::inputs(s));
            let source = s.history_import.put_staged("m", "Codex", phase);
            let retry = Action::RetryImport(source.key());
            assert!(before != recent::inputs(s), "caches notice {phase:?}");
            let failure = Failure::action(format!("{phase:?}"), None)
                .with_manifest("m")
                .with_action(retry.clone());
            s.report_failure(failure, cx);
            let shown = recent::items(s, &RecentQuery::default());
            let expected = is_offered.then_some(&retry);
            assert_eq!(shown[0].action.as_ref(), expected, "{phase:?}");
            let others = shown.iter().skip(1);
            assert!(others.filter(|item| item.action.is_some()).count() == 0);
        }
        s.history_import = Default::default();
        let shown = recent::items(s, &RecentQuery::default());
        assert_eq!(shown.len(), 4, "the failures themselves stay");
        assert_eq!(shown[0].action, None, "a newer run replaced its source");
    });
}
