// SPDX-License-Identifier: AGPL-3.0-only

use std::path::Path;

use super::is_volume_root_canonical;

#[test]
fn accepts_only_unredirected_volume_and_share_roots() {
    for root in [
        r"\\?\C:\",
        r"\\?\d:\",
        r"\\?\UNC\srv\share",
        r"\\?\UNC\srv\share\",
    ] {
        assert!(is_volume_root_canonical(Path::new(root)), "{root}");
    }
}

#[test]
fn rejects_subst_subdirectories_and_malformed_roots() {
    for root in [
        r"\\?\C:\mid\real",
        r"\\?\C:\mid",
        r"\\?\C:",
        r"\\?\1:\",
        r"\\?\UNC\srv\share\sub",
        r"\\?\UNC\srv\share\sub\",
        r"\\?\UNC\srv",
        r"\\?\UNC\srv\",
        r"\\?\UNC\\share",
        r"\\?\UNC\srv\\",
        r"\\?\UNC\",
        r"C:\",
        r"\\srv\share",
        "",
    ] {
        assert!(!is_volume_root_canonical(Path::new(root)), "{root:?}");
    }
}
