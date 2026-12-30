//! Which manifest the host committed for an import, and that a retry never commits a second one.

use std::cell::Cell;
use std::rc::Rc;

use akort_client::shadow::atlas::{IMPORT_SHADOW_CLAUDE as CLAUDE, IMPORT_SHADOW_CODEX as CODEX};
use gpui::TestAppContext;

use super::host::Setup;
use super::overlap::restage;
use super::{discard, import, listed, run};
use crate::session::HistoryImportPhase::{Cancelled, Failed, Succeeded};
use crate::v1;

fn committed(setup: &Setup, cx: &TestAppContext, id: &str) -> Option<String> {
    setup.session.read_with(cx, |s, _| {
        let mut sources = s.history_import.sources().iter();
        let source = sources.find(|source| source.id == id).expect("a source");
        source.committed_manifest.clone()
    })
}

/// A staged Codex import and the path of the one item to import instead.
fn staged_codex(setup: &Setup) -> String {
    let path = setup.read_import(CODEX)[0].source_path.clone();
    setup.stage_on_host(CODEX, Vec::new());
    path
}

fn retry(setup: &Setup, cx: &mut TestAppContext) {
    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(CODEX, cx));
    });
    setup.finish(cx);
}

#[gpui::test]
fn an_import_names_its_own_manifest_together_with_its_end(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold_commit(CODEX);
    let is_split = Rc::new(Cell::new(false));
    let seen = is_split.clone();
    cx.update(|cx| {
        let watch = cx.observe(&setup.session, move |s, cx| {
            let sources = s.read(cx).history_import.sources();
            let split = |s: &crate::session::HistoryImportSource| {
                (s.phase == Succeeded) != s.committed_manifest.is_some()
            };
            seen.set(seen.get() || sources.iter().any(split));
        });
        watch.detach();
    });
    let history = vec![import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    assert_eq!(committed(&setup, cx, CODEX), None, "still running");
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    assert_eq!(committed(&setup, cx, CODEX).as_deref(), Some(CODEX));
    assert!(!is_split.get(), "one update carries both");
}

#[gpui::test]
fn a_manifest_found_committed_is_named_too(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.read_import(CODEX);
    setup.settle(cx);
    let history = vec![import(&setup, CODEX)];
    setup.stage_on_host(CODEX, Vec::new());
    setup.commit_on_host(CODEX);
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(committed(&setup, cx, CODEX).as_deref(), Some(CODEX));
}

#[gpui::test]
fn a_restage_names_the_manifest_that_replaced_the_old_one(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let path = staged_codex(&setup);
    let history = vec![restage(&setup, CODEX, &path)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    let new = committed(&setup, cx, CODEX).expect("committed");
    assert_ne!(new, CODEX);
    assert_eq!(setup.status(&new), v1::ImportStatus::Committed);
    assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
}

#[gpui::test]
fn a_restage_that_fails_after_its_commit_is_finished_not_repeated(cx: &mut TestAppContext) {
    for is_continued in [false, true] {
        let setup = Setup::open(cx);
        let path = staged_codex(&setup);
        setup.refuse_next(&format!("cancel {CODEX}"));
        let history = vec![restage(&setup, CODEX, &path)];
        run(&setup, cx, Vec::new(), history.clone());
        setup.finish(cx);
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Failed)]));
        let new = committed(&setup, cx, CODEX).expect("the host did commit");
        assert_ne!(new, CODEX);

        if is_continued {
            run(&setup, cx, Vec::new(), history);
            setup.finish(cx);
        } else {
            retry(&setup, cx);
        }
        assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
        assert_eq!(committed(&setup, cx, CODEX), Some(new));
        assert_eq!(
            (setup.count_all("preview"), setup.count_all("commit")),
            (1, 1)
        );
        assert_eq!(setup.status(CODEX), v1::ImportStatus::Cancelled);
    }
}

#[gpui::test]
fn a_restage_whose_old_manifest_is_gone_already_is_done(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let path = staged_codex(&setup);
    setup.refuse_next(&format!("cancel {CODEX}"));
    let history = vec![restage(&setup, CODEX, &path)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    setup.cancel_on_host(CODEX);
    retry(&setup, cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(
        (setup.count_all("preview"), setup.count_all("commit")),
        (1, 1)
    );
}

#[gpui::test]
fn a_replacement_that_stayed_staged_is_committed_by_the_retry(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let path = staged_codex(&setup);
    setup.refuse_next("commit *");
    setup.refuse_next("cancel *");
    let history = vec![restage(&setup, CODEX, &path)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(committed(&setup, cx, CODEX), None);
    retry(&setup, cx);
    assert_eq!(setup.phases(cx), listed(&[(CODEX, Succeeded)]));
    assert_eq!(
        (setup.count_all("preview"), setup.count_all("commit")),
        (1, 2)
    );
}

#[gpui::test]
fn an_import_that_fails_before_its_commit_names_nothing(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    setup.refuse_next(&format!("commit {CLAUDE}"));
    let path = staged_codex(&setup);
    setup.refuse_next("preview *");
    let history = vec![import(&setup, CLAUDE), restage(&setup, CODEX, &path)];
    run(&setup, cx, Vec::new(), history);
    setup.finish(cx);
    assert_eq!(
        setup.phases(cx),
        listed(&[(CLAUDE, Failed), (CODEX, Failed)])
    );
    assert_eq!(committed(&setup, cx, CLAUDE), None);
    assert_eq!(committed(&setup, cx, CODEX), None);

    setup.refuse_next("commit *");
    retry(&setup, cx);
    assert_eq!(
        committed(&setup, cx, CODEX),
        None,
        "its new manifest neither"
    );
    retry(&setup, cx);
    assert!(committed(&setup, cx, CODEX).is_some_and(|new| new != CODEX));
}

#[gpui::test]
fn cancelled_imports_and_cleanups_name_nothing(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let release = setup.hold_commit(CLAUDE);
    let history = vec![import(&setup, CLAUDE), import(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.settle(cx);
    setup.session.update(cx, |s, cx| {
        assert!(s.cancel_history_import(CODEX, cx));
    });
    assert_eq!(setup.phases(cx)[1], (CODEX.to_owned(), Cancelled));
    assert_eq!(committed(&setup, cx, CODEX), None);
    release.send(()).expect("the commit waits");
    setup.finish(cx);

    setup.refuse_next(&format!("cancel {CODEX}"));
    let history = vec![discard(&setup, CODEX)];
    run(&setup, cx, Vec::new(), history);
    setup.until(cx, |s| s.history_import.failures().count() == 1);
    assert_eq!(committed(&setup, cx, CODEX), None);
}
