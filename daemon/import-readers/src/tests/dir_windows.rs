// SPDX-License-Identifier: AGPL-3.0-only

use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::ptr::null_mut;

use windows_sys::Win32::Storage::FileSystem::{
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

use super::TempDir;
use crate::dir::{Dir, Kind};

fn text(mut file: File) -> String {
    let mut text = String::new();
    file.read_to_string(&mut text).expect("read");
    text
}

/// Turns the empty folder `at` into a junction to `target` in place, without removing it.
#[allow(unsafe_code)]
fn make_junction(at: &Path, target: &Path) {
    const FSCTL_SET_REPARSE_POINT: u32 = 0x0009_00A4;
    const MOUNT_POINT: u32 = 0xA000_0003;
    let mut path: Vec<u16> = r"\??\".encode_utf16().collect();
    path.extend(target.as_os_str().encode_wide());
    let len = u16::try_from(path.len() * 2).expect("short path");
    // The path to follow, then an empty one to show; each ends with a zero.
    path.extend([0, 0]);
    let mut data = MOUNT_POINT.to_le_bytes().to_vec();
    for number in [len + 12, 0, 0, len, len + 2, 0].into_iter().chain(path) {
        data.extend(number.to_le_bytes());
    }
    let folder = fs::OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(at)
        .expect("open the folder");
    let mut written = 0;
    // SAFETY: the handle is open, and `data` and `written` live through the call.
    let is_ok = unsafe {
        DeviceIoControl(
            folder.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            data.as_ptr().cast(),
            data.len() as u32,
            null_mut(),
            0,
            &mut written,
            null_mut(),
        )
    };
    assert_ne!(is_ok, 0, "{}", std::io::Error::last_os_error());
}

#[test]
fn a_folder_exchanged_for_a_junction_during_the_read_leads_nowhere_else() {
    let tmp = TempDir::new("junction");
    tmp.write("outside/a.jsonl", "outside");
    tmp.write("root/moved/a.jsonl", "inside");
    tmp.write("root/emptied/a.jsonl", "inside");
    let at = |path: &str| tmp.path().join(path);
    let root = Dir::open(&at("root")).expect("root");

    // Renamed while it is open, with a junction put in its place.
    let moved = root.child("moved").expect("folder");
    fs::rename(at("root/moved"), at("root/elsewhere")).expect("rename");
    fs::create_dir(at("root/moved")).expect("folder");
    make_junction(&at("root/moved"), &at("outside"));
    assert_eq!(text(moved.file("a.jsonl").expect("file")), "inside");

    // Emptied while it is open, and turned into a junction itself.
    let emptied = root.child("emptied").expect("folder");
    fs::remove_file(at("root/emptied/a.jsonl")).expect("remove");
    make_junction(&at("root/emptied"), &at("outside"));
    assert!(emptied.file("a.jsonl").is_err());
    if let Ok(listing) = emptied.entries(&mut 10) {
        assert_eq!(listing.entries, [], "nothing of the other folder");
    }

    for name in ["moved", "emptied"] {
        let through = fs::read_to_string(at("root").join(name).join("a.jsonl"));
        assert_eq!(through.expect("a working junction"), "outside", "{name}");
        let meta = root.meta(name).expect("meta").expect("there");
        assert_eq!(meta.kind, Kind::Link, "{name}");
        assert!(root.child(name).is_err(), "{name}");
        assert!(root.file(&format!("{name}/a.jsonl")).is_err(), "{name}");
    }
}

#[test]
fn a_path_longer_than_260_characters_is_listed_and_read() {
    let tmp = TempDir::new("long");
    let below = ["x".repeat(100), "y".repeat(100), "z".repeat(100)].join("/");
    tmp.write(&format!("{below}/a.jsonl"), "text");
    let root = Dir::open(tmp.path()).expect("root");
    let file = root.file(&format!("{below}/a.jsonl")).expect("file");
    assert_eq!(text(file), "text");
    let deep = Dir::open(&tmp.path().join(&below)).expect("a long root");
    let listing = deep.entries(&mut 10).expect("entries");
    let names: Vec<_> = listing.entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["a.jsonl"]);
}

#[test]
fn a_file_another_program_writes_is_read_and_stays_free_for_it() {
    let tmp = TempDir::new("busy");
    let path = tmp.path().join("a.jsonl");
    let mut writer = File::create(&path).expect("create");
    writer.write_all(b"one\n").expect("write");
    let root = Dir::open(tmp.path()).expect("root");
    let file = root.file("a.jsonl").expect("open while it is written");
    writer.write_all(b"two\n").expect("write while it is read");
    let renamed = tmp.path().join("b.jsonl");
    fs::rename(&path, &renamed).expect("rename while it is read");
    fs::remove_file(&renamed).expect("delete while it is read");
    assert_eq!(text(file), "one\ntwo\n");
}
