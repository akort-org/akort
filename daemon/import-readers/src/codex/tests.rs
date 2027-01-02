// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use crate::jsonl::tests::{folder, set_time, skipped};
use crate::tests::TempDir;

fn record(kind: &str, cwd: &str) -> String {
    format!("{{\"type\":\"{kind}\",\"payload\":{{\"cwd\":\"{cwd}\"}}}}\n")
}

mod folders {
    use super::*;

    #[test]
    fn reads_session_meta_across_nested_sessions_and_tracks_newest_time() {
        let tmp = TempDir::new("codex-folders");
        for (name, cwd, time) in [
            ("sessions/2026/05/01/a", "/alpha", 1_000_000_000_000),
            ("sessions/2026/05/02/b", "/alpha", 2_500_000_000_000),
            ("sessions/2026/05/02/c", "/beta", 2_000_000_000_000),
            ("old", "/gamma", 1_500_000_000_000),
        ] {
            let text = record("session_meta", cwd);
            set_time(&tmp.write(&format!(".codex/{name}.jsonl"), &text), time);
        }
        tmp.write(
            ".codex/session_index.jsonl",
            &record("session_meta", "/index"),
        );
        tmp.write(".codex/log/x.jsonl", &record("session_meta", "/log"));

        let reader = Codex::new(Some(tmp.path()));
        assert_eq!(reader.id(), SourceId::Codex);
        assert_eq!(reader.detect(), Detected::Found);
        let found = reader.folders().expect("folders");
        let expected = [
            folder("/alpha", 2_500_000_000_000),
            folder("/beta", 2_000_000_000_000),
            folder("/gamma", 1_500_000_000_000),
        ];
        assert_eq!((found.items, found.skipped), (expected.to_vec(), vec![]));
    }

    #[test]
    fn only_the_first_session_meta_names_the_folder() {
        let tmp = TempDir::new("codex-meta");
        let (turn, meta) = (
            record("turn_context", "/turn"),
            record("session_meta", " /meta "),
        );
        let parent = record("session_meta", "/parent");
        let without = "{\"type\":\"session_meta\",\"payload\":{}}\n";
        for (name, text) in [
            ("a", format!("{turn}{meta}{parent}")),
            ("b", turn),
            ("c", format!("{without}{parent}")),
        ] {
            tmp.write(&format!(".codex/sessions/{name}.jsonl"), &text);
        }
        let found = Codex::new(Some(tmp.path())).folders().expect("folders");
        let paths: Vec<_> = found.items.iter().map(|f| f.path.to_str()).collect();
        assert_eq!(paths, [Some(" /meta ")]);
        assert_eq!(skipped(&found), [("a file that names no folder", Some(2))]);
    }

    #[test]
    fn counts_compressed_empty_and_files_without_cwd() {
        let tmp = TempDir::new("codex-skip");
        tmp.write(".codex/sessions/2026/empty.jsonl", "");
        tmp.write(".codex/sessions/2026/old.jsonl.zst", "compressed");
        tmp.write(
            ".codex/sessions/2026/no.jsonl",
            "{\"type\":\"session_meta\"}\n",
        );
        tmp.write(".codex/auth.json", "made up");
        let deep = "d/".repeat(MAX_DEPTH);
        tmp.write(&format!(".codex/sessions/{deep}x.jsonl"), "");
        let found = Codex::new(Some(tmp.path())).folders().expect("folders");
        let expected = [
            ("a compressed chat file", Some(1)),
            ("a file that names no folder", Some(1)),
            ("a folder nested too deeply", Some(1)),
            ("a name that may hold a login", Some(1)),
            ("an empty file", Some(1)),
        ];
        assert_eq!((found.items.len(), skipped(&found)), (0, expected.to_vec()));
    }

    #[test]
    fn a_walk_that_stops_early_says_so_at_every_depth() {
        let tmp = TempDir::new("codex-cut");
        tmp.write(
            ".codex/sessions/2026/a.jsonl",
            &record("session_meta", "/a"),
        );
        let reader = Codex::new(Some(tmp.path()));
        let cut = vec![("more files than can be looked at", None)];
        // Three entries: `sessions`, `2026` and the file.
        for (budget, items, expected) in [
            (3, 1, vec![]),
            (2, 0, cut.clone()),
            (1, 0, cut.clone()),
            (0, 0, cut),
        ] {
            let found = reader.folders_within(budget).expect("folders");
            let seen = (found.items.len(), skipped(&found));
            assert_eq!(seen, (items, expected), "{budget}");
        }
    }

    #[test]
    fn a_search_that_stops_early_is_not_absent() {
        let tmp = TempDir::new("codex-search");
        tmp.write(".codex/config.toml", "");
        tmp.write(".codex/history.txt", "");
        let reader = Codex::new(Some(tmp.path()));
        let cut = Detected::Unreadable("more files than can be looked at");
        for (budget, expected) in [(2, Detected::Absent), (1, cut), (0, cut)] {
            assert_eq!(reader.state_within(budget), Ok(expected), "{budget}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_chat_that_is_no_regular_file_is_counted() {
        let tmp = TempDir::new("codex-kinds");
        let root = tmp.path().join(".codex");
        let reader = Codex::new(Some(tmp.path()));
        for folder in [&root, &root.join("sessions")] {
            // Gone into, this folder would give a chat.
            let inside = folder.join("folder.jsonl/inside.jsonl");
            std::fs::create_dir_all(inside.parent().expect("parent")).expect("folder");
            std::fs::write(&inside, record("session_meta", "/inside")).expect("write");
            crate::tests::make_pipe(&folder.join("pipe.jsonl"));
            std::os::unix::fs::symlink(inside, folder.join("link.jsonl")).expect("link");
            if folder == &root {
                assert_eq!(reader.detect(), Detected::Absent);
            }
        }
        crate::dir::opened::take();
        let found = reader.folders().expect("folders");
        let expected = vec![
            ("a file or folder that cannot be read", Some(4)),
            ("a link, which is not followed", Some(2)),
        ];
        assert_eq!((found.items.len(), skipped(&found)), (0, expected));
        assert_eq!(crate::dir::opened::take(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn linked_sessions_are_unreadable_and_not_absent() {
        let tmp = TempDir::new("codex-link");
        tmp.write("else/a.jsonl", &record("session_meta", "/a"));
        std::fs::create_dir_all(tmp.path().join(".codex")).expect("folder");
        let link = tmp.path().join(".codex/sessions");
        std::os::unix::fs::symlink(tmp.path().join("else"), link).expect("link");
        let reader = Codex::new(Some(tmp.path()));
        let reason = "a link, which is not followed";
        assert_eq!(reader.detect(), Detected::Unreadable(reason));
        let found = reader.folders().expect("folders");
        assert_eq!(
            (found.items.len(), skipped(&found)),
            (0, vec![(reason, Some(1))])
        );
    }

    #[test]
    fn threads_title_and_read_are_unsupported() {
        crate::jsonl::tests::assert_lists_only_folders(&Codex::new(None));
    }
}
