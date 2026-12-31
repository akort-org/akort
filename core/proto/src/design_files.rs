//! Which files are designs when a person names them, and how large a raw one may be.

/// The most bytes one raw design may have: the 16 MiB bundle cap less room for its encoding.
pub const MAX_RAW_DESIGN_BYTES: usize = 16 * 1024 * 1024 - 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DesignFileKind {
    Akd,
    Akdesign,
    Fig,
}

/// Ignores case, unlike [`crate::design_path_stem`]: the ledger takes only lower-case suffixes.
pub fn design_file_kind(name: &str) -> Option<DesignFileKind> {
    let name = name.rsplit(['/', '\\']).next()?;
    let (stem, suffix) = name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    [
        ("akd", DesignFileKind::Akd),
        ("akdesign", DesignFileKind::Akdesign),
        ("fig", DesignFileKind::Fig),
    ]
    .into_iter()
    .find_map(|(known, kind)| suffix.eq_ignore_ascii_case(known).then_some(kind))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_suffix_counts_in_any_case() {
        for (name, kind) in [
            ("home.akd", DesignFileKind::Akd),
            ("ui/Home.AKDesign", DesignFileKind::Akdesign),
            ("Hero.FIG", DesignFileKind::Fig),
            ("C:\\designs\\hero.v2.Fig", DesignFileKind::Fig),
        ] {
            assert_eq!(design_file_kind(name), Some(kind), "{name:?}");
        }
    }

    #[test]
    fn other_names_are_no_designs() {
        for name in [
            "",
            "akd",
            ".fig",
            "ui/.akd",
            "home.akd.json",
            "home.akd/",
            "home.figma",
        ] {
            assert_eq!(design_file_kind(name), None, "{name:?}");
        }
    }
}
