use gpui::TestAppContext;

use super::*;
use akort_ui_session::test_support::{TestDir, test_session};

fn write_login(dir: &TestDir) {
    std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
    std::fs::write(
        dir.path().join(".claude/.credentials.json"),
        r#"{"claudeAiOauth":{"refreshToken":"r"}}"#,
    )
    .unwrap();
}

#[gpui::test]
fn the_search_runs_in_the_background_and_a_stale_result_is_refused(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let session = test_session(cx, true);
    cx.update(|cx| search_accounts_in_for_tests(dir.path(), cx));
    let look = |cx: &mut TestAppContext| {
        session.update(cx, |s, cx| {
            let view = step_view(s, cx);
            (view.stage, view.rows.len())
        })
    };
    use super::super::copy::Stage::{Checking, Empty, Found};
    assert_eq!(look(cx), (Checking, 0), "nothing was read on this thread");
    assert_eq!(look(cx), (Checking, 0));
    cx.run_until_parked();
    assert_eq!(look(cx), (Empty, 0));

    write_login(&dir);
    assert_eq!(look(cx), (Empty, 0), "nothing is read again by itself");
    session.update(cx, |_, cx| check_again(cx));
    assert_eq!(look(cx), (Checking, 0));
    session.update(cx, |_, cx| check_again(cx));
    cx.run_until_parked();
    assert_eq!(look(cx).0, Checking, "the older search does not count");
    cx.run_until_parked();
    assert_eq!(look(cx), (Found, 1));
}

#[gpui::test]
fn another_session_starts_over(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    write_login(&dir);
    let (first, second) = (test_session(cx, true), test_session(cx, true));
    cx.update(|cx| search_accounts_in_for_tests(dir.path(), cx));
    first.update(cx, |s, cx| {
        step_view(s, cx);
    });
    cx.run_until_parked();
    first.update(cx, |s, cx| {
        assert_eq!(step_view(s, cx).ticked(), 1);
        found_mut("found-claude", cx).unwrap().ticked = false;
        assert_eq!(step_view(s, cx).ticked(), 0);
    });
    second.update(cx, |s, cx| {
        step_view(s, cx);
    });
    cx.run_until_parked();
    second.update(cx, |s, cx| assert_eq!(step_view(s, cx).ticked(), 1));
}

#[gpui::test]
fn the_demo_reads_nothing_from_this_computer(cx: &mut TestAppContext) {
    let dir = TestDir::new();
    let session = test_session(cx, false);
    cx.update(|cx| search_accounts_in_for_tests(dir.path(), cx));
    session.update(cx, |s, cx| assert_eq!(step_view(s, cx).ticked(), 2));
}

#[gpui::test]
fn a_test_never_searches_the_home_of_whoever_runs_it(cx: &mut TestAppContext) {
    let never = || panic!("the real home was asked for");
    let executor = cx.background_executor.clone();
    assert_eq!(home_to_search(None, &executor, never), None);
    let told = PathBuf::from("told");
    assert_eq!(
        home_to_search(Some(told.clone()), &executor, never),
        Some(told)
    );

    let session = test_session(cx, true);
    session.update(cx, |s, cx| {
        step_view(s, cx);
    });
    cx.run_until_parked();
    session.update(cx, |s, cx| assert!(step_view(s, cx).is_sign_in_only()));
}
