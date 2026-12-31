use std::fs::File;

use super::*;
use crate::composer::attachments::sanitize_upload_filename;
use crate::test_support::TestDir;

const SVG: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8"/></svg>"#;

fn read(name: &str, bytes: &[u8]) -> Result<CheckedContent, RefusalReason> {
    let temp = TestDir::new();
    let path = temp.path().join(name);
    std::fs::write(&path, bytes).expect("write file");
    read_file(&path, name)
}

fn kind(name: &str, bytes: &[u8]) -> StagedKind {
    let content = read(name, bytes).unwrap_or_else(|reason| panic!("{name}: {reason}"));
    assert_eq!(content.bytes, bytes, "{name} is sent as it is");
    assert_eq!(content.byte_size, bytes.len(), "{name}");
    content.kind
}

fn refusal(name: &str, bytes: &[u8]) -> RefusalReason {
    read(name, bytes).map_or_else(|reason| reason, |found| panic!("{name}: {:?}", found.kind))
}

#[test]
fn files_are_taken_with_their_type() {
    for (name, bytes, media_type, label) in [
        ("main.rs", &b"fn main() {}"[..], "text/plain", "RS"),
        ("page.html", b"<p>hi</p>", "text/plain", "HTML"),
        ("LICENSE", "é".as_bytes(), "text/plain", "Text"),
        ("empty.txt", b"", "text/plain", "TXT"),
        ("logo.astro", SVG, "text/plain", "ASTRO"),
        ("paper.PDF", b"%PDF-1.7\n\0", "application/pdf", "PDF"),
        ("scan", b"%PDF-1.7\n\0", "application/pdf", "PDF"),
        ("a.akd", b"frame", "application/vnd.akort.akd", "AKD"),
        (
            "a.akdesign",
            b"frame",
            "application/vnd.akort.akdesign",
            "AKDESIGN",
        ),
        ("a.fig", b"fig-kiwi\0\0", "application/octet-stream", "FIG"),
        (
            "zip.FIG",
            b"PK\x03\x04\0\0",
            "application/octet-stream",
            "FIG",
        ),
    ] {
        let expected = StagedKind::File {
            media_type: media_type.to_owned(),
            label: label.to_owned(),
        };
        assert_eq!(kind(name, bytes), expected, "{name}");
    }
    assert!(matches!(kind("logo.svg", SVG), StagedKind::Image { .. }));
    assert!(matches!(kind("logo", SVG), StagedKind::Image { .. }));
}

#[test]
fn content_that_does_not_fit_its_name_is_refused() {
    let late_nul = [vec![b'a'; 2 * HEAD_BYTES as usize], vec![0]].concat();
    for (name, bytes, expected) in [
        ("tool.bin", &b"\x7fELF\0"[..], RefusalReason::UnknownType),
        ("late.txt", &late_nul, RefusalReason::UnknownType),
        ("latin1.txt", b"caf\xe9", RefusalReason::UnknownType),
        ("a.pdf", b"hello", RefusalReason::NotPdf),
        ("a.fig", b"hello", RefusalReason::NotFig),
        ("a.akd", b"caf\xe9", RefusalReason::NotText),
        ("a.akdesign", b"a\0b", RefusalReason::NotText),
    ] {
        assert_eq!(refusal(name, bytes), expected, "{name}");
    }
    assert!(matches!(
        refusal("a.png", b"hello"),
        RefusalReason::Image(_)
    ));
}

#[test]
fn each_type_has_its_own_limit() {
    for (name, start, max, label) in [
        ("a.txt", &b"a"[..], MAX_TEXT_BYTES, "1 MB"),
        ("a.akd", b"a", MAX_DESIGN_TEXT_BYTES, "512 KB"),
        ("a.akdesign", b"a", MAX_DESIGN_TEXT_BYTES, "512 KB"),
        ("a.fig", b"fig-kiwi", MAX_RAW_DESIGN_BYTES, "16383 KB"),
        ("a.pdf", b"%PDF-", MAX_PDF_BYTES, "16 MB"),
    ] {
        let mut bytes = start.to_vec();
        bytes.resize(max, b'a');
        assert!(read(name, &bytes).is_ok(), "{name} at its limit");
        bytes.push(b'a');
        let refused = refusal(name, &bytes);
        assert_eq!(refused, RefusalReason::TooLarge { max }, "{name}");
        assert_eq!(refused.to_string(), format!("larger than {label}"));
    }
}

#[test]
fn a_huge_file_is_refused_by_its_size() {
    let temp = TestDir::new();
    let path = temp.path().join("huge.pdf");
    std::fs::write(&path, PDF_HEADER).expect("write header");
    let file = File::options().write(true).open(&path).expect("open");
    file.set_len(1 << 40).expect("sparse file");
    let max = MAX_PDF_BYTES;
    let refused = read_file(&path, "huge.pdf").expect_err("too large");
    assert_eq!(refused, RefusalReason::TooLarge { max });
}

#[test]
fn folders_and_missing_files_are_refused() {
    let temp = TestDir::new();
    let folder = read_file(temp.path(), "folder.txt").expect_err("folder");
    assert_eq!(folder, RefusalReason::Folder);
    let missing = read_file(&temp.path().join("gone.txt"), "gone.txt").expect_err("missing");
    assert!(matches!(missing, RefusalReason::Unreadable(_)));
}

#[cfg(unix)]
#[test]
fn a_socket_is_refused_without_opening_it() {
    let temp = TestDir::new();
    let path = temp.path().join("s.txt");
    let _listener = std::os::unix::net::UnixListener::bind(&path).expect("bind");
    let refused = read_file(&path, "s.txt").expect_err("socket");
    assert_eq!(refused, RefusalReason::NotRegular);
}

#[test]
fn the_host_takes_every_accepted_file() {
    use akort_client_core::client::{MAX_UPLOAD_ARTIFACT_BYTES, upload_artifact_request};

    for file_type in [
        FileType::Pdf,
        FileType::Text,
        FileType::Design(DesignFileKind::Fig),
        FileType::Design(DesignFileKind::Akd),
        FileType::Image(SupportedImageFormat::Png),
    ] {
        assert!(
            file_type.max_bytes() <= MAX_UPLOAD_ARTIFACT_BYTES,
            "{file_type:?}"
        );
    }
    for (name, bytes, sent_as) in [
        ("a...rs", &b"x"[..], "a.rs"),
        ("hero..fig", b"fig-kiwi", "hero.fig"),
        ("\u{7}", b"x", "attachment"),
        ("a.pdf", b"%PDF-", "a.pdf"),
    ] {
        let kind = FileType::of(name, bytes)
            .and_then(|file_type| file_type.check(name, bytes.to_vec()))
            .unwrap_or_else(|reason| panic!("{name}: {reason}"))
            .kind;
        let filename = sanitize_upload_filename(name, &kind);
        assert_eq!(filename, sent_as);
        let target = crate::v1::Target::default();
        let request = upload_artifact_request(
            target,
            kind.media_type(),
            filename,
            bytes.to_vec(),
            None,
            None,
        );
        assert!(request.is_ok(), "{name}: {request:?}");
    }
}
