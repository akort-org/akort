use super::*;

fn files(entries: &[(&str, &[u8])]) -> BTreeMap<String, Vec<u8>> {
    entries
        .iter()
        .map(|(path, data)| ((*path).to_owned(), data.to_vec()))
        .collect()
}

fn message(version: u32, entry: &str, paths: &[&str]) -> v1::DesignBundle {
    v1::DesignBundle {
        version,
        entry: entry.to_owned(),
        files: paths
            .iter()
            .map(|path| v1::DesignBundleFile {
                path: (*path).to_owned(),
                data: b"x".to_vec(),
            })
            .collect(),
    }
}

fn decode(message: &v1::DesignBundle) -> Result<DesignBundle, BundleError> {
    DesignBundle::decode(&message.encode_to_vec())
}

#[test]
fn a_bundle_round_trips_and_keeps_its_digest() {
    let bundle = DesignBundle::new(
        "screens/plan.akdesign",
        files(&[
            ("screens/plan.akdesign", b"plan"),
            ("akdesign.toml", b""),
            ("assets/logo.png", &[0, 255, 7]),
        ]),
    )
    .unwrap();
    let bytes = bundle.encode();
    assert_eq!(DesignBundle::decode(&bytes).unwrap(), bundle);
    assert_eq!(bundle.digest(), sha256_hex(&bytes));
    assert_eq!(
        DesignBundle::decode_expecting(&bytes, &bundle.digest()).unwrap(),
        bundle
    );
    assert_eq!(bundle.entry(), "screens/plan.akdesign");
    assert_eq!(bundle.files().len(), 3);
}

#[test]
fn an_inline_bundle_has_fixed_bytes() {
    let bundle = DesignBundle::inline("hi").unwrap();
    let mut expected = vec![0x08, 1, 0x12, 10];
    expected.extend(b"inline.akd");
    expected.extend([0x1a, 16, 0x0a, 10]);
    expected.extend(b"inline.akd");
    expected.extend([0x12, 2]);
    expected.extend(b"hi");
    assert_eq!(bundle.encode(), expected);
}

#[test]
fn a_wrong_digest_is_refused_before_decoding() {
    let error = DesignBundle::decode_expecting(b"not a bundle", &"0".repeat(64)).unwrap_err();
    assert!(matches!(error, BundleError::DigestMismatch { .. }));
    assert_eq!(error.code(), "DIGEST_MISMATCH");
}

#[test]
fn bad_paths_are_refused_on_both_sides() {
    let long = format!("{}.akd", "a".repeat(MAX_BUNDLE_PATH_BYTES));
    for path in [
        "",
        "/a.akd",
        "../a.akd",
        "a/../b.akd",
        "./a.akd",
        "a//b.akd",
        "a/",
        "a\\b.akd",
        "c:a.akd",
        "a\0.akd",
        &long,
    ] {
        let made = DesignBundle::new("a.akd", files(&[("a.akd", b""), (path, b"")]));
        assert!(matches!(made, Err(BundleError::Path { .. })), "{path:?}");
        let decoded = decode(&message(1, "a.akd", &[path]));
        assert!(matches!(decoded, Err(BundleError::Path { .. })), "{path:?}");
    }
    let longest = format!("{}.akd", "a".repeat(MAX_BUNDLE_PATH_BYTES - 4));
    assert!(decode(&message(1, &longest, &[&longest])).is_ok());
}

#[test]
fn the_entry_must_be_a_design_in_the_bundle() {
    assert_eq!(
        decode(&message(1, "b.akd", &["a.akd"])),
        Err(BundleError::MissingEntry("b.akd".to_owned()))
    );
    for entry in ["a.png", "a", ".akd", "x/.fig", "a.akort.design.json"] {
        assert_eq!(
            decode(&message(1, entry, &[entry])),
            Err(BundleError::EntrySuffix(entry.to_owned()))
        );
    }
    for entry in ["a.akd", "a.akdesign", "x/a.fig"] {
        assert!(decode(&message(1, entry, &[entry])).is_ok());
    }
}

#[test]
fn other_versions_are_refused() {
    for version in [0, 2] {
        assert_eq!(
            decode(&message(version, "a.akd", &["a.akd"])),
            Err(BundleError::Version(version))
        );
    }
}

#[test]
fn reordered_and_duplicate_files_are_refused() {
    for paths in [["b.akd", "a.akd"], ["a.akd", "a.akd"]] {
        assert_eq!(
            decode(&message(1, "a.akd", &paths)),
            Err(BundleError::Order("a.akd".to_owned()))
        );
    }
}

#[test]
fn unknown_repeated_and_cut_off_fields_are_refused() {
    let good = message(1, "a.akd", &["a.akd"]).encode_to_vec();
    let with = |tail: &[u8]| DesignBundle::decode(&[good.as_slice(), tail].concat());

    assert_eq!(with(&[0x20, 1]), Err(BundleError::UnexpectedField(4)));
    assert_eq!(with(&[0x08, 1]), Err(BundleError::RepeatedField(1)));
    assert_eq!(with(&[0x12, 0]), Err(BundleError::RepeatedField(2)));
    assert!(matches!(with(&[0x0a, 0]), Err(BundleError::Malformed(_))));
    assert!(matches!(
        with(&[0x1a, 5, 1]),
        Err(BundleError::Malformed(_))
    ));
    assert!(matches!(with(&[0x1a]), Err(BundleError::Malformed(_))));
    let huge = [
        0x1a, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
    ];
    assert!(matches!(with(&huge), Err(BundleError::Malformed(_))));
}

#[test]
fn a_second_spelling_of_the_same_content_is_refused() {
    let good = message(1, "a.akd", &["a.akd"]).encode_to_vec();
    assert_eq!(&good[..2], &[0x08, 1]);

    let long_varint = [&[0x08, 0x81, 0x00], &good[2..]].concat();
    let moved_version = [&good[2..], &good[..2]].concat();
    let mut unknown_in_file = good[..good.len() - 12].to_vec();
    unknown_in_file.extend([0x1a, 12]);
    unknown_in_file.extend(&good[good.len() - 10..]);
    unknown_in_file.extend([0x18, 1]);
    for bytes in [long_varint, moved_version, unknown_in_file] {
        assert_eq!(DesignBundle::decode(&bytes), Err(BundleError::NotCanonical));
    }
}

#[test]
fn the_file_count_is_checked_before_the_files_are_decoded() {
    // Not UTF-8, so prost would report `Malformed` if it ever saw one of these files.
    let file = [0x1a, 3, 0x0a, 1, 0xff];
    let head = [0x08, 1, 0x12, 5, b'a', b'.', b'a', b'k', b'd'];
    let at_limit = [head.as_slice(), &file.repeat(MAX_BUNDLE_FILES)].concat();
    assert!(matches!(
        DesignBundle::decode(&at_limit),
        Err(BundleError::Malformed(_))
    ));
    let over = [at_limit.as_slice(), &file].concat();
    let error = DesignBundle::decode(&over).unwrap_err();
    assert_eq!(
        error,
        BundleError::TooManyFiles {
            max: MAX_BUNDLE_FILES
        }
    );
    assert_eq!(error.code(), "LIMIT_EXCEEDED");
}

#[test]
fn a_bundle_holds_at_most_256_files() {
    let mut many: BTreeMap<_, _> = (0..MAX_BUNDLE_FILES)
        .map(|index| (format!("{index:03}.akd"), Vec::new()))
        .collect();
    let full = DesignBundle::new("000.akd", many.clone()).unwrap();
    assert_eq!(DesignBundle::decode(&full.encode()).unwrap(), full);
    many.insert("more.akd".to_owned(), Vec::new());
    assert!(matches!(
        DesignBundle::new("000.akd", many),
        Err(BundleError::TooManyFiles { .. })
    ));
}

#[test]
fn a_bundle_has_at_most_16_mib_encoded() {
    // Two size varints of 4 bytes each, five tags, and the short fields.
    let overhead = 2 + (2 + 5) + (1 + 4) + (2 + 5) + (1 + 4);
    let fitting = vec![0; MAX_BUNDLE_BYTES - overhead];
    let full = DesignBundle::new("a.akd", files(&[("a.akd", &fitting)])).unwrap();
    let mut bytes = full.encode();
    assert_eq!(bytes.len(), MAX_BUNDLE_BYTES);
    assert!(DesignBundle::decode(&bytes).is_ok());

    let larger = vec![0; fitting.len() + 1];
    assert!(matches!(
        DesignBundle::new("a.akd", files(&[("a.akd", &larger)])),
        Err(BundleError::TooLarge { .. })
    ));
    bytes.push(0);
    assert!(matches!(
        DesignBundle::decode(&bytes),
        Err(BundleError::TooLarge { .. })
    ));
}
