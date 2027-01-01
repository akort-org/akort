//! Partly committed replacement manifests under Skip vs KeepBoth restage policies.

use gpui::TestAppContext;

use super::host::Setup;
use super::{error_of, listed, run};
use crate::session::HistoryImportPhase::{Failed, Succeeded};
use crate::session::WorkspaceImportOp;
use crate::v1;

const FIRST: &str = "/threads/first";
const SECOND: &str = "/threads/second";
const THIRD: &str = "/threads/third";

fn committed(setup: &Setup, cx: &TestAppContext, id: &str) -> Option<String> {
    setup.session.read_with(cx, |s, _| {
        s.history_import
            .sources()
            .iter()
            .find(|source| source.id == id)
            .expect("a source")
            .committed_manifest
            .clone()
    })
}

fn restage_op(setup: &Setup, id: &str, policy: v1::DuplicatePolicy) -> WorkspaceImportOp {
    WorkspaceImportOp::RestageAndCommit {
        label: id.to_owned(),
        manifest_ref: setup.manifest_ref(id),
        source_ref: setup.source_ref(id),
        selected_source_paths: vec![FIRST.to_owned(), SECOND.to_owned()],
        policy,
    }
}

fn retry(setup: &Setup, cx: &mut TestAppContext, id: &str) {
    setup.session.update(cx, |s, cx| {
        assert!(s.retry_history_import(id, cx));
    });
    setup.finish(cx);
}

#[gpui::test]
fn a_partly_committed_skip_restage_retries_from_scratch_without_duplicates(
    cx: &mut TestAppContext,
) {
    let setup = Setup::open(cx);
    let old = setup.preview_threads("/src/partial-skip", &[FIRST, SECOND, THIRD]);
    setup.stage_on_host(&old, Vec::new());
    let before_missions = setup
        .session
        .read_with(cx, |s, _| s.snapshot.missions.len());
    let before_previews = setup.count_all("preview");

    setup.fail_commit_midway(FIRST, setup.source_ref(&old));
    run(
        &setup,
        cx,
        Vec::new(),
        vec![restage_op(&setup, &old, v1::DuplicatePolicy::Skip)],
    );
    setup.finish(cx);

    assert_eq!(setup.phases(cx), listed(&[(old.as_str(), Failed)]));
    assert_eq!(committed(&setup, cx, &old), None);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(error_of(s, &old), "blocked");
    });
    let first_replacement = setup
        .calls()
        .into_iter()
        .find_map(|call| call.strip_prefix("commit ").map(str::to_owned))
        .expect("replacement commit attempted");
    assert_ne!(first_replacement, old);
    assert_eq!(setup.count(&format!("cancel {first_replacement}")), 1);
    assert_eq!(
        setup.status(&first_replacement),
        v1::ImportStatus::Committed
    );

    retry(&setup, cx, &old);

    assert_eq!(setup.phases(cx), listed(&[(old.as_str(), Succeeded)]));
    let final_manifest = committed(&setup, cx, &old).expect("retried replacement committed");
    assert_ne!(final_manifest, first_replacement);
    assert_eq!(setup.count_all("preview"), before_previews + 2);
    assert_eq!(setup.status(&old), v1::ImportStatus::Cancelled);

    let items = setup.read_import(&final_manifest);
    let first_item = items
        .iter()
        .find(|i| i.source_path == FIRST)
        .expect("first");
    let second_item = items
        .iter()
        .find(|i| i.source_path == SECOND)
        .expect("second");
    assert_eq!(
        first_item.disposition,
        Some(v1::ImportItemDisposition::Skipped as i32)
    );
    assert_eq!(first_item.verified_existing_copy, Some(true));
    assert_eq!(
        second_item.disposition,
        Some(v1::ImportItemDisposition::Imported as i32)
    );
    let after_missions = setup
        .session
        .read_with(cx, |s, _| s.snapshot.missions.len());
    assert_eq!(after_missions - before_missions, 2);
}

#[gpui::test]
fn a_partly_committed_keep_both_restage_resumes_without_cancelling(cx: &mut TestAppContext) {
    let setup = Setup::open(cx);
    let old = setup.preview_threads("/src/partial-keep", &[FIRST, SECOND, THIRD]);
    setup.stage_on_host(&old, Vec::new());
    let before_missions = setup
        .session
        .read_with(cx, |s, _| s.snapshot.missions.len());
    let before_previews = setup.count_all("preview");

    setup.fail_commit_midway(FIRST, setup.source_ref(&old));
    run(
        &setup,
        cx,
        Vec::new(),
        vec![restage_op(&setup, &old, v1::DuplicatePolicy::KeepBoth)],
    );
    setup.finish(cx);

    assert_eq!(setup.phases(cx), listed(&[(old.as_str(), Failed)]));
    assert_eq!(committed(&setup, cx, &old), None);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(error_of(s, &old), "blocked");
    });
    let replacement = setup
        .calls()
        .into_iter()
        .find_map(|call| call.strip_prefix("commit ").map(str::to_owned))
        .expect("replacement commit attempted");
    assert_ne!(replacement, old);
    assert_eq!(setup.count(&format!("cancel {replacement}")), 0);
    assert_eq!(setup.status(&replacement), v1::ImportStatus::Staged);

    retry(&setup, cx, &old);

    assert_eq!(setup.phases(cx), listed(&[(old.as_str(), Succeeded)]));
    assert_eq!(
        committed(&setup, cx, &old).as_deref(),
        Some(replacement.as_str())
    );
    assert_eq!(setup.count_all("preview"), before_previews + 1);
    assert_eq!(setup.count(&format!("commit {replacement}")), 2);
    assert_eq!(setup.count(&format!("cancel {replacement}")), 0);
    assert_eq!(setup.status(&replacement), v1::ImportStatus::Committed);
    assert_eq!(setup.status(&old), v1::ImportStatus::Cancelled);
    let after_missions = setup
        .session
        .read_with(cx, |s, _| s.snapshot.missions.len());
    assert_eq!(after_missions - before_missions, 2);
}

#[gpui::test]
fn a_partly_committed_skip_restage_with_lost_cancel_reply_retries_from_scratch(
    cx: &mut TestAppContext,
) {
    let setup = Setup::open(cx);
    let old = setup.preview_threads("/src/partial-skip-lost", &[FIRST, SECOND, THIRD]);
    setup.stage_on_host(&old, Vec::new());
    let before_missions = setup
        .session
        .read_with(cx, |s, _| s.snapshot.missions.len());
    let before_previews = setup.count_all("preview");

    setup.fail_commit_midway(FIRST, setup.source_ref(&old));
    setup.lose_next("cancel *");
    run(
        &setup,
        cx,
        Vec::new(),
        vec![restage_op(&setup, &old, v1::DuplicatePolicy::Skip)],
    );
    setup.finish(cx);

    assert_eq!(setup.phases(cx), listed(&[(old.as_str(), Failed)]));
    assert_eq!(committed(&setup, cx, &old), None);
    setup.session.read_with(cx, |s, _| {
        assert_eq!(error_of(s, &old), "blocked");
    });
    let first_replacement = setup
        .calls()
        .into_iter()
        .find_map(|call| call.strip_prefix("commit ").map(str::to_owned))
        .expect("replacement commit attempted");
    assert_ne!(first_replacement, old);
    assert_eq!(setup.count(&format!("cancel {first_replacement}")), 1);
    assert_eq!(
        setup.status(&first_replacement),
        v1::ImportStatus::Committed
    );

    retry(&setup, cx, &old);

    assert_eq!(setup.phases(cx), listed(&[(old.as_str(), Succeeded)]));
    let final_manifest = committed(&setup, cx, &old).expect("retried replacement committed");
    assert_ne!(final_manifest, first_replacement);
    assert_eq!(setup.count_all("preview"), before_previews + 2);
    assert_eq!(setup.status(&old), v1::ImportStatus::Cancelled);

    let items = setup.read_import(&final_manifest);
    let first_item = items
        .iter()
        .find(|i| i.source_path == FIRST)
        .expect("first");
    let second_item = items
        .iter()
        .find(|i| i.source_path == SECOND)
        .expect("second");
    assert_eq!(
        first_item.disposition,
        Some(v1::ImportItemDisposition::Skipped as i32)
    );
    assert_eq!(first_item.verified_existing_copy, Some(true));
    assert_eq!(
        second_item.disposition,
        Some(v1::ImportItemDisposition::Imported as i32)
    );
    let after_missions = setup
        .session
        .read_with(cx, |s, _| s.snapshot.missions.len());
    assert_eq!(after_missions - before_missions, 2);
}
