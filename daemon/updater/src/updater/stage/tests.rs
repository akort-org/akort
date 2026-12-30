// SPDX-License-Identifier: AGPL-3.0-only
//! Unit tests for update staging transfer helpers.

use http::{HeaderValue, Uri, header};

use super::transfer::{resolve_redirect, validate_content_range};

#[test]
fn content_range_validation_accepts_exact_suffix_and_rejects_mismatches() {
    let mut headers = http::HeaderMap::new();
    headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_static("bytes 100-199/200"),
    );
    assert_eq!(validate_content_range(&headers, 100, 200).unwrap(), 199);
    headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_static("bytes 100-149/200"),
    );
    assert_eq!(validate_content_range(&headers, 100, 200).unwrap(), 149);
    assert!(validate_content_range(&headers, 99, 200).is_err());
    assert!(validate_content_range(&headers, 100, 201).is_err());

    headers.insert(
        header::CONTENT_RANGE,
        HeaderValue::from_static("bytes 100-199/*"),
    );
    assert!(validate_content_range(&headers, 100, 200).is_err());

    let base: Uri = "https://releases.akort.dev/v1/sub/akort.tar.gz"
        .parse()
        .unwrap();
    assert_eq!(
        resolve_redirect(&base, "../cdn/akort.tar.gz").unwrap(),
        "https://releases.akort.dev/v1/cdn/akort.tar.gz"
    );
    assert_eq!(
        resolve_redirect(&base, "mirror.tar.gz?token=1").unwrap(),
        "https://releases.akort.dev/v1/sub/mirror.tar.gz?token=1"
    );
    assert_eq!(
        resolve_redirect(&base, "?sig=abc").unwrap(),
        "https://releases.akort.dev/v1/sub/akort.tar.gz?sig=abc"
    );
    assert_eq!(
        resolve_redirect(&base, "dir//file.tar.gz").unwrap(),
        "https://releases.akort.dev/v1/sub/dir//file.tar.gz"
    );
}
