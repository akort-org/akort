// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsString;
use std::path::Path;

use super::win_fs::{WinFsError, to_verbatim, validate_single_segment};

fn split(path: &str) -> Result<(OsString, Vec<OsString>), WinFsError> {
    to_verbatim(Path::new(path))
}

#[test]
fn to_verbatim_splits_disk_and_share_paths_into_root_and_names() {
    let (root, names) = split(r"C:\a\b").expect("disk path");
    assert_eq!(root, OsString::from(r"\\?\C:\"));
    assert_eq!(names, [OsString::from("a"), OsString::from("b")]);

    let (root, names) = split(r"\\?\C:\a").expect("verbatim disk path");
    assert_eq!(root, OsString::from(r"\\?\C:\"));
    assert_eq!(names, [OsString::from("a")]);

    let (root, names) = split(r"\\srv\share\x").expect("unc path");
    assert_eq!(root, OsString::from(r"\\?\UNC\srv\share\"));
    assert_eq!(names, [OsString::from("x")]);

    let (root, names) = split(r"\\srv\share").expect("bare share");
    assert_eq!(root, OsString::from(r"\\?\UNC\srv\share\"));
    assert!(names.is_empty());
}

#[test]
fn to_verbatim_refuses_relative_device_and_traversal_paths() {
    for relative in [r"a\b", r"C:a", r"\a"] {
        assert!(
            matches!(split(relative), Err(WinFsError::Unsupported)),
            "{relative}"
        );
    }
    for device in [r"\\.\C:\a", r"\\?\GLOBALROOT\a"] {
        assert!(
            matches!(split(device), Err(WinFsError::Unsupported)),
            "{device}"
        );
    }
    assert!(matches!(split(r"C:\a\..\b"), Err(WinFsError::Traversal)));
}

#[test]
fn validate_single_segment_accepts_plain_names_only() {
    assert!(validate_single_segment("blob.md").is_ok());
    assert!(matches!(
        validate_single_segment(""),
        Err(WinFsError::Empty)
    ));
    assert!(matches!(
        validate_single_segment(".."),
        Err(WinFsError::Traversal)
    ));
    for bad in [".", "a/b", r"a\b", "a:b", "C:", "a\0b", "name:stream"] {
        assert!(
            matches!(validate_single_segment(bad), Err(WinFsError::BadSegment)),
            "{bad:?}"
        );
    }
}
