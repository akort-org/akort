// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, File};
use std::time::{Duration, UNIX_EPOCH};

use akort_import_format::{Detected, Found, Limits, ReadError, Skipped, SourceId, ThreadKey};
use akort_redact::BearerPrefixes;

use super::TempDir;
use crate::local::Local;
use crate::readers;

const PREFIXES: BearerPrefixes<'static> = BearerPrefixes::new(["akort-agent:", "akort-bridge:"]);

#[test]
fn git_folders_one_level_below_the_usual_places_are_found() {
    let tmp = TempDir::new("local");
    for head in [
        "projects/app/.git/HEAD",
        "code/tool/.git/HEAD",
        "src/site/.git/HEAD",
        "src/group/nested/.git/HEAD",
        "projects/.hidden/.git/HEAD",
        "documents/notes/.git/HEAD",
    ] {
        tmp.write(head, "ref: refs/heads/main\n");
    }
    tmp.write("projects/plain/readme.md", "");
    tmp.write("projects/file", "");
    tmp.write("dev/linked/.git", "gitdir: /nowhere\n");
    let index = tmp.write("projects/app/.git/index", "");
    let used = UNIX_EPOCH + Duration::from_millis(4_000_000_000_123);
    let index = File::options().write(true).open(index).expect("index");
    index.set_modified(used).expect("time");

    let [local, ..] = readers(Some(tmp.path()), PREFIXES);
    assert_eq!(local.id(), SourceId::Local);
    assert_eq!(local.detect(), Detected::Found);
    let found = local.folders().expect("folders");
    let paths: Vec<_> = found.items.iter().map(|f| f.path.clone()).collect();
    let expected = [
        ("projects", "app"),
        ("code", "tool"),
        ("dev", "linked"),
        ("src", "site"),
    ];
    assert_eq!(
        paths,
        expected.map(|(root, name)| tmp.path().join(root).join(name))
    );
    assert_eq!(found.items[0].last_used, Some(4_000_000_000_123));
    assert!(found.items.iter().all(|folder| folder.last_used.is_some()));
    assert_eq!(found.skipped, []);
}

#[test]
fn without_a_home_or_its_folders_the_source_is_absent() {
    let tmp = TempDir::new("absent");
    fs::write(tmp.path().join("code"), "a file").expect("file");
    for home in [None, Some(tmp.path())] {
        for reader in readers(home, PREFIXES) {
            assert_eq!(reader.detect(), Detected::Absent);
            assert_eq!(reader.folders(), Ok(Found::default()));
        }
    }
}

#[test]
fn a_scan_that_stops_early_says_so() {
    let tmp = TempDir::new("cut");
    for name in ["projects/a", "projects/b", "code/c"] {
        tmp.write(&format!("{name}/.git/HEAD"), "");
    }
    let local = Local::new(Some(tmp.path()));
    assert_eq!(local.folders_within(3).skipped, []);
    let found = local.folders_within(1);
    assert_eq!(found.items.len(), 1);
    let cut = Skipped {
        reason: "more folders than can be looked at",
        count: None,
    };
    assert_eq!(found.skipped, [cut]);
}

#[test]
fn no_more_than_4096_entries_are_looked_at() {
    let tmp = TempDir::new("most");
    tmp.write("code/app/.git/HEAD", "");
    for number in 1..4_096 {
        tmp.write(&format!("projects/{number}"), "");
    }
    let [local, ..] = readers(Some(tmp.path()), PREFIXES);
    let found = local.folders().expect("folders");
    assert_eq!((found.items.len(), found.skipped), (1, vec![]), "4,096");

    tmp.write("projects/4096", "");
    let found = local.folders().expect("folders");
    let cut = Skipped {
        reason: "more folders than can be looked at",
        count: None,
    };
    assert_eq!((found.items.len(), found.skipped), (0, vec![cut]), "4,097");
}

#[cfg(target_os = "linux")]
#[test]
fn a_git_that_is_a_pipe_makes_no_repository() {
    let tmp = TempDir::new("git-pipe");
    fs::create_dir_all(tmp.path().join("projects/app")).expect("folder");
    super::make_pipe(&tmp.path().join("projects/app/.git"));
    let found = Local::new(Some(tmp.path())).folders_within(10);
    assert_eq!(found, Found::default());
}

#[test]
fn a_git_folder_has_no_chats() {
    let tmp = TempDir::new("chats");
    let [local, ..] = readers(Some(tmp.path()), PREFIXES);
    let folders = [tmp.path().to_path_buf()];
    assert_eq!(local.threads(&folders), Ok(Found::default()));
    let key = ThreadKey::new(SourceId::Local, "place", "id", PREFIXES).expect("key");
    assert_eq!(local.title(&key), Err(ReadError::Unsupported));
    let read = local.read(&key, &Limits::default());
    assert_eq!(read, Err(ReadError::Unsupported));
}

#[test]
fn the_newest_file_of_git_tells_the_last_use_and_a_missing_one_does_no_harm() {
    let tmp = TempDir::new("recency");
    let used = 4_000_000_000_123_i64;
    let moment = UNIX_EPOCH + Duration::from_millis(used.unsigned_abs());
    for (root, name) in [
        ("projects/a", "index"),
        ("projects/b", "FETCH_HEAD"),
        ("projects/c", "HEAD"),
        ("projects/d", "logs/HEAD"),
    ] {
        let file = tmp.write(&format!("{root}/.git/{name}"), "");
        let file = File::options().write(true).open(file).expect("open");
        file.set_modified(moment).expect("time");
    }
    fs::create_dir_all(tmp.path().join("projects/empty/.git")).expect("folder");
    let found = Local::new(Some(tmp.path())).folders_within(10);
    let times: Vec<_> = found.items.iter().map(|f| f.last_used).collect();
    assert_eq!(times[..4], [Some(used); 4]);
    assert!(times[4].is_some_and(|time| time < used), "{times:?}");
    assert_eq!((times.len(), found.skipped), (5, vec![]));
}

#[test]
fn a_file_that_cannot_be_looked_at_makes_the_last_use_unknown() {
    let tmp = TempDir::new("unknown");
    tmp.write("projects/app/.git/HEAD", "");
    // A file in the place of the folder: there is something, but `logs/HEAD` cannot be looked at.
    tmp.write("projects/app/.git/logs", "");
    let found = Local::new(Some(tmp.path())).folders_within(10);
    let times: Vec<_> = found.items.iter().map(|f| f.last_used).collect();
    assert_eq!((times, found.skipped), (vec![None], vec![]));
}

#[test]
fn a_git_file_without_a_usable_time_makes_the_last_use_unknown() {
    let tmp = TempDir::new("no-time");
    tmp.write("projects/app/.git/HEAD", "");
    let index = tmp.write("projects/app/.git/index", "");
    let index = File::options().write(true).open(index).expect("open");
    index.set_modified(UNIX_EPOCH).expect("time");
    let found = Local::new(Some(tmp.path())).folders_within(10);
    let times: Vec<_> = found.items.iter().map(|f| f.last_used).collect();
    assert_eq!((times, found.skipped), (vec![None], vec![]));
}

#[cfg(unix)]
mod links {
    use std::os::unix::fs::symlink;

    use super::*;

    fn link(to: &str, tmp: &TempDir, at: &str) {
        let at = tmp.path().join(at);
        fs::create_dir_all(at.parent().expect("parent")).expect("folder");
        symlink(tmp.path().join(to), at).expect("link");
    }

    fn names(tmp: &TempDir, budget: usize) -> (Vec<String>, Vec<(&'static str, Option<u32>)>) {
        let found = Local::new(Some(tmp.path())).folders_within(budget);
        let path = |path: &std::path::Path| {
            let below = path.strip_prefix(tmp.path()).expect("below the home");
            below.to_str().expect("UTF-8").to_owned()
        };
        let items = found.items.iter().map(|f| path(&f.path)).collect();
        let skipped = found.skipped.iter().map(|s| (s.reason, s.count));
        (items, skipped.collect())
    }

    #[test]
    fn a_link_to_a_folder_and_a_linked_or_dangling_git_are_counted() {
        let tmp = TempDir::new("local-links");
        tmp.write("projects/app/.git/HEAD", "");
        link("projects/app", &tmp, "projects/alias");
        link("projects/app/.git", &tmp, "projects/borrowed/.git");
        link("gone", &tmp, "projects/dangling/.git");
        let counted = [("a link, which is not followed", Some(3))];
        assert_eq!(
            names(&tmp, 10),
            (vec!["projects/app".into()], counted.into())
        );
    }

    #[test]
    fn the_time_behind_a_link_is_not_taken_and_the_last_use_is_not_known() {
        let tmp = TempDir::new("local-logs");
        for name in ["index", "logs"] {
            tmp.write(&format!("projects/{name}/.git/HEAD"), "");
            link(name, &tmp, &format!("projects/{name}/.git/{name}"));
        }
        for target in ["logs/HEAD", "index"] {
            let file = tmp.write(target, "");
            let file = File::options().write(true).open(file).expect("open");
            let newer = UNIX_EPOCH + Duration::from_millis(4_000_000_000_123);
            file.set_modified(newer).expect("time");
        }
        let found = Local::new(Some(tmp.path())).folders_within(10);
        let times: Vec<_> = found.items.iter().map(|f| f.last_used).collect();
        assert_eq!((times, found.skipped), (vec![None, None], vec![]));
    }

    #[test]
    fn a_linked_root_keeps_its_spelling_and_one_folder_is_looked_at_once() {
        let tmp = TempDir::new("local-roots");
        tmp.write("elsewhere/app/.git/HEAD", "");
        link("elsewhere", &tmp, "projects");
        link("elsewhere", &tmp, "code");
        assert_eq!(names(&tmp, 1), (vec!["projects/app".into()], vec![]));
    }

    #[test]
    fn a_root_that_leads_to_a_login_is_unreadable_and_not_absent() {
        let tmp = TempDir::new("local-login");
        tmp.write("secrets/app/.git/HEAD", "");
        link("secrets", &tmp, "projects");
        let [local, ..] = readers(Some(tmp.path()), PREFIXES);
        let reason = "a folder that holds a login";
        assert_eq!(local.detect(), Detected::Unreadable(reason));
        let counted = [(reason, Some(1))];
        assert_eq!(names(&tmp, 10), (vec![], counted.into()));
    }
}
