use std::path::Path;

use gpui::{Entity, TestAppContext};

use super::*;
use crate::composer::inputs::prune_unmounted_composers;
use crate::session::AgentPresentation;
use crate::test_support::{TestDir, test_session};

const SVG: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8"/></svg>"#;

fn target(thread_id: &str) -> AgentTarget {
    AgentTarget {
        mission_id: "mission".to_owned(),
        agent_id: "agent".to_owned(),
        thread_id: thread_id.to_owned(),
    }
}

fn file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, bytes).expect("write file");
    path
}

fn drop_files(
    session: &Entity<DesktopSession>,
    thread_id: &str,
    paths: &[&PathBuf],
    cx: &mut TestAppContext,
) {
    let items = paths
        .iter()
        .map(|path| IncomingAttachment::File((*path).clone()))
        .collect();
    session.update(cx, |_, cx| {
        stage_in_background(&target(thread_id), items, "Rejected", cx);
    });
}

fn reading_names(thread_id: &str, cx: &TestAppContext) -> Vec<String> {
    cx.read(|cx| reading_attachments(thread_id, cx))
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

fn staged_names(thread_id: &str, cx: &TestAppContext) -> Vec<String> {
    cx.read(|cx| staged_attachments(thread_id, cx))
        .into_iter()
        .map(|entry| entry.name)
        .collect()
}

fn toasts(session: &Entity<DesktopSession>, cx: &TestAppContext) -> Vec<(String, String)> {
    session.read_with(cx, |s, _| {
        s.toasts
            .iter()
            .map(|toast| {
                let detail = toast.detail.as_ref().map(ToString::to_string);
                (toast.title.to_string(), detail.unwrap_or_default())
            })
            .collect()
    })
}

#[gpui::test]
fn a_drop_shows_chips_at_once_and_lands_on_the_thread_it_was_dropped_on(cx: &mut TestAppContext) {
    let temp = TestDir::new();
    let (a, b) = (
        file(temp.path(), "a.svg", SVG),
        file(temp.path(), "b.svg", SVG),
    );
    let session = test_session(cx, false);

    drop_files(&session, "thread-a", &[&a, &b], cx);
    assert_eq!(reading_names("thread-a", cx), ["a.svg", "b.svg"]);
    assert!(staged_names("thread-a", cx).is_empty());

    cx.update(|cx| prune_unmounted_composers(AgentPresentation::Inline, Some("thread-b"), cx));
    cx.run_until_parked();
    assert!(reading_names("thread-a", cx).is_empty());
    assert_eq!(staged_names("thread-a", cx), ["a.svg", "b.svg"]);
    assert!(staged_names("thread-b", cx).is_empty());
}

#[gpui::test]
fn removing_a_reading_chip_drops_only_that_file(cx: &mut TestAppContext) {
    let temp = TestDir::new();
    let (a, b) = (
        file(temp.path(), "a.svg", SVG),
        file(temp.path(), "b.svg", SVG),
    );
    let session = test_session(cx, false);
    drop_files(&session, "thread-a", &[&a, &b], cx);
    let first = cx.read(|cx| reading_attachments("thread-a", cx)[0].id.clone());
    assert!(cx.update(|cx| remove_reading_attachment("thread-a", &first, cx)));
    cx.run_until_parked();
    assert_eq!(staged_names("thread-a", cx), ["b.svg"]);
    assert!(toasts(&session, cx).is_empty());

    drop_files(&session, "thread-a", &[&a], cx);
    cx.update(|cx| clear_staged_attachments("thread-a", cx));
    cx.run_until_parked();
    assert!(staged_names("thread-a", cx).is_empty());
}

#[gpui::test]
async fn removing_a_chip_ends_the_wait_for_a_read_that_never_returns(cx: &mut TestAppContext) {
    let (wanted, removed) = oneshot::channel();
    cx.update(|cx| {
        let entry = ReadingEntry {
            chip: ReadingAttachment {
                id: "stalled".to_owned(),
                name: "a.svg".to_owned(),
            },
            _wanted: wanted,
        };
        let state = cx.default_global::<ComposerAttachmentsState>();
        state.reading.insert("thread-a".to_owned(), vec![entry]);
    });
    assert!(cx.update(|cx| remove_reading_attachment("thread-a", "stalled", cx)));
    let read = unless_removed(removed, std::future::pending::<()>()).await;
    assert_eq!(read, None);
}

#[gpui::test]
fn sending_waits_while_a_file_is_read(cx: &mut TestAppContext) {
    let temp = TestDir::new();
    let a = file(temp.path(), "a.svg", SVG);
    let session = test_session(cx, false);
    drop_files(&session, "thread-a", &[&a], cx);
    session.update(cx, |s, cx| {
        StagedComposerAttachment::submit_for_target(s, &target("thread-a"), "look", cx);
        assert!(!s.is_submitting("thread-a", cx));
    });
    assert_eq!(
        toasts(&session, cx)[0].0,
        "Waiting for attachments to be read…"
    );
    cx.run_until_parked();
    assert_eq!(staged_names("thread-a", cx), ["a.svg"], "nothing is lost");
}

#[gpui::test]
fn rejected_files_are_reported_and_the_rest_still_lands(cx: &mut TestAppContext) {
    let temp = TestDir::new();
    let bad = file(
        temp.path(),
        "bad.svg",
        br#"<svg><script>x()</script></svg>"#,
    );
    let good = file(temp.path(), "good.svg", SVG);
    let folder = temp.path().join("folder.png");
    std::fs::create_dir(&folder).expect("folder");
    let session = test_session(cx, false);

    drop_files(&session, "thread-a", &[&bad, &folder, &good], cx);
    cx.run_until_parked();
    assert_eq!(staged_names("thread-a", cx), ["good.svg"]);
    assert!(reading_names("thread-a", cx).is_empty());
    let shown = toasts(&session, cx);
    assert_eq!(shown.len(), 2);
    assert_eq!(shown[0].0, "Rejected");
    assert!(shown[0].1.starts_with("bad.svg: "), "{}", shown[0].1);
    assert_eq!(shown[1].1, "folder.png: folders cannot be attached");
}

#[gpui::test]
fn a_drop_past_the_limit_keeps_what_fits_and_says_so(cx: &mut TestAppContext) {
    let temp = TestDir::new();
    let names: Vec<String> = (0..MAX_STAGED_ATTACHMENTS + 3)
        .map(|n| format!("{n}.svg"))
        .collect();
    let files: Vec<PathBuf> = names
        .iter()
        .map(|name| file(temp.path(), name, SVG))
        .collect();
    let session = test_session(cx, false);
    drop_files(&session, "thread-a", &files.iter().collect::<Vec<_>>(), cx);
    cx.run_until_parked();
    assert_eq!(staged_names("thread-a", cx).len(), MAX_STAGED_ATTACHMENTS);
    assert!(reading_names("thread-a", cx).is_empty());
    let shown = toasts(&session, cx);
    assert_eq!(shown.len(), 3, "each file that did not fit is named");
    for ((_, detail), name) in shown.into_iter().zip(&names[MAX_STAGED_ATTACHMENTS..]) {
        assert_eq!(
            detail,
            format!("{name}: attachment limit of {MAX_STAGED_ATTACHMENTS} reached")
        );
    }
}

#[gpui::test]
fn many_refusals_are_all_named_in_a_few_messages(cx: &mut TestAppContext) {
    let temp = TestDir::new();
    let names: Vec<String> = (0..7).map(|n| format!("{n}.bin")).collect();
    let files: Vec<PathBuf> = names
        .iter()
        .map(|name| file(temp.path(), name, b"\0"))
        .collect();
    let session = test_session(cx, false);
    drop_files(&session, "thread-a", &files.iter().collect::<Vec<_>>(), cx);
    cx.run_until_parked();
    let shown = toasts(&session, cx);
    assert_eq!(shown.len(), MAX_REFUSAL_TOASTS);
    assert!(shown[3].1.starts_with("4 more files: "), "{}", shown[3].1);
    let said: String = shown.into_iter().map(|(_, detail)| detail).collect();
    for name in names {
        assert!(said.contains(&name), "{name} in {said}");
    }
}
