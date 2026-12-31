use super::*;

#[test]
fn a_design_names_itself_before_its_artboards() {
    for (source, title) in [
        (
            "design \"Map view\" version=1 {\nartboard \"Home\" {",
            "Map view",
        ),
        ("use \"tokens.akd\" as tok\ndesign \"Hero\" {", "Hero"),
        ("design \"\" {\n  artboard \"Home\" {", "Home"),
        ("designer \"Nobody\"\nframe \"Card\" {}", "Card"),
        ("// @title Quick Modal\ndesign \"Other\" {}", "Quick Modal"),
        ("{\n\"name\": \"From JSON\"", "From JSON"),
        ("rect {}", "Inline design"),
    ] {
        assert_eq!(infer_inline_design_title(source), title, "{source}");
    }
    let long = format!("design \"{}\"", "x".repeat(65));
    let clipped = format!("{}…", "x".repeat(64));
    assert_eq!(infer_inline_design_title(&long), clipped);
}

#[test]
fn an_attachment_is_a_design_by_its_name_or_its_bare_media_type() {
    let kind = |name: &str, media_type: &str| {
        attachment_design_kind(&v1::Attachment {
            name: name.to_owned(),
            media_type: media_type.to_owned(),
            ..Default::default()
        })
    };
    let bytes = "application/octet-stream";
    assert_eq!(kind("Hero.FIG", bytes), Some(DesignFileKind::Fig));
    assert_eq!(kind(" home.AkDesign ", ""), Some(DesignFileKind::Akdesign));
    let typed = "Text/X-AKD ; charset=utf-8";
    assert_eq!(kind("", typed), Some(DesignFileKind::Akd));
    assert_eq!(kind("a.akdesign", typed), Some(DesignFileKind::Akdesign));
    assert_eq!(kind("hero.fig.txt", "text/plain"), None);
    assert_eq!(kind(".fig", bytes), None);
}
