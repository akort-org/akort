use super::*;

#[test]
fn monotonic_numbering_cap_and_proto_conversion() {
    let sample = |source: &str, quote: &str| v1::MessageCitation {
        id: String::new(),
        source_item_id: source.into(),
        quoted_text: quote.into(),
        comment: String::new(),
        start_offset: 10,
        end_offset: 10 + quote.len() as u32,
        prefix: "before ".into(),
        suffix: " after".into(),
    };
    let mut s = ComposerCitationsState::default();
    let a = s.attach_citation("t-1", sample("m-1", "first")).unwrap();
    let b = s.attach_citation("t-1", sample("m-1", "second")).unwrap();
    assert_eq!(
        (a.as_str(), b.as_str()),
        ("assistant-quote-1", "assistant-quote-2")
    );
    assert!(s.remove_citation("t-1", &a) && !s.remove_citation("t-1", &a));
    assert_eq!(
        s.attach_citation("t-1", sample("m-2", "third")).as_deref(),
        Some("assistant-quote-3")
    );
    let stored = v1::MessageCitation {
        id: "assistant-quote-7".into(),
        ..sample("m-3", "from the last run")
    };
    s.restore("t-1", stored);
    assert_eq!(
        s.attach_citation("t-1", sample("m-3", "after it"))
            .as_deref(),
        Some("assistant-quote-8"),
        "a new quote never takes the number of a restored one"
    );
    s.clear_thread("t-1");
    assert!(s.citations_for_thread("t-1").is_empty());
    for i in 0..MAX_CITATIONS_PER_MESSAGE {
        assert_eq!(
            s.attach_citation("t-cap", sample("src", &format!("q {i}"))),
            Some(format!("assistant-quote-{}", i + 1))
        );
    }
    assert!(
        s.attach_citation("t-cap", sample("src", "overflow"))
            .is_none()
    );
    assert!(s.set_comment("t-cap", "assistant-quote-1", "Clarify".into()));
    let protos = s.take_proto_citations("t-cap");
    assert_eq!(protos.len(), MAX_CITATIONS_PER_MESSAGE);
    assert_eq!(
        (protos[0].id.as_str(), protos[0].comment.as_str()),
        ("assistant-quote-1", "Clarify")
    );
    assert!(
        akort_proto::validate_citations(&protos).is_ok()
            && s.citations_for_thread("t-cap").is_empty()
    );
}
