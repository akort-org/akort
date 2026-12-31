use std::fs;
use std::sync::Arc;

use gpui::{Entity, Global, TestAppContext};

use super::*;
use crate::session::BackgroundMode;
use crate::test_support::{TestDir, test_session};

const PROJECT: &str = "project-offer";
const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
const SHARED: Launch = Launch::Send(WorktreePolicy::SharedCheckout);
const ISOLATED: Launch = Launch::Send(WorktreePolicy::IsolatedPerLane);

#[derive(Default)]
struct Form {
    form: WorktreeForm,
    resumed: Vec<(String, Launch)>,
}

impl Global for Form {}

fn form_of(_: EntityId, cx: &mut App) -> &mut WorktreeForm {
    &mut cx.default_global::<Form>().form
}

fn resume(session: &mut DesktopSession, prompt: String, cx: &mut Context<DesktopSession>) {
    let place = Place::of(session, Some(PROJECT), &[]);
    let launched = launch(place, &prompt, true, form_of, resume, cx);
    cx.default_global::<Form>().resumed.push((prompt, launched));
}

fn repository(dir: &Path, with_commit: bool) {
    for part in ["objects", "refs/heads"] {
        fs::create_dir_all(dir.join(".git").join(part)).expect("a git folder");
    }
    fs::write(dir.join(".git/HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    if with_commit {
        commit(dir);
    }
}

fn commit(dir: &Path) {
    fs::write(dir.join(".git/refs/heads/main"), HASH).expect("a branch");
}

/// A session on this machine whose project lies in `folder`.
fn session_at(folder: &Path, cx: &mut TestAppContext) -> Entity<DesktopSession> {
    let session = test_session(cx, true);
    session.update(cx, |session, _| {
        session.background = Some(BackgroundMode::new(false));
        let project = v1::Project {
            workspace_ref: Some(v1::Ref {
                kind: "dir_binding".to_owned(),
                id: folder.display().to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let snapshot = Arc::make_mut(&mut session.snapshot);
        Arc::make_mut(&mut snapshot.projects).insert(PROJECT.to_owned(), project);
    });
    session
}

fn start(session: &Entity<DesktopSession>, folders: &[String], cx: &mut TestAppContext) -> Launch {
    session.update(cx, |session, cx| {
        let place = Place::of(session, Some(PROJECT), folders);
        launch(place, "Go", false, form_of, resume, cx)
    })
}

fn show(session: &Entity<DesktopSession>, folders: &[String], cx: &mut TestAppContext) {
    session.update(cx, |session, cx| {
        follow(
            Place::of(session, Some(PROJECT), folders),
            form_of,
            resume,
            cx,
        );
    });
    cx.run_until_parked();
}

fn shown(cx: &mut TestAppContext) -> (WorktreePolicy, Option<&'static str>) {
    cx.update(|cx| {
        let form = &cx.default_global::<Form>().form;
        (form.policy(), form.reason())
    })
}

fn resumed(cx: &mut TestAppContext) -> Vec<(String, Launch)> {
    cx.update(|cx| std::mem::take(&mut cx.default_global::<Form>().resumed))
}

#[gpui::test]
fn every_folder_starts_with_what_works_there_and_why(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let at = |name: &str| dir.path().join(name);
    fs::create_dir_all(at("plain")).expect("a folder");
    repository(&at("fresh"), false);
    fs::create_dir_all(at("linked")).expect("a folder");
    fs::write(at("linked/.git"), "gitdir: elsewhere\n").expect("a git file");
    repository(&at("good"), true);
    fs::create_dir_all(at("good/packages/app")).expect("a subfolder");

    let only = |reason| (WorktreePolicy::SharedCheckout, Some(reason));
    for (folder, expected) in [
        ("plain", only("This folder is not a Git repository")),
        (
            "fresh",
            only("Make a first commit to work on separate copies"),
        ),
        (
            "linked",
            only("This is already a separate copy. Use the main repository for new ones"),
        ),
        ("good/packages/app", (WorktreePolicy::IsolatedPerLane, None)),
    ] {
        let session = session_at(&at(folder), cx);
        show(&session, &[], cx);
        assert_eq!(shown(cx), expected, "{folder}");
    }

    let session = session_at(&at("good"), cx);
    let both = ["a", "b"].map(|name| at("good").join(name).display().to_string());
    show(&session, &both, cx);
    assert_eq!(shown(cx), only(SEVERAL_FOLDERS));
    assert_eq!(start(&session, &both, cx), SHARED);
}

#[gpui::test]
fn a_launch_waits_for_the_check_and_goes_on_only_where_it_works(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let session = session_at(dir.path(), cx);
    assert_eq!(start(&session, &[], cx), Launch::Wait);
    cx.run_until_parked();
    let went_on = resumed(cx);
    let [(prompt, launched)] = went_on.as_slice() else {
        panic!("one launch goes on");
    };
    assert_eq!(prompt, "Go");
    assert!(matches!(launched, Launch::Refuse(_)), "{launched:?}");
    assert_eq!(start(&session, &[], cx), SHARED, "its reason was shown");

    let good = dir.path().join("good");
    repository(&good, true);
    let session = session_at(&good, cx);
    assert_eq!(start(&session, &[], cx), Launch::Wait);
    cx.run_until_parked();
    assert_eq!(resumed(cx), [("Go".to_owned(), ISOLATED)]);
}

#[gpui::test]
fn a_choice_of_the_owner_is_kept_and_checked_again(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    repository(dir.path(), false);
    let session = session_at(dir.path(), cx);
    show(&session, &[], cx);
    cx.update(|cx| cx.default_global::<Form>().form.toggle());
    show(&session, &[], cx);
    let (policy, reason) = shown(cx);
    assert_eq!(policy, WorktreePolicy::IsolatedPerLane);
    assert!(reason.is_some(), "the choice stays beside its reason");
    cx.update(|cx| assert!(cx.default_global::<Form>().form.needs_project_folder()));

    assert_eq!(start(&session, &[], cx), Launch::Wait);
    cx.run_until_parked();
    assert!(matches!(&resumed(cx)[..], [(_, Launch::Refuse(_))]));

    commit(dir.path());
    assert_eq!(start(&session, &[], cx), Launch::Wait);
    cx.run_until_parked();
    assert_eq!(resumed(cx), [("Go".to_owned(), ISOLATED)]);

    cx.update(|cx| cx.default_global::<Form>().form.use_project_folder());
    assert_eq!(start(&session, &[], cx), SHARED);
}

#[gpui::test]
fn another_choice_or_place_ends_the_waiting(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let session = session_at(dir.path(), cx);
    assert_eq!(start(&session, &[], cx), Launch::Wait);
    cx.update(|cx| cx.default_global::<Form>().form.use_project_folder());
    cx.run_until_parked();
    assert!(resumed(cx).is_empty());

    let session = session_at(dir.path(), cx);
    cx.update(|cx| cx.set_global(Form::default()));
    assert_eq!(start(&session, &[], cx), Launch::Wait);
    let elsewhere = [dir.path().join("sub").display().to_string()];
    show(&session, &elsewhere, cx);
    assert!(resumed(cx).is_empty());
}

#[gpui::test]
fn a_folder_of_another_machine_is_left_to_its_host(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let session = session_at(dir.path(), cx);
    session.update(cx, |session, _| session.background = None);
    assert_eq!(start(&session, &[], cx), ISOLATED);
}

#[test]
fn only_a_refused_separate_copy_offers_the_project_folder() {
    let refused =
        "create thread: blocked (/x is not in a git repository; use a shared mission instead)";
    let mut form = WorktreeForm::default();
    assert!(form.note_failure(WorktreePolicy::IsolatedPerLane, refused));
    assert!(form.needs_project_folder());
    assert!(!form.note_failure(WorktreePolicy::IsolatedPerLane, "create thread: not found"));
    assert!(!form.note_failure(WorktreePolicy::SharedCheckout, refused));
    assert!(!form.needs_project_folder());
}

#[test]
fn every_refusal_of_the_daemon_to_isolate_ends_with_the_known_advice() {
    let source =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../daemon/runtime/src/bound/mission.rs");
    let source = fs::read_to_string(&source).expect("the daemon's check");
    let refusals: Vec<&str> = source.split("refuse_isolated(format!(").skip(1).collect();
    assert!(refusals.len() >= 9, "{} refusals", refusals.len());
    for refusal in refusals {
        assert!(refusal.contains(DAEMON_ADVICE), "{refusal}");
    }
}
