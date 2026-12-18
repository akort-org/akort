//! Origin and destination canonicalization shared by binding admission and the per-call external-origin gate.

/// A validated bare origin with lowercase scheme and host and no default port, like `url::Url::origin()`.
pub fn canonical_origin(origin: &str) -> String {
    let lower = origin.to_ascii_lowercase();
    if let Some(host) = lower.strip_prefix("https://") {
        return format!("https://{}", host.strip_suffix(":443").unwrap_or(host));
    }
    if let Some(host) = lower.strip_prefix("http://") {
        return format!("http://{}", host.strip_suffix(":80").unwrap_or(host));
    }
    lower
}

/// A bare `scheme://host[:port]` http(s) origin, canonicalized; `None` for anything else.
pub fn bare_origin(raw: &str) -> Option<String> {
    akort_proto::validate_browser_origin("origin", raw).ok()?;
    Some(canonical_origin(raw))
}

/// An absolute http(s) URL without userinfo, control characters, whitespace or backslashes, as
/// `(canonical_url, canonical_origin)`; the URL keeps its path, query and fragment like `url::Url`.
pub fn canonical_destination(raw: &str) -> Option<(String, String)> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\' || !c.is_ascii())
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    let origin = bare_origin(&format!("{scheme}://{authority}"))?;
    let path = if tail.starts_with('/') { "" } else { "/" };
    Some((format!("{origin}{path}{tail}"), origin))
}

/// The origin a same-document reference or absolute URL resolves to against `binding_origin`.
pub fn resolved_origin(raw: &str, binding_origin: &str) -> Option<String> {
    let relative = raw.is_empty() || raw.starts_with(['/', '?', '#']) && !raw.starts_with("//");
    if relative && !raw.contains(['\\']) && !raw.chars().any(char::is_control) {
        return Some(binding_origin.to_owned());
    }
    canonical_destination(raw)
        .map(|(_, origin)| origin)
        .or_else(|| bare_origin(raw))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonical_origin_lowercases_and_drops_default_ports() {
        assert_eq!(
            canonical_origin("HTTPS://Example.COM"),
            "https://example.com"
        );
        assert_eq!(canonical_origin("https://a.test:443"), "https://a.test");
        assert_eq!(canonical_origin("http://a.test:80"), "http://a.test");
        assert_eq!(canonical_origin("http://a.test:8080"), "http://a.test:8080");
        assert_eq!(canonical_origin("https://a.test:80"), "https://a.test:80");
    }

    #[test]
    fn destinations_normalize_and_reject_unsafe_urls() {
        assert_eq!(
            canonical_destination("HTTPS://Evil.test:443/p?q#f"),
            Some(("https://evil.test/p?q#f".into(), "https://evil.test".into()))
        );
        assert_eq!(
            canonical_destination("http://a.test?x=1"),
            Some(("http://a.test/?x=1".into(), "http://a.test".into()))
        );
        for bad in [
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///etc/passwd",
            "https://user:pass@evil.test/",
            "https://token@evil.test",
            "https://",
            "ftp://x.test",
            "//other.test/x",
            "/relative",
            "https://a.test/\\evil",
            "https://a.test/a b",
            "https://a.test/\u{7}",
            "https://a.test\\@evil.test/",
        ] {
            assert_eq!(canonical_destination(bad), None, "{bad}");
        }
        assert_eq!(
            bare_origin("HTTPS://A.test:443"),
            Some("https://a.test".into())
        );
        assert_eq!(bare_origin("https://a.test/p"), None);
    }

    #[test]
    fn resolved_origin_keeps_relative_references_on_the_binding() {
        let at = "https://app.test";
        assert_eq!(resolved_origin("/next?q=1", at), Some(at.into()));
        assert_eq!(resolved_origin("#frag", at), Some(at.into()));
        assert_eq!(
            resolved_origin("https://other.test/x", at),
            Some("https://other.test".into())
        );
        assert_eq!(resolved_origin("https://u:p@other.test", at), None);
        assert_eq!(resolved_origin("//other.test", at), None);
    }
}
