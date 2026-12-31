//! Files that are no images: dropped, pasted and picked into the composer, and refused by name.

use std::path::PathBuf;

use akort_client::shadow::atlas::{AGENT_COORDINATOR, MISSION_LIVE, THREAD_COORDINATOR};
use akort_gpui::session::AgentTarget;
use akort_gpui::views::agent_chat::{
    IncomingAttachment, clear_staged_attachments, stage_in_background, staged_attachments,
};
use gpui::{
    ClipboardEntry, ClipboardItem, ExternalPaths, FileDropEvent, Modifiers, TestAppContext,
};

use super::TempDir;
use super::host::{drain_async, intercepted_session};
use crate::harness::{Harness, focus_coordinator, open_harness};

const PASTE_KEY: &str = if cfg!(target_os = "macos") {
    "cmd-v"
} else {
    "ctrl-v"
};
const FILES: [(&str, &[u8], &str); 5] = [
    ("main.rs", b"fn main() {}", "RS"),
    ("paper.pdf", b"%PDF-1.7\n\0", "PDF"),
    ("home.akd", b"frame", "AKD"),
    ("card.akdesign", b"frame", "AKDESIGN"),
    ("hero.fig", b"fig-kiwi\0", "FIG"),
];
const WAYS: [fn(&mut Harness, &[PathBuf]); 3] = [drop_files, paste_files, pick_files];

fn external(files: &[PathBuf]) -> ExternalPaths {
    let mut paths = ExternalPaths::default();
    paths.0.extend(files.iter().cloned());
    paths
}

fn drop_files(h: &mut Harness, files: &[PathBuf]) {
    let send = h.vcx.debug_bounds("composer-queue").expect("Send is drawn");
    let mut position = send.center();
    position.x = send.left() - gpui::px(4.0);
    let paths = external(files);
    // gpui drops nothing after a key press until the mouse has moved.
    h.vcx.simulate_mouse_move(position, None, Modifiers::none());
    h.vcx
        .simulate_event(FileDropEvent::Entered { position, paths });
    h.vcx.simulate_event(FileDropEvent::Submit { position });
    h.vcx.run_until_parked();
}

fn paste_files(h: &mut Harness, files: &[PathBuf]) {
    focus_coordinator(h);
    let entries = vec![ClipboardEntry::ExternalPaths(external(files))];
    h.vcx
        .update(|_, cx| cx.write_to_clipboard(ClipboardItem { entries }));
    h.vcx.simulate_keystrokes(PASTE_KEY);
    h.vcx.run_until_parked();
}

fn pick_files(h: &mut Harness, files: &[PathBuf]) {
    let attach = h
        .vcx
        .debug_bounds("composer-queue-attach")
        .expect("Attach is drawn");
    h.vcx.simulate_click(attach.center(), Modifiers::none());
    assert!(h.vcx.did_prompt_for_paths());
    h.vcx.simulate_path_prompt_response(|options| {
        assert!(options.files && options.multiple && !options.directories);
        Some(files.to_vec())
    });
    h.vcx.run_until_parked();
}

/// Empties the composer and dismisses the messages, so that none covers it.
fn reset(h: &mut Harness) {
    h.session.update(&mut h.vcx, |s, cx| {
        clear_staged_attachments(THREAD_COORDINATOR, cx);
        s.clear_toasts_for_test();
        cx.notify();
    });
    h.vcx.run_until_parked();
}

fn staged(h: &mut Harness) -> Vec<(String, String)> {
    let staged = h
        .vcx
        .update(|_, cx| staged_attachments(THREAD_COORDINATOR, cx));
    staged
        .into_iter()
        .map(|entry| (entry.name, entry.kind.summary()))
        .collect()
}

fn refusals(h: &Harness) -> Vec<String> {
    h.session.read_with(&h.vcx, |s, _| {
        let details = s.toasts.iter().filter_map(|toast| toast.detail.as_ref());
        details.map(ToString::to_string).collect()
    })
}

#[gpui::test]
fn code_pdfs_and_designs_can_be_dropped_pasted_and_picked(cx: &mut TestAppContext) {
    let temp = TempDir::new("files");
    let paths = FILES.map(|(name, bytes, _)| {
        let path = temp.path().join(name);
        std::fs::write(&path, bytes).expect("write file");
        path
    });
    let expected = FILES.map(|(name, _, label)| (name.to_owned(), label.to_owned()));
    let mut h = open_harness(cx);
    for attach in WAYS {
        attach(&mut h, &paths);
        assert_eq!(staged(&mut h), expected);
        assert!(refusals(&h).is_empty());
        reset(&mut h);
    }
}

#[gpui::test]
fn a_binary_a_folder_and_an_oversized_file_are_refused_by_name(cx: &mut TestAppContext) {
    let temp = TempDir::new("refused-files");
    let [binary, folder, large] =
        ["tool.bin", "assets", "log.txt"].map(|name| temp.path().join(name));
    std::fs::write(&binary, b"\x7fELF\0").expect("write binary");
    std::fs::create_dir(&folder).expect("create folder");
    std::fs::write(&large, "a".repeat(1024 * 1024 + 1)).expect("write large text");

    let mut h = open_harness(cx);
    for attach in WAYS {
        attach(&mut h, &[binary.clone(), folder.clone(), large.clone()]);
        assert!(staged(&mut h).is_empty());
        assert_eq!(
            refusals(&h),
            [
                "tool.bin: not an image, PDF, design or text file",
                "assets: folders cannot be attached",
                "log.txt: larger than 1 MB",
            ]
        );
        reset(&mut h);
    }
}

#[gpui::test]
fn files_are_uploaded_unchanged_under_their_name_and_type(cx: &mut TestAppContext) {
    let temp = TempDir::new("upload-files");
    let items = FILES.map(|(name, bytes, _)| {
        let path = temp.path().join(name);
        std::fs::write(&path, bytes).expect("write file");
        IncomingAttachment::File(path)
    });
    let (rt, session, intercept, store) = intercepted_session(cx);
    let target = AgentTarget {
        mission_id: MISSION_LIVE.to_owned(),
        agent_id: AGENT_COORDINATOR.to_owned(),
        thread_id: THREAD_COORDINATOR.to_owned(),
    };
    session.update(cx, |_, cx| {
        stage_in_background(&target, items.to_vec(), "Rejected", cx);
    });
    cx.run_until_parked();
    drain_async(&rt, cx);

    let mut uploads = intercept.uploads();
    uploads.sort_by(|a, b| a.filename.cmp(&b.filename));
    let sent: Vec<_> = uploads
        .iter()
        .map(|upload| (upload.filename.as_str(), upload.media_type.as_str()))
        .collect();
    assert_eq!(
        sent,
        [
            ("card.akdesign", "application/vnd.akort.akdesign"),
            ("hero.fig", "application/octet-stream"),
            ("home.akd", "application/vnd.akort.akd"),
            ("main.rs", "text/plain"),
            ("paper.pdf", "application/pdf"),
        ]
    );
    for (name, bytes, _) in FILES {
        let upload = uploads.iter().find(|upload| upload.filename == name);
        assert_eq!(upload.expect(name).data, bytes, "{name}");
    }
    cx.update(|cx| clear_staged_attachments(THREAD_COORDINATOR, cx));
    store.close();
}
