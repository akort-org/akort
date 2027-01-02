use akort_redact::{
    REDACTED_UPPERCASE, is_sensitive_header, redact_bearers, redact_header, redact_url,
};

use crate::PREFIXES;

#[test]
fn browser() {
    for (name, value, shown) in [
        ("Authorization", "Bearer abc", REDACTED_UPPERCASE),
        ("Proxy-Authorization", "Basic Zm9v", REDACTED_UPPERCASE),
        ("Cookie", "sid=1", REDACTED_UPPERCASE),
        ("Set-Cookie", "sid=2", REDACTED_UPPERCASE),
        (
            "X-Akort-Credential",
            "akort-bridge:tok:00ff",
            REDACTED_UPPERCASE,
        ),
        ("X-Plain", "Digest Zm9v", REDACTED_UPPERCASE),
        (
            "X-Trace",
            "akort-agent:tok-1:abcdef tail",
            REDACTED_UPPERCASE,
        ),
        ("Accept", "text/html", "text/html"),
        ("Content-Type", "application/json", "application/json"),
        (
            "Referer",
            "https://u@site.test/?access_token=q",
            "https://site.test/?access_token=%5BREDACTED%5D",
        ),
        (
            "LOCATION",
            "//u:pw@h.test/?to%6Ben=s3cr3t",
            "//h.test/?to%6Ben=%5BREDACTED%5D",
        ),
    ] {
        assert_eq!(redact_header(name, value, PREFIXES), shown, "{name}");
    }
    for part in [
        "auth",
        "token",
        "secret",
        "cookie",
        "session",
        "apikey",
        "api-key",
        "api_key",
        "csrf",
        "xsrf",
        "credential",
        "password",
    ] {
        let name = format!("X-{}-Id", part.to_ascii_uppercase());
        assert!(is_sensitive_header(&name), "{name}");
    }
    assert!(!is_sensitive_header("Accept"));
    assert_eq!(
        redact_bearers("leaked akort-agent:tok-9:0123 here", PREFIXES),
        "leaked [redacted] here"
    );

    for (url, shown) in [
        (
            "https://user:pw@api.test/v1?token=abc&page=2&SIG=zz#top",
            "https://api.test/v1?token=%5BREDACTED%5D&page=2&SIG=%5BREDACTED%5D#top",
        ),
        (
            "https://api.test/v1?to%6Ben=secret&ACCESS%5Ftoken=a&api+key=k&page=2",
            "https://api.test/v1?to%6Ben=%5BREDACTED%5D&ACCESS%5Ftoken=%5BREDACTED%5D&api+key=k&page=2",
        ),
        (
            "https://api.test/?%20Token%20=x",
            "https://api.test/?%20Token%20=%5BREDACTED%5D",
        ),
        (
            "//user:pass@cdn.test/p?sig=1",
            "//cdn.test/p?sig=%5BREDACTED%5D",
        ),
        ("https://u:p@h.test\\x", "https://h.test\\x"),
        (
            "https://api.test/cb#access_token=made-up&section=top",
            "https://api.test/cb#access_token=%5BREDACTED%5D&section=top",
        ),
        (
            "//u:pw@h.test/?to%6Ben=s3cr3t",
            "//h.test/?to%6Ben=%5BREDACTED%5D",
        ),
    ] {
        assert_eq!(redact_url(url, PREFIXES), shown);
    }
}
