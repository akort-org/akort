use akort_ui_kit::components::Tone;

use super::render::{failure_reasons, status_label};
use super::*;

fn ready(response: RenderDesignPreviewResponse) -> AkDesignCardStatus {
    AkDesignCardStatus::Ready {
        response: Box::new(response),
        image: None,
        image_error: Some("the picture could not be fetched".to_owned()),
    }
}

#[test]
fn a_missing_picture_is_never_called_free_of_errors() {
    for error_count in [0, 3] {
        let status = ready(RenderDesignPreviewResponse {
            check_passed: error_count == 0,
            error_count,
            png_artifact_id: "png-1".to_owned(),
            ..Default::default()
        });
        let expected = ("Preview failed".to_owned(), Tone::Danger);
        assert_eq!(status_label(&status), expected);
    }
}

#[test]
fn only_a_project_file_with_an_upper_case_suffix_is_told_to_be_renamed() {
    let file = |rel_path: &str| AkDesignSource::WorkspaceFile {
        project_id: String::new(),
        rel_path: rel_path.to_owned(),
    };
    assert_eq!(failure_reasons(&file("ui/hero.akd"), "gone"), ["gone"]);
    assert_eq!(
        failure_reasons(&file("ui/Hero.AKD"), "refused"),
        ["refused", "Rename the file to end in .akd to attach it"]
    );
    let inline = fence_design_source("akd", "rect {}".to_owned());
    assert_eq!(failure_reasons(&inline, "broken"), ["broken"]);
}

#[test]
fn a_source_goes_with_its_card_and_a_late_one_is_dropped() {
    let mut cache = AkDesignCardCache::default();
    cache.insert_cached_for_bytes("card".to_owned(), ready(Default::default()), 0);
    let first = cache.begin_text("card");
    cache.remove("card");
    let ready_text = || CardText::Ready("rect {}".into());
    assert!(!cache.commit_text("card", first, ready_text()));
    let second = cache.begin_text("card");
    assert!(!cache.commit_text("card", first, ready_text()));
    assert!(cache.commit_text("card", second, ready_text()));

    for n in 0..MAX_CACHED_DESIGN_CARDS {
        cache.insert_cached_for_bytes(n.to_string(), ready(Default::default()), 0);
    }
    assert!(cache.entries.contains_key("0"));
    cache.insert_cached_for_bytes("card".to_owned(), ready(Default::default()), 0);
    cache.begin_text("card");
    for n in 0..MAX_CACHED_DESIGN_CARDS {
        cache.insert_cached_for_bytes(format!("new-{n}"), ready(Default::default()), 0);
    }
    assert!(!cache.entries.contains_key("card"));
    assert!(cache.texts.is_empty());
}

#[test]
fn an_attachment_is_refused_before_the_host_is_asked() {
    let of = |id: &str| {
        Some(v1::Ref {
            id: id.to_owned(),
            ..Default::default()
        })
    };
    let item = TranscriptItem {
        r#ref: of("item-1"),
        ..Default::default()
    };
    let good = Attachment {
        name: "Hero.FIG".to_owned(),
        sha256: "a".repeat(64),
        artifact: of("art-1"),
        byte_size: MAX_RAW_DESIGN_BYTES as u64,
        ..Default::default()
    };
    let fig = DesignFileKind::Fig;
    let source = attachment_design_source(&item, &good, fig).expect("a design");
    assert_eq!(source.pill_label(), ".fig");
    assert!(attachment_design_source(&item, &good, DesignFileKind::Akd).is_err());
    assert!(attachment_design_source(&TranscriptItem::default(), &good, fig).is_err());
    let bad = [
        Attachment {
            sha256: "not-a-sha".to_owned(),
            ..good.clone()
        },
        Attachment {
            artifact: None,
            ..good.clone()
        },
        Attachment {
            byte_size: good.byte_size + 1,
            ..good.clone()
        },
    ];
    for attachment in bad {
        assert!(attachment_design_source(&item, &attachment, fig).is_err());
    }
}
