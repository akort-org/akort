use crate::{assert_hidden, assert_variants, redact};

fn key(begin: &str, body: &str, end: &str) -> String {
    format!("-----BEGIN {begin}PRIVATE KEY-----\n{body}\n-----END {end}-----\n")
}

/// Each text is hidden from its first key on and reported as incomplete.
#[test]
fn a_key_without_its_own_closing_line_hides_the_rest() {
    let second = key("", "MIIEsecond", "PRIVATE KEY");
    let cases = [
        format!("keep {}{second}tail", key("", "MIIEfirst", "CERTIFICATE")),
        format!(
            "keep {}{second}tail",
            key("RSA ", "MIIEfirst", "EC PRIVATE KEY")
        ),
        format!("keep -----BEGIN RSA PRIVATE KEY-----\nMIIEfirst\n{second}tail"),
        format!("keep -----BEGIN PRIVATE KEY-----\nMIIEfirst\n{second}tail"),
        format!("keep {}tail", key("", "MIIEfirst", "PRIVATE KEY BLOCK")),
    ];
    assert_variants(cases.len(), 5);
    for text in cases {
        let scrubbed = redact(&text);
        assert_eq!(scrubbed.text, "keep [redacted]", "{text}");
        assert!(!scrubbed.complete, "{text}");
    }
}

#[test]
fn every_key_with_its_own_closing_line_is_hidden_alone() {
    let (rsa, plain) = (
        key("RSA ", "MIIEfirst", "RSA PRIVATE KEY"),
        key("", "MIIEsecond", "PRIVATE KEY"),
    );
    let scrubbed = redact(&format!("a {rsa}b {plain}c"));
    assert_eq!(scrubbed.text, "a [redacted]\nb [redacted]\nc");
    assert!(scrubbed.complete);

    // The closing dashes of one key are the opening dashes of the next.
    let shared = format!("{}BEGIN PRIVATE KEY-----\nMIIEsecond", rsa.trim_end());
    let scrubbed = redact(&shared);
    assert_hidden(&scrubbed.text, &["MIIE"]);
    assert!(!scrubbed.complete);
}

#[test]
fn an_escaped_last_quote_does_not_close_a_value() {
    let cases = [
        r#"password: "made-up-77\""#,
        r#"DB_PASSWORD="made-up-77\""#,
        r#""password": "made-up-77\""#,
        r"password='made-up-77\'",
    ];
    assert_variants(cases.len(), 4);
    for text in cases {
        let scrubbed = redact(text);
        assert_hidden(&scrubbed.text, &["made-up"]);
        assert!(!scrubbed.complete, "{text}: {scrubbed:?}");
    }
    assert!(redact(r#"password: "made-up-77\\""#).complete);
}

#[test]
fn a_value_right_after_its_colon_is_hidden() {
    let cases = [
        ("password:hunter2", "password:[redacted]"),
        ("login password:hunter2, then", "login password:[redacted]"),
        ("(api_key:abc123)", "(api_key:[redacted]"),
        ("password:letmein now\nok", "password:[redacted]\nok"),
        ("password:\"two words\" ok", "password:\"[redacted]\" ok"),
        (
            "password:'made-up',user:1}",
            "password:'[redacted]',user:1}",
        ),
        ("Cookie:a=made; b=up", "Cookie:[redacted]"),
        ("**Password:**made-up", "**Password:[redacted]"),
        ("password:api_key: two words", "password:[redacted]"),
        ("token:Bearer abc123", "token:[redacted]"),
        ("password:x/Bearer abc123", "password:[redacted]"),
        (
            "password:x{\"secret\":{\"a\":\"opaque\"}}",
            "password:[redacted]",
        ),
    ];
    assert_variants(cases.len(), 12);
    for (text, shown) in cases {
        let scrubbed = redact(text);
        assert_eq!(scrubbed.text, shown, "{text}");
        assert!(scrubbed.complete, "{text}");
    }
}

#[test]
fn a_bracket_never_ends_a_value() {
    let cases = [
        ("DB_PASSWORD=alpha)omega", "DB_PASSWORD=[redacted]"),
        ("DB_PASSWORD=al]pha))omega rest", "DB_PASSWORD=[redacted]"),
        ("--password al}pha rest", "--password [redacted]"),
        ("DB_PASSWORD=)omega", "DB_PASSWORD=[redacted]"),
        ("password=x)Bearer abc123", "password=[redacted]"),
        ("password=x)api_key: two words", "password=[redacted]"),
        (
            "connect(user=me, password=made_up)",
            "connect(user=me, password=[redacted]",
        ),
        ("f(g(token=made_up)), x", "f(g(token=[redacted]"),
    ];
    assert_variants(cases.len(), 8);
    for (text, shown) in cases {
        let scrubbed = redact(text);
        assert_eq!(scrubbed.text, shown, "{text}");
        assert!(scrubbed.complete, "{text}");
    }
}

#[test]
fn ordinary_text_with_secret_names_stays_readable() {
    let cases = [
        "The passwords) and the (password) and password: ",
        "fn login(password:string, token:Option<String>, secret:&str) {}",
        "password:string|null; token:String[]; secret:any",
        "Token::new(); password::hash(x)",
        "getpass(\"Password:\") + prompt('password:', x)",
        "scopes secrets:write token:read secret:list",
        "secretsmanager:GetSecretValue",
        "tokens:1234 input_tokens:88",
        "printf(\"password:%s\\n\", x)",
        "https://example.test/password/reset?page=2 image:latest token://vault",
        "{\"label\":\"password\",\"passwords\":null}",
        "passwords:\n",
        "kind: password\nrules:\n  token_length: null\n  label: secret\n",
    ];
    assert_variants(cases.len(), 13);
    for text in cases {
        let scrubbed = redact(text);
        assert_eq!(scrubbed.text, text);
        assert!(scrubbed.complete, "{text}");
    }
}

/// The import takes an id only if it comes back unchanged and complete.
fn refused_ids(last_parts: &[&str], promised: usize) -> Vec<String> {
    const MCP: &str = "0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f";
    let mut ids = vec![format!(
        "sessions/2026/04/01/rollout-2026-04-01T10-11-12-{MCP}.jsonl"
    )];
    for last in last_parts {
        let thread =
            format!("thread:delegated-task:command%3Amcp%3A{MCP}%3Adelegate-task%3A{last}");
        ids.extend([
            thread.replace("%3A", ":"),
            thread,
            format!("node:delegated-task:command:mcp:{MCP}:thread-send:{last}"),
        ]);
    }
    assert_variants(ids.len(), promised);
    ids.retain(|id| {
        let scrubbed = redact(id);
        scrubbed.text != *id || !scrubbed.complete
    });
    ids
}

#[test]
fn ids_made_from_task_names_stay_unchanged() {
    let refused = refused_ids(
        &[
            "build",
            "fix-token-refresh",
            "rotate-key",
            "password-form",
            "secret-scan",
        ],
        16,
    );
    assert!(refused.is_empty(), "{refused:#?}");
}

#[test]
fn numbered_ids_made_from_task_names_stay_unchanged() {
    let refused = refused_ids(
        &[
            "build:2",
            "fix-token-refresh:2",
            "rotate-key:2",
            "password-form:2",
            "secret-scan:2",
            "token:2",
            "key:2",
        ],
        22,
    );
    assert!(refused.is_empty(), "{refused:#?}");
}

/// A text rule cannot tell `rotate-key:retry` from `api-key:letmein`, so the import refuses these ids.
#[test]
fn ids_with_a_word_after_a_secret_name_are_refused() {
    let refused = refused_ids(&["rotate-key:retry", "fix-token:delegate-task:build"], 7);
    let ends = |last: &str| refused.iter().filter(|id| id.ends_with(last)).count();
    assert_eq!(
        (
            ends(":rotate-key:retry") + ends("%3Arotate-key:retry"),
            ends("fix-token:delegate-task:build")
        ),
        (3, 3),
        "{refused:#?}"
    );
    assert_eq!(refused.len(), 6, "{refused:#?}");
}

#[test]
fn only_one_or_two_digits_that_end_the_word_stay_visible() {
    let cases = [
        ("password:42", "password:42"),
        ("password:123", "password:[redacted]"),
        ("password:42abc", "password:[redacted]"),
        ("password:42)omega", "password:[redacted]"),
        ("password:4-2", "password:[redacted]"),
    ];
    assert_variants(cases.len(), 5);
    for (text, shown) in cases {
        assert_eq!(redact(text).text, shown, "{text}");
    }
}

/// A space after the colon, a call with a password and a URL: hidden before, and now to the end of the line.
#[test]
fn text_that_was_hidden_before_stays_hidden() {
    let cases = [
        ("password: see the wiki", "password: [redacted]"),
        (
            "struct A { password: String }",
            "struct A { password: [redacted]",
        ),
        ("login(password=made_up)", "login(password=[redacted]"),
        (
            "https://a.test/?token=made-up&page=2",
            "https://a.test/?token=[redacted]",
        ),
        (
            "password: made-up\nlabel: ok",
            "password: [redacted]\nlabel: ok",
        ),
    ];
    assert_variants(cases.len(), 5);
    for (text, shown) in cases {
        assert_eq!(redact(text).text, shown, "{text}");
    }
}
