use akort_client::Transcripts;

use super::*;

const THREAD: &str = "thread-1";

fn row(ordinal: u64, text: &str) -> (String, v1::TranscriptItem) {
    let id = format!("item-{ordinal:04}");
    let item = v1::TranscriptItem {
        r#ref: Some(v1::Ref {
            id: id.clone(),
            ..Default::default()
        }),
        thread_id: THREAD.to_owned(),
        ordinal,
        body: Some(v1::transcript_item::Body::Text(v1::TextSegment {
            text: text.to_owned(),
            ..Default::default()
        })),
        ..Default::default()
    };
    (id, item)
}

fn file(rel_path: &str) -> AkDesignSource {
    AkDesignSource::WorkspaceFile {
        project_id: String::new(),
        rel_path: rel_path.to_owned(),
    }
}

fn in_text(text: &str) -> Vec<AkDesignSource> {
    let mut found = Vec::new();
    designs_in_text(text, Some(Path::new("/repo")), &mut found);
    found
}

#[test]
fn links_and_closed_design_fences_are_found() {
    let text = concat!(
        "See ui/home.akd:3 and [the card](ui/Card.AKD), or `/repo/ui/nav.akdesign`.\n",
        "```rust\nopen(\"ui/not-linked.akd\")\n```\n",
        "```akd\ndesign \"Hero\" version=1 {\n}\n```\n",
        "```akd\ndesign \"Still being written\"\n",
    );
    let hero = AkDesignSource::Inline {
        title: "Hero".to_owned(),
        source: "design \"Hero\" version=1 {\n}".to_owned(),
        pill: ".akd",
    };
    let files = ["ui/home.akd", "ui/Card.AKD", "ui/nav.akdesign"].map(file);
    let expected: Vec<_> = files.into_iter().chain([hero]).collect();
    assert_eq!(in_text(text), expected);
    assert_eq!(in_text("../out.akd https://x.test/a.akd"), []);
}

#[test]
fn an_attachment_is_named_by_its_message_and_any_case_counts() {
    let (_, item) = row(1, "");
    let mut attachment = v1::Attachment {
        name: "Hero.FIG".to_owned(),
        sha256: "sha256:ab".to_owned(),
        artifact: Some(v1::Ref {
            id: "art-1".to_owned(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let expected = AkDesignSource::Attachment {
        title: "Hero.FIG".to_owned(),
        item_id: "item-0001".to_owned(),
        artifact_id: "art-1".to_owned(),
        sha256: "ab".to_owned(),
        file_name: "Hero.FIG".to_owned(),
        pill: ".fig",
    };
    assert_eq!(listed_attachment(&item, &attachment), Some(expected));
    attachment.name = "notes.md".to_owned();
    assert_eq!(listed_attachment(&item, &attachment), None);
}

#[test]
fn a_new_row_scans_one_chunk_again() {
    let mut rows: Transcripts = (0..200)
        .map(|n| row(n, &format!("ui/{}.akd", n % 40)))
        .collect();
    let mut designs = ThreadDesigns::default();
    let mut read = |rows: &Transcripts, root: &str| {
        let mut scans = 0;
        let chunks = rows.thread(THREAD).expect("a window").chunks();
        let listed = designs.list(chunks, Some(PathBuf::from(root)), |chunk, root| {
            scans += 1;
            designs_in_chunk(chunk, root)
        });
        (scans, listed)
    };
    let chunks = rows.thread(THREAD).expect("a window").chunks().len();
    let (scans, listed) = read(&rows, "/repo");
    assert!(chunks > 2);
    assert_eq!(scans, chunks);
    assert_eq!((listed.designs.len(), listed.left_out), (MAX_LISTED, 8));
    assert_eq!(*listed.designs[0], file("ui/39.akd"), "the newest first");
    assert_eq!(read(&rows, "/repo").0, 0);

    let (id, item) = row(200, "ui/new.akd");
    rows.insert(id, item);
    let (scans, listed) = read(&rows, "/repo");
    assert_eq!(scans, 1);
    assert_eq!(*listed.designs[0], file("ui/new.akd"));
    assert!(
        read(&rows, "/elsewhere").0 > 1,
        "links depend on the folder"
    );
}
