// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::io::{Read, Write};

use akort_daemon_kernel::test_support::TempDir;
use serde_json::json;

use super::*;
use crate::import::snapshots::dir::Dir;
use crate::import::t3::tests::logs::logged;

const MANAGED: &str = "<t3_context version=\"1\">x</t3_context>\nDo it";

fn opened(at: &TempDir, content: &str) -> SessionFile {
    let root = fs::canonicalize(&at.0).unwrap();
    fs::write(root.join("s.jsonl"), content).unwrap();
    SessionFile::open(&Dir::open(&root).unwrap(), "s.jsonl").unwrap()
}

fn message(role: &str, text: &str) -> String {
    format!("{}\n", json!({"role": role, "text": text}))
}

/// Reads as a source does: until the opening is settled and the counted start is read.
fn collect(records: &mut HeadRecords<'_>) -> (Opening, Vec<Option<bool>>) {
    let mut opening = Opening::default();
    let mut seen = Vec::new();
    while let Some(line) = records.read_next(opening.settled()) {
        let HeadLine::Record { value, counted } = line else {
            seen.push(None);
            continue;
        };
        seen.push(Some(counted));
        let text = value["text"].as_str().unwrap();
        match value["role"].as_str().unwrap() {
            "user" => opening.user(text, true),
            "assistant" => opening.assistant(),
            _ => {}
        }
    }
    (opening, seen)
}

#[test]
fn a_title_beyond_the_counted_start_is_found_and_ends_the_read() {
    let at = TempDir::new("head-far");
    let content = [
        message("meta", "small"),
        message("meta", &"x".repeat(100 * 1024)),
        message("user", "Fix the build"),
        message("assistant", "Done"),
        message("user", "never read"),
    ]
    .concat();
    let file = opened(&at, &content);
    let budget = ReadBudget::for_scan();
    let (opening, seen) = collect(&mut budget.open(&file, MAX_HEAD_BYTES).unwrap());
    assert_eq!(seen, [Some(true), Some(false), Some(false), Some(false)]);
    assert!(opening.settled() && !opening.is_managed());
    assert_eq!(opening.into_title().as_deref(), Some("Fix the build"));
}

#[test]
fn a_managed_block_beyond_the_counted_start_is_found() {
    let at = TempDir::new("head-managed");
    let content = message("meta", &"x".repeat(80 * 1024)) + &message("user", MANAGED);
    let file = opened(&at, &content);
    let budget = ReadBudget::for_scan();
    let (opening, _) = collect(&mut budget.open(&file, MAX_HEAD_BYTES).unwrap());
    assert!(opening.is_managed());
}

#[test]
fn a_settled_read_stops_at_the_counted_start() {
    let at = TempDir::new("head-settled");
    let start = message("user", "Title") + &message("assistant", "Hi");
    let content = start + &message("user", &"y".repeat(1000)).repeat(500);
    let file = opened(&at, &content);
    let budget = ReadBudget::for_scan();
    let before = budget.left();
    let (_, seen) = collect(&mut budget.open(&file, MAX_HEAD_BYTES).unwrap());
    assert!(seen.iter().all(|counted| *counted == Some(true)));
    assert_eq!(before - budget.left(), COUNTED_BYTES);
}

#[test]
fn records_too_long_or_cut_are_unread_and_counted_once_per_read() {
    let at = TempDir::new("head-long");
    let long = message("user", &"z".repeat(MAX_JSONL_LINE_BYTES));
    let file = opened(&at, &(long.clone() + &message("meta", "after") + &long));
    let (seen, log) = logged(|| {
        let budget = ReadBudget::for_scan();
        let mut records = budget.open(&file, MAX_HEAD_BYTES).unwrap();
        collect(&mut records).1
    });
    assert_eq!(seen, [None, Some(false), None]);
    let warning = "reason=\"session_header_unread\" records=2";
    assert_eq!(log.matches(warning).count(), 1, "{log}");
    assert!(!log.contains("session_header_budget"), "{log}");
}

#[test]
fn an_exhausted_budget_decides_nothing_and_counts_every_file_left() {
    let at = TempDir::new("head-budget");
    let file = opened(&at, &message("user", &"w".repeat(500)));
    let ((), log) = logged(|| {
        let budget = ReadBudget::new(100);
        for expected in [1, 0] {
            let mut records = budget.open(&file, MAX_HEAD_BYTES).unwrap();
            let (opening, seen) = collect(&mut records);
            assert!(records.ran_out());
            assert_eq!(seen, vec![None; expected]);
            assert!(!opening.settled());
        }
        assert_eq!(budget.left(), 0);
    });
    assert!(
        log.contains("reason=\"session_header_budget\" files=2"),
        "{log}"
    );
}

#[test]
fn a_file_that_grows_is_read_to_its_length_at_open() {
    let at = TempDir::new("head-grow");
    let first = message("user", "one");
    let file = opened(&at, &first);
    let mut writer = fs::OpenOptions::new()
        .append(true)
        .open(at.0.join("s.jsonl"))
        .unwrap();
    writer.write_all(message("user", "two").as_bytes()).unwrap();

    let budget = ReadBudget::for_scan();
    let (_, seen) = collect(&mut budget.open(&file, MAX_HEAD_BYTES).unwrap());
    assert_eq!(seen, [Some(true)]);
    let (mut tail, cut) = file.tail(MAX_HEAD_BYTES).unwrap();
    let mut text = String::new();
    tail.read_to_string(&mut text).unwrap();
    assert_eq!((text, cut), (first, false));
}

#[test]
fn only_messages_before_the_first_answer_tell_who_started_a_session() {
    let mut late = Opening::default();
    late.user("<system-reminder>only this</system-reminder>", true);
    late.assistant();
    assert!(!late.settled(), "a later message can still be the title");
    late.user(MANAGED, true);
    assert!(!late.is_managed() && late.settled());

    let mut developer = Opening::default();
    developer.instructions(MANAGED);
    assert!(developer.is_managed() && developer.settled());

    let mut meta = Opening::default();
    meta.user("a caveat", false);
    assert_eq!(meta.into_title(), None);

    let mut weak = Opening::default();
    weak.user("<runtime_info>x</runtime_info> Hello", true);
    assert!(weak.is_ownership_unknown() && !weak.is_managed());
    let plain = Opening::default();
    assert!(!plain.is_ownership_unknown());
}

#[test]
fn umcode_folders_require_a_child_inside_worktrees_or_scratch() {
    for managed in [
        "/home/u/.t3/worktrees/p/w",
        "C:\\u\\.t3\\worktrees\\p",
        "/home/u/.t3/scratch/2026-12-28-plain",
        "C:\\u\\.t3\\scratch\\2026-12-28-plain",
        "C:\\u/.t3\\scratch/foo",
        "/repo/.t3/worktrees/temp/../other",
        "/repo/.t3/other/../worktrees/p",
        "C:\\repo\\.t3\\worktrees\\temp\\..\\other",
        "C:\\..\\..\\.t3\\worktrees\\p",
        "/../../.t3/scratch/item",
    ] {
        assert!(is_umcode_folder(managed), "{managed}");
    }
    for own in [
        "/home/u/.t3/worktrees",
        "/home/u/.t3/worktrees/",
        "/home/u/.t3/worktrees/.",
        "/home/u/.t3/worktrees/..",
        "/repo/.t3/worktrees/temp/..",
        "/repo/.t3/worktrees/temp/../../main",
        "/repo/.t3/worktrees/temp/../../../main",
        "C:\\repo\\.t3\\worktrees\\temp\\..\\..\\main",
        "/home/u/.t3/scratch",
        "/home/u/.t3/scratch/",
        "C:\\u\\.t3\\worktrees\\",
        "C:\\u\\.t3\\scratch",
        "/home/u/worktrees/p",
        "/u/.t3/x/worktrees/p",
        "/home/u/.t3/worktrees_other/p",
        "/home/u/.t3/scratch_other/p",
    ] {
        assert!(!is_umcode_folder(own), "{own}");
    }
    assert!(!is_managed_cwd(None));
    let named_inside = (
        "/home/u/.t3/scratch/link".to_owned(),
        "/home/u/real".to_owned(),
    );
    let canonical_inside = (
        "/home/u/alias/item".to_owned(),
        "/home/u/.t3/scratch/item".to_owned(),
    );
    let both_outside = ("/home/u/a".to_owned(), "/home/u/b".to_owned());
    assert!(is_managed_cwd(Some(&named_inside)));
    assert!(is_managed_cwd(Some(&canonical_inside)));
    assert!(!is_managed_cwd(Some(&both_outside)));
}

#[test]
fn a_runtime_note_marks_the_session_only_as_the_last_block() {
    let note = "<runtime_info>In case you're asked: you are running in T3 Code through the Codex harness. No need to mention this otherwise.</runtime_info>";
    let quote = "> what I read:";
    let opened = |content: serde_json::Value, is_answered: bool| {
        let mut opening = Opening::default();
        if is_answered {
            opening.assistant();
        }
        opening.blocks(Some(&content));
        opening.is_managed()
    };
    let text = |text: &str| serde_json::json!({"type": "text", "text": text});
    assert!(opened(serde_json::json!([text(quote), text(note)]), false));
    assert!(!opened(serde_json::json!([text(quote), text(note)]), true));
    let linking =
        format!("{note}\n\n<pull_request_linking>\nLink each PR\n</pull_request_linking>");
    assert!(opened(
        serde_json::json!([text("Fix it"), text(&linking)]),
        false
    ));
    for fence in ["```", "~~~"] {
        let open = format!("Review this captured prompt:\n{fence}xml");
        let captured = serde_json::json!([text(&open), text(note), text(fence)]);
        assert!(!opened(captured, false), "{fence}");
        let unclosed = serde_json::json!([text(&open), text(note)]);
        assert!(!opened(unclosed, false), "{fence}");
    }
    assert!(!opened(
        serde_json::json!([text("Explain:"), text(note), text("Why?")]),
        false
    ));
    let joined = format!("{quote}\n{note}");
    assert!(!opened(
        serde_json::json!([text(&joined), text("more")]),
        false
    ));
    assert!(!opened(serde_json::json!(joined), false));
}
