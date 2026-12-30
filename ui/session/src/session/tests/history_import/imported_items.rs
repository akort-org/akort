//! A committed manifest counts as imported only if its selected items really are in Akort.

use akort_client::shadow::atlas::IMPORT_SHADOW_CLAUDE as CLAUDE;
use gpui::TestAppContext;

use super::host::Setup;
use super::overlap::{commit, import_items, item_id};
use super::{error_of, import, run};
use crate::session::HistoryImportPhase::{self, Failed, Succeeded};
use crate::session::WorkspaceImportOp;
use crate::session::import_ops::is_imported;
use crate::v1;

const NOT_ALL: &str = "without some of the selected items";
const SHARED: &str = "/threads/shared";
const OWN: &str = "/threads/own";

/// A previewed import whose first thread collides with one imported from another folder.
fn colliding(setup: &Setup) -> String {
    let other = setup.preview_threads("/src/other", &[SHARED]);
    setup.stage_on_host(&other, Vec::new());
    setup.commit_on_host(&other);
    setup.preview_threads("/src/colliding", &[SHARED, OWN])
}

/// Queues `op` behind a running import, commits its manifest elsewhere, then lets it run.
fn run_after_commit(
    setup: &Setup,
    cx: &mut TestAppContext,
    id: &str,
    op: WorkspaceImportOp,
    commit_first: impl FnOnce(&Setup),
) -> (HistoryImportPhase, String, Option<String>) {
    let release = setup.hold_commit(CLAUDE);
    setup.settle(cx);
    let history = vec![import(setup, CLAUDE), op];
    run(setup, cx, Vec::new(), history);
    setup.settle(cx);
    commit_first(setup);
    release.send(()).expect("the commit waits");
    setup.finish(cx);
    setup.session.read_with(cx, |s, _| {
        let mut sources = s.history_import.sources().iter();
        let source = sources.find(|source| source.id == id).expect("a source");
        (
            source.phase,
            error_of(s, id),
            source.committed_manifest.clone(),
        )
    })
}

fn commit_all(id: &str) -> impl FnOnce(&Setup) {
    move |setup| {
        setup.stage_on_host(id, Vec::new());
        setup.commit_on_host(id);
    }
}

#[test]
fn only_items_that_are_in_akort_count_as_imported() {
    use v1::ImportItemDisposition::{Duplicate, Imported, New, Skipped};
    for (disposition, selected, verified, expected) in [
        (Imported, Some(true), None, true),
        (Duplicate, None, None, true),
        (Imported, Some(false), None, false),
        (Skipped, Some(true), None, false),
        (Skipped, Some(true), Some(false), false),
        (Skipped, Some(true), Some(true), true),
        (Skipped, Some(false), Some(true), true),
        (New, Some(true), None, false),
    ] {
        let item = v1::ImportItem {
            disposition: Some(disposition as i32),
            selected,
            verified_existing_copy: verified,
            ..Default::default()
        };
        assert_eq!(is_imported(&item), expected, "{item:?}");
    }
    assert!(!is_imported(&v1::ImportItem::default()));
}

#[gpui::test]
fn a_selected_item_that_was_skipped_is_no_success(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let id = colliding(&setup);
    let ids = setup.read_import(&id).iter().map(item_id).collect();
    let op = import_items(&setup, &id, ids);
    let (phase, error, committed) = run_after_commit(&setup, cx, &id, op, commit_all(&id));
    assert_eq!((phase, committed), (Failed, Some(id)));
    assert!(error.contains(NOT_ALL), "{error}");
}

#[gpui::test]
fn a_staged_item_that_was_skipped_is_no_success(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let id = colliding(&setup);
    setup.stage_on_host(&id, Vec::new());
    let op = commit(&setup, &id);
    let by_host = |setup: &Setup| setup.commit_on_host(&id);
    let (phase, error, committed) = run_after_commit(&setup, cx, &id, op, by_host);
    assert_eq!((phase, committed), (Failed, Some(id)));
    assert!(error.contains(NOT_ALL), "{error}");
}

#[gpui::test]
fn an_import_of_everything_expects_all_that_the_preview_offered(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let id = colliding(&setup);
    let op = import(&setup, &id);
    let (phase, error, committed) = run_after_commit(&setup, cx, &id, op, commit_all(&id));
    assert_eq!((phase, committed), (Failed, Some(id)));
    assert!(error.contains(NOT_ALL), "{error}");

    let setup = Setup::open(cx);
    let id = setup.preview_threads("/src/plain", &[SHARED, OWN]);
    let op = import(&setup, &id);
    let (phase, error, committed) = run_after_commit(&setup, cx, &id, op, commit_all(&id));
    assert_eq!((phase, committed), (Succeeded, Some(id)), "{error}");
}

#[gpui::test]
fn a_part_of_the_items_proves_nothing(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let id = setup.preview_threads("/src/plain", &[SHARED, OWN]);
    let ids = setup.read_import(&id).iter().map(item_id).collect();
    let op = import_items(&setup, &id, ids);
    let commit_and_cut = |setup: &Setup| {
        commit_all(&id)(setup);
        setup.end_item_lists_early();
    };
    let (phase, error, committed) = run_after_commit(&setup, cx, &id, op, commit_and_cut);
    assert_eq!((phase, committed), (Failed, Some(id)));
    assert!(error.contains("ended early"), "{error}");
}

/// The host answers for its own commit, so what it left out is not judged here.
#[gpui::test]
fn an_import_that_commits_itself_trusts_the_receipt(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let id = colliding(&setup);
    let op = import(&setup, &id);
    let (phase, error, _) = run_after_commit(&setup, cx, &id, op, |_| {});
    assert_eq!(phase, Succeeded, "{error}");
    let items = setup.read_import(&id);
    let left_out = items.iter().filter(|item| !is_imported(item)).count();
    assert_eq!(left_out, 1, "known: the colliding thread is missing");
}
