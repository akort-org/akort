use super::*;

#[test]
fn every_design_kind_is_a_link_in_any_case() {
    let root = Path::new("/repo");
    let text = "See ui/hero.fig, `ui/Nav.FIG:3`, /repo/a.AkDesign and b.akd (not .fig, dir/.FIG, a.figma or /etc/x.fig).";
    let found = extract_design_file_tokens_for_root(text, Some(root));
    let paths = found
        .iter()
        .filter_map(|(_, token)| normalize_design_rel_path_for_root(Some(root), token));
    assert_eq!(
        paths.collect::<Vec<_>>(),
        ["ui/hero.fig", "ui/Nav.FIG", "a.AkDesign", "b.akd"]
    );
    assert!(extract_file_line_tokens(".fig:12 dir/.FIG:12").is_empty());
}

#[test]
fn text_is_searched_for_designs_only_if_it_can_name_one() {
    for text in ["a.akd", "A.AKDESIGN", "é ui/hero.Fig!", ".fig"] {
        assert!(may_name_design(text), "{text}");
    }
    for text in ["", "fig", "see Fig 3.", "a.fi", "config.toml", "é.é"] {
        assert!(!may_name_design(text), "{text}");
    }
}
