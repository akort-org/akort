// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io::{ErrorKind, Read};
use std::path::Prefix;

use super::TempDir;
use crate::dir::{Dir, Kind, check_place, check_prefix, listing, read_at_most, reason};

fn open(tmp: &TempDir) -> Dir {
    Dir::open(tmp.path()).expect("open")
}

fn error_of<T>(result: std::io::Result<T>) -> Option<ErrorKind> {
    result.err().map(|error| error.kind())
}

#[test]
fn a_folder_lists_its_entries_by_name_and_reads_files_below_it() {
    let tmp = TempDir::new("list");
    tmp.write("b.jsonl", "four");
    tmp.write("a/deep/c.jsonl", "text");
    let dir = open(&tmp);
    let listing = dir.entries(&mut 10).expect("entries");
    let seen: Vec<_> = listing
        .entries
        .iter()
        .map(|entry| (entry.name.as_str(), entry.meta.kind))
        .collect();
    assert_eq!(seen, [("a", Kind::Dir), ("b.jsonl", Kind::File)]);
    assert_eq!(listing.entries[1].meta.size, 4);
    assert!(listing.entries[1].meta.modified.is_some());
    assert_eq!((listing.unreadable, listing.is_cut), (0, false));

    let mut text = String::new();
    let mut file = dir.file("a/deep/c.jsonl").expect("file");
    file.read_to_string(&mut text).expect("read");
    assert_eq!(text, "text");
    assert_eq!(error_of(dir.file("a/gone")), Some(ErrorKind::NotFound));
    assert_eq!(dir.meta("gone").expect("meta"), None);
    assert!(dir.file("a").is_err(), "a folder is no file");
    assert!(dir.child("b.jsonl").is_err(), "a file is no folder");
}

#[test]
fn a_stamp_names_the_file_and_its_folder_without_opening_it() {
    let tmp = TempDir::new("stamp");
    let old = tmp.write("db", "four");
    tmp.write("other/db", "four");
    let dir = open(&tmp);
    let stamp = |dir: &Dir| dir.stamp("db").expect("stamp").expect("there");
    let before = stamp(&dir);
    assert_eq!(before.size, 4);
    assert_eq!(stamp(&open(&tmp)), before, "another handle, the same place");
    let elsewhere = stamp(&dir.child("other").expect("other"));
    assert_ne!(elsewhere.folder, before.folder);
    assert_ne!(elsewhere.file, before.file);

    // One nanosecond step that milliseconds would not show; Windows keeps steps of 100.
    let file = std::fs::File::options()
        .write(true)
        .open(&old)
        .expect("open");
    let moment = std::time::UNIX_EPOCH + std::time::Duration::new(1_700_000_000, 1_000);
    for (nanos, later) in [(0, 0), (100, 100)] {
        let time = moment + std::time::Duration::from_nanos(nanos);
        file.set_modified(time).expect("time");
        let base = stamp(&dir).modified;
        file.set_modified(moment).expect("time");
        let step = if cfg!(windows) { later / 100 } else { later };
        assert_eq!(base - stamp(&dir).modified, step);
    }
    crate::dir::opened::take();
    stamp(&dir);
    assert_eq!(crate::dir::opened::take(), 0, "nothing was opened");

    assert_eq!(dir.stamp("gone").expect("stamp"), None);
    assert!(dir.stamp("other").is_err(), "a folder is no file");
    assert_eq!(
        error_of(dir.stamp("auth.json")),
        Some(ErrorKind::PermissionDenied)
    );
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&old, tmp.path().join("link")).expect("link");
        assert!(dir.stamp("link").is_err(), "a link is not followed");
    }
}

/// One entry of a Windows listing, `next` bytes before the next one.
fn windows_entry(next: u32, name: &[u16]) -> Vec<u8> {
    let mut entry = vec![0; listing::NAME];
    let len = name.len() as u32 * 2;
    entry[listing::NEXT..][..4].copy_from_slice(&next.to_le_bytes());
    entry[listing::NAME_LEN..][..4].copy_from_slice(&len.to_le_bytes());
    entry.extend(name.iter().flat_map(|unit| unit.to_le_bytes()));
    entry.resize(entry.len().max(next as usize), 0);
    entry
}

fn wide(name: &str) -> Vec<u16> {
    name.encode_utf16().collect()
}

#[test]
fn a_windows_listing_gives_every_name() {
    let mut buffer = Vec::new();
    for name in [".", "..", "a.jsonl", "ğ 漢 🦀"] {
        buffer.extend(windows_entry(96, &wide(name)));
    }
    buffer.extend(windows_entry(96, &[0xD800]));
    buffer.extend(windows_entry(0, &wide("last")));
    // What an earlier, longer answer left behind is not read.
    buffer.extend([0xFF; 32]);
    let names = listing::names(&buffer).expect("names");
    let expected = [Some("a.jsonl"), Some("ğ 漢 🦀"), None, Some("last")];
    assert_eq!(names, expected.map(|name| name.map(str::to_owned)));
}

#[test]
fn a_broken_windows_listing_is_an_error() {
    let whole = windows_entry(0, &wide("name"));
    for len in 0..whole.len() {
        let cut = listing::names(&whole[..len]);
        assert_eq!(error_of(cut), Some(ErrorKind::InvalidData), "cut at {len}");
    }
    let with = |at: usize, number: u32| {
        let mut buffer = windows_entry(96, &wide("first"));
        buffer.extend(windows_entry(0, &wide("last")));
        buffer[at..][..4].copy_from_slice(&number.to_le_bytes());
        listing::names(&buffer)
    };
    assert_eq!(with(listing::NEXT, 96).expect("names").len(), 2);
    for (at, number) in [
        // Into the entry itself, between two entries, to the end and far behind it.
        (listing::NEXT, 8),
        (listing::NEXT, 72),
        (listing::NEXT, 104),
        (listing::NEXT, 168),
        (listing::NEXT, 176),
        (listing::NEXT, u32::MAX - 7),
        // No name, half a character, into the next entry and far behind it.
        (listing::NAME_LEN, 0),
        (listing::NAME_LEN, 3),
        (listing::NAME_LEN, 30),
        (listing::NAME_LEN, u32::MAX),
    ] {
        let kind = error_of(with(at, number));
        assert_eq!(kind, Some(ErrorKind::InvalidData), "{number} at {at}");
    }
}

#[test]
fn a_windows_entry_that_begins_between_two_eights_is_an_error() {
    for (next, is_ok) in [(96, true), (100, false), (104, true)] {
        let mut buffer = windows_entry(next, &wide("first"));
        buffer.extend(windows_entry(0, &wide("last")));
        assert_eq!(listing::names(&buffer).is_ok(), is_ok, "{next}");
    }
}

#[test]
fn a_listing_says_when_the_budget_ran_out() {
    let tmp = TempDir::new("budget");
    for name in ["a", "b", "c"] {
        tmp.write(name, "");
    }
    let dir = open(&tmp);
    for (given, listed, left, is_cut) in [
        (4, 3, 1, false),
        (3, 3, 0, false),
        (2, 2, 0, true),
        (0, 0, 0, true),
    ] {
        let mut budget = given;
        let listing = dir.entries(&mut budget).expect("entries");
        let seen = (listing.entries.len(), budget, listing.is_cut);
        assert_eq!(seen, (listed, left, is_cut), "budget {given}");
    }
}

#[test]
fn a_login_is_neither_listed_nor_opened() {
    let tmp = TempDir::new("login");
    let logins = [
        ".credentials.json",
        "Auth.json",
        ".env",
        ".env.local",
        "id.key",
        "cert.PEM",
        "secrets/a.jsonl",
    ];
    for name in logins {
        tmp.write(name, "made up");
    }
    tmp.write("keys.jsonl", "");
    let dir = open(&tmp);
    let listing = dir.entries(&mut 20).expect("entries");
    let names: Vec<_> = listing.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["keys.jsonl"]);
    assert_eq!(listing.protected, 7);
    for name in logins {
        let kind = error_of(dir.file(name));
        assert_eq!(kind, Some(ErrorKind::PermissionDenied), "{name}");
    }
}

#[test]
fn a_root_in_a_folder_that_holds_a_login_is_refused() {
    let tmp = TempDir::new("login-root");
    tmp.write("secrets/claude/a.jsonl", "");
    for root in [
        "secrets",
        "Secrets/claude",
        "secrets/claude",
        "secrets/gone",
    ] {
        let kind = error_of(Dir::open(&tmp.path().join(root)));
        assert_eq!(kind, Some(ErrorKind::PermissionDenied), "{root}");
    }
    #[cfg(unix)]
    {
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(tmp.path().join("secrets/claude"), &linked).expect("link");
        let kind = error_of(Dir::open(&linked));
        assert_eq!(kind, Some(ErrorKind::PermissionDenied), "behind a link");
    }
}

#[test]
fn a_root_that_does_not_say_where_it_is_is_refused_with_that_reason() {
    for place in [
        Err(ErrorKind::NotFound.into()),
        Ok("(unreachable)/home/claude".into()),
    ] {
        let error = check_place(place).expect_err("refused");
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(reason(&error), "a folder that does not say where it is");
    }
    let of_the_system = std::io::Error::from(ErrorKind::PermissionDenied);
    assert_eq!(reason(&of_the_system), "a folder that cannot be read");
}

#[test]
fn a_windows_prefix_is_accepted_only_if_it_is_known_and_holds_no_login() {
    let login = Some("a folder that holds a login");
    let unknown = Some("a kind of path that is not known");
    let name = OsStr::new;
    for (prefix, expected) in [
        (Prefix::Disk(b'C'), None),
        (Prefix::VerbatimDisk(b'C'), None),
        (Prefix::UNC(name("server"), name("work")), None),
        (Prefix::VerbatimUNC(name("server"), name("work")), None),
        (Prefix::UNC(name("server"), name("secrets")), login),
        (Prefix::UNC(name("server"), name("backup.pem")), login),
        (Prefix::VerbatimUNC(name("server"), name("Secrets")), login),
        (Prefix::DeviceNS(name("PhysicalDrive0")), unknown),
        (Prefix::Verbatim(name("GLOBALROOT")), unknown),
    ] {
        let refusal = check_prefix(prefix).err().map(|error| reason(&error));
        assert_eq!(refusal, expected, "{prefix:?}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_root_whose_name_is_no_text_is_refused() {
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new("no-text");
    let expected = Some("a folder whose name is no valid text");
    for broken in [&b"a\xff"[..], b"\xff.pem", b"secrets\xff"] {
        let folder = tmp.path().join(OsStr::from_bytes(broken)).join("root");
        std::fs::create_dir_all(&folder).expect("folder");
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&folder, &link).expect("link");
        for root in [&folder, &link] {
            let refusal = Dir::open(root).err().map(|error| reason(&error));
            assert_eq!(refusal, expected, "{}", root.display());
        }
        std::fs::remove_file(link).expect("remove the link");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_removed_root_is_refused_and_a_live_one_may_be_called_deleted() {
    use std::os::fd::AsRawFd;

    let tmp = TempDir::new("removed");
    let [live, gone] = ["live (deleted)", "gone"].map(|name| tmp.path().join(name));
    for folder in [&live, &gone] {
        std::fs::create_dir(folder).expect("folder");
    }
    assert!(Dir::open(&live).is_ok_and(|dir| dir.real_path().ends_with("live (deleted)")));

    // The open folder is reached through its handle, because its name is gone.
    let held = std::fs::File::open(&gone).expect("open");
    let root = std::path::PathBuf::from(format!("/proc/self/fd/{}", held.as_raw_fd()));
    assert!(Dir::open(&root).is_ok(), "before it is removed");
    std::fs::remove_dir(&gone).expect("remove");
    let error = Dir::open(&root).err().expect("refused");
    assert_eq!(reason(&error), "a folder that does not say where it is");
}

#[test]
fn a_path_cannot_leave_the_folder() {
    let tmp = TempDir::new("leave");
    tmp.write("outside", "");
    tmp.write("root/a/b", "");
    let dir = open(&tmp).child("root").expect("root");
    for path in [
        "",
        "/",
        "..",
        "../outside",
        "a/../../outside",
        "./a/b",
        "a//b",
        "/a/b",
        "a/b/",
    ] {
        let kind = error_of(dir.file(path));
        assert!(
            matches!(
                kind,
                Some(ErrorKind::PermissionDenied | ErrorKind::NotADirectory)
            ),
            "{path:?}: {kind:?}"
        );
    }
    if cfg!(windows) {
        for path in ["C:b", "a/b.", "a/b ", "a/b:stream", "a\\b"] {
            let kind = error_of(dir.file(path));
            assert_eq!(kind, Some(ErrorKind::PermissionDenied), "{path:?}");
        }
    }
}

#[test]
fn a_file_is_read_whole_or_not_at_all() {
    let tmp = TempDir::new("whole");
    tmp.write("four", "four");
    let dir = open(&tmp);
    for (max, read) in [(5, Some(&b"four"[..])), (4, Some(b"four")), (3, None)] {
        let bytes = read_at_most(dir.file("four").expect("file"), max).expect("read");
        assert_eq!(bytes.as_deref(), read, "at most {max}");
    }
}

#[cfg(target_os = "linux")]
#[test]
fn a_named_pipe_is_refused_as_a_file_without_waiting() {
    let tmp = TempDir::new("pipe");
    super::make_pipe(&tmp.path().join("pipe.jsonl"));
    let dir = open(&tmp);
    let (done, answer) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(error_of(dir.file("pipe.jsonl"))));
    // An open that waits for a writer never answers; the bound only turns that into a failure.
    let answer = answer.recv_timeout(std::time::Duration::from_secs(10));
    assert_eq!(answer, Ok(Some(ErrorKind::PermissionDenied)));
}

#[cfg(unix)]
#[test]
fn links_are_listed_but_followed_only_for_the_root() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new("links");
    tmp.write("real/a.jsonl", "");
    symlink(tmp.path().join("real"), tmp.path().join("linked")).expect("link");
    let file_link = tmp.path().join("real/b.jsonl");
    symlink(tmp.path().join("real/a.jsonl"), file_link).expect("link");

    let dir = open(&tmp);
    assert!(dir.child("linked").is_err());
    assert!(dir.file("linked/a.jsonl").is_err());
    assert!(dir.file("real/b.jsonl").is_err());

    let root = Dir::open(&tmp.path().join("linked")).expect("a linked root");
    let listing = root.entries(&mut 10).expect("entries");
    let kinds: Vec<_> = listing.entries.iter().map(|e| e.meta.kind).collect();
    assert_eq!(kinds, [Kind::File, Kind::Link]);
    root.file("a.jsonl").expect("a file below a linked root");
}

#[cfg(unix)]
#[test]
fn a_root_below_a_folder_that_cannot_be_listed_is_opened() {
    use std::fs::{Permissions, set_permissions};
    use std::os::unix::fs::PermissionsExt;

    let tmp = TempDir::new("search-only");
    tmp.write("parent/root/a.jsonl", "");
    let parent = tmp.path().join("parent");
    // For its owner what 0711 is for everybody else.
    set_permissions(&parent, Permissions::from_mode(0o311)).expect("mode");
    let listed = Dir::open(&parent.join("root")).and_then(|root| root.entries(&mut 10));
    set_permissions(&parent, Permissions::from_mode(0o700)).expect("mode");
    assert_eq!(listed.expect("a readable root").entries.len(), 1);
}

#[cfg(target_os = "linux")]
#[test]
fn a_name_that_is_no_utf8_is_counted() {
    use std::os::unix::ffi::OsStrExt;

    let tmp = TempDir::new("utf8");
    std::fs::write(tmp.path().join(OsStr::from_bytes(b"a\xff")), "").expect("file");
    let listing = open(&tmp).entries(&mut 10).expect("entries");
    assert_eq!((listing.entries.len(), listing.unreadable), (0, 1));
}
