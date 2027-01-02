// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use crate::jsonl::tests::{folder, set_time, skipped};
use crate::tests::TempDir;

fn chat(cwd: &str) -> String {
    format!("{{\"type\":\"user\",\"cwd\":\"{cwd}\"}}\n")
}

mod folders {
    use super::*;

    #[test]
    fn cwd_in_file_decides_not_folder_name_and_falls_back_to_next_file() {
        let tmp = TempDir::new("claude-cwd");
        let first = tmp.write(
            ".claude/projects/-other/a.jsonl",
            "{\"type\":\"summary\"}\n",
        );
        let second = tmp.write(".claude/projects/-other/b.jsonl", &chat("/real "));
        set_time(&first, 2_000_000_000_000);
        set_time(&second, 1_500_000_000_000);

        let reader = Claude::new(Some(tmp.path()));
        assert_eq!(reader.id(), SourceId::ClaudeCode);
        assert_eq!(reader.detect(), Detected::Found);
        let found = reader.folders().expect("folders");
        assert_eq!(found.items, [folder("/real ", 2_000_000_000_000)]);
        assert_eq!(skipped(&found), [("a file that names no folder", Some(1))]);
    }

    #[test]
    fn last_used_is_newest_file_time_and_skips_agent_or_empty_folders() {
        let tmp = TempDir::new("claude-skip");
        for (name, time) in [("s1", 1_000_000_000_000), ("s2", 3_000_000_000_500)] {
            let file = tmp.write(&format!(".claude/projects/p/{name}.jsonl"), &chat("/one"));
            set_time(&file, time);
        }
        tmp.write(".claude/projects/p/empty.jsonl", "");
        tmp.write(".claude/projects/p/notes.txt", "no chat");
        tmp.write(".claude/projects/p/.env", "made up");
        tmp.write(".claude/projects/agents/agent-1.jsonl", &chat("/no"));
        tmp.write(".claude/projects/no-cwd/s.jsonl", "{\"type\":\"user\"}\n");

        let found = Claude::new(Some(tmp.path())).folders().expect("folders");
        assert_eq!(found.items, [folder("/one", 3_000_000_000_500)]);
        let expected = [
            ("a file that names no folder", Some(1)),
            ("a folder whose chats name no path", Some(1)),
            ("a folder without chats", Some(1)),
            ("a name that may hold a login", Some(1)),
            ("agent file", Some(1)),
            ("an empty file", Some(1)),
        ];
        assert_eq!(skipped(&found), expected);
    }

    #[test]
    fn a_list_that_stops_early_says_so() {
        let tmp = TempDir::new("claude-cut");
        for name in ["a/1", "a/2", "b/1"] {
            let file = format!(".claude/projects/{name}.jsonl");
            tmp.write(&file, &chat(&format!("/{name}")));
        }
        let reader = Claude::new(Some(tmp.path()));
        for (budget, items, expected) in [
            ((2, 3), 2, vec![]),
            ((2, 2), 1, vec![(TOO_MANY_FILES, None)]),
            ((2, 1), 1, vec![(TOO_MANY_FILES, None)]),
            ((1, 3), 1, vec![(TOO_MANY_FOLDERS, None)]),
        ] {
            let found = reader.folders_within(budget.0, budget.1).expect("folders");
            assert_eq!(found.items.len(), items, "{budget:?}");
            assert_eq!(skipped(&found), expected, "{budget:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_counted_and_a_linked_source_is_not_absent() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new("claude-link");
        let chats = tmp.write("else/p/s.jsonl", &chat("/one"));
        std::fs::create_dir_all(tmp.path().join(".claude")).expect("folder");
        let projects = tmp.path().join(".claude/projects");
        symlink(tmp.path().join("else"), &projects).expect("link");
        let reader = Claude::new(Some(tmp.path()));
        let reason = "a link, which is not followed";
        assert_eq!(reader.detect(), Detected::Unreadable(reason));
        assert_eq!(reader.folders(), Err(ReadError::Unreadable(reason)));

        std::fs::remove_file(&projects).expect("remove the link");
        std::fs::create_dir_all(projects.join("p")).expect("folder");
        symlink(tmp.path().join("else/p"), projects.join("linked")).expect("link");
        symlink(chats, projects.join("p/s.jsonl")).expect("link");
        let found = reader.folders().expect("folders");
        let expected = [("a folder without chats", Some(1)), (reason, Some(2))];
        assert_eq!((found.items.len(), skipped(&found)), (0, expected.to_vec()));
    }

    #[test]
    fn threads_title_and_read_are_unsupported() {
        crate::jsonl::tests::assert_lists_only_folders(&Claude::new(None));
    }
}

mod budget {
    use super::*;

    #[test]
    fn thousand_folders_open_one_file_each_plus_misses_and_read_at_most_64kib() {
        const MISSES: usize = 5;
        let tmp = TempDir::new("claude-budget");
        let filler = format!("{{\"text\":\"{}\"}}\n", "x".repeat(4_096)).repeat(24);
        for i in 0..1_000 {
            let cwd = chat(&format!("/repo-{i}"));
            let newest = if i < MISSES {
                filler.clone()
            } else {
                format!("{cwd}{filler}")
            };
            for (name, text, time) in [
                ("new", newest, 2_000_000_000_000),
                ("old", cwd, 1_000_000_000_000),
            ] {
                let file = tmp.write(&format!(".claude/projects/p-{i}/{name}.jsonl"), &text);
                set_time(&file, time);
            }
        }
        let reader = Claude::new(Some(tmp.path()));
        crate::dir::opened::take();
        #[cfg(target_os = "linux")]
        let before = crate::jsonl::tests::bytes_read();
        let found = reader.folders().expect("folders");
        #[cfg(target_os = "linux")]
        {
            // A cwd in the first line needs one piece of 8 KiB; nothing else of any file may be read.
            let old = chat("/repo-0").len() * MISSES;
            let expected = MISSES * 65_536 + (1_000 - MISSES) * 8_192 + old;
            assert_eq!(crate::jsonl::tests::bytes_read() - before, expected as u64);
        }
        assert_eq!(crate::dir::opened::take(), 1_005);
        assert_eq!(found.items.len(), 1_000);
        assert_eq!(skipped(&found), [("a file that names no folder", Some(5))]);
    }
}
