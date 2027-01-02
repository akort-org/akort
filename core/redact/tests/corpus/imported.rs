use akort_redact::{REDACTED, is_sensitive_field, redact_session_text};

use crate::{PREFIXES, assert_hidden, assert_kept};

const JWT: &str = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyIn0.signature123456";

/// Text, what it must hide, what it must keep, and whether nothing was left open.
type Case<'a> = (&'a str, &'a [&'a str], &'a [&'a str], bool);

#[track_caller]
fn check(cases: &[Case<'_>]) {
    for (text, secrets, kept, complete) in cases {
        let scrubbed = redact_session_text(text, PREFIXES);
        assert_hidden(&scrubbed.text, secrets);
        assert_kept(&scrubbed.text, kept);
        assert_eq!(scrubbed.complete, *complete, "{text:?}: {scrubbed:?}");
    }
}

#[test]
fn import() {
    check(&[
        (
            &format!("keep this akort-agent:tok123:deadbeefcafebabe Authorization: Bearer {JWT}"),
            &["tok123", "deadbeef", JWT],
            &["keep this [redacted] Authorization: [redacted]"],
            true,
        ),
        (
            "keys sk-ant-api03-madeup1234567890 ghp_abcdefghijklmnop https://alice:madeuppass@git.example.com/repo.git\n-----BEGIN PRIVATE KEY-----\nMIIEmadeup\n-----END PRIVATE KEY-----\nafter",
            &["sk-ant", "ghp_", "alice", "madeup", "MIIE"],
            &["https://[redacted]@git.example.com/repo.git", "\nafter"],
            true,
        ),
        (
            "export API_KEY=sk-proj-assigned1234567890 DB_PASSWORD=opaque-env-99 MY_SECRET=\"quoted phrase 42\" --password opaque-cli-44 count=42",
            &["sk-proj", "opaque-env-99", "quoted phrase", "opaque-cli-44"],
            &["API_KEY=[redacted]", "--password [redacted]", "count=42"],
            true,
        ),
        (
            "{\"password\": \"opaque-json-88\", \"access_token\": \"opaque-json-77\", \"name\": \"safe-label\"}\npassword: opaque-yaml-66\nX-Api-Key: opaque-header-55",
            &[
                "opaque-json-88",
                "opaque-json-77",
                "opaque-yaml-66",
                "opaque-header-55",
            ],
            &["safe-label"],
            true,
        ),
        (
            "Use ghp_abcdefghijklmnop? https://user:hunter2hunter2@example.com/x",
            &["ghp_", "hunter2"],
            &["Use [redacted]?"],
            true,
        ),
        ("src/ghp_abcdefghijklmnop", &["ghp_"], &["src/"], true),
        (
            "Basic bWFkZTp1cA== rest",
            &["bWFk", "="],
            &["Basic [redacted] rest"],
            true,
        ),
    ]);
    for name in [
        "--api-key",
        "Passwd",
        "pwd",
        "MY_KEY",
        "db-pass",
        "x_auth",
        "session_id",
    ] {
        assert!(is_sensitive_field(name), "{name}");
    }
    for name in ["", "--", "author", "keyboard", "label"] {
        assert!(!is_sensitive_field(name), "{name}");
    }
}

#[test]
fn import_json() {
    check(&[
        (
            "{\n  \"password\":\n    \"opaque-multiline-42\",\n  \"label\": \"visible-ok\"\n}",
            &["opaque-multiline-42"],
            &["visible-ok"],
            true,
        ),
        (
            "{\"password\": \"opaque-cut-99",
            &["opaque-cut-99"],
            &[],
            false,
        ),
        (
            "{\n\"password\":\n987654,\n\"label\": \"num-ok\"\n}",
            &["987654"],
            &["num-ok"],
            true,
        ),
        (
            "{\"password\": 123456 , \"visible\": \"keep-me\"}",
            &["123456"],
            &["{\"password\":\"[redacted]\",\"visible\":\"keep-me\"}"],
            true,
        ),
        (
            "{\"note\": \"another } brace\", \"password\": 654321,\"visible\": \"keep-tight\"}",
            &["654321"],
            &["another } brace", "keep-tight"],
            true,
        ),
        (
            "{\"password\": bare-secret, \"other\": \"x\"}",
            &["bare-secret", "\"other\""],
            &[],
            false,
        ),
        (
            "note #1 {\"\\u0070assword\": \"escaped-inline-99\"}",
            &["escaped-inline-99"],
            &["note #1 "],
            true,
        ),
        (
            "\"\\u0070assword\": \"escaped-yaml-88\"",
            &["escaped-yaml-88"],
            &[REDACTED],
            true,
        ),
        (
            "{\"tokens\": [\"opaque-1\"], \"secret\": {\"a\": \"opaque-2\"}, \"log\": \"password=\\\"opaque-3\\\"\"}",
            &["opaque-1", "opaque-2", "opaque-3"],
            &["log"],
            true,
        ),
    ]);
}

#[test]
fn import_json_with_a_blank_before_the_brace() {
    let scrubbed = redact_session_text("{\"password\": 654321 }", PREFIXES);
    assert_eq!(scrubbed.text, "{\"password\":\"[redacted]\"}");
    assert!(scrubbed.complete);
}

#[test]
fn import_yaml() {
    check(&[
        (
            "api_key:\npassword: opaque-sibling-77\nlabel: ok",
            &["opaque-sibling-77"],
            &["api_key:\n", "password: [redacted]", "label: ok"],
            true,
        ),
        (
            "api_key: # empty key comment\npassword: opaque-55 # trailing comment\nlabel: ok",
            &["opaque-55"],
            &[
                "api_key: # empty key comment",
                "password: [redacted] # trailing comment",
                "label: ok",
            ],
            true,
        ),
        ("\"password\":\n123456", &["123456"], &[], true),
        (
            "password: secret,tail-leak\napi_key: abc]xyz-leak\ntoken: part1;part2-leak # keep-comment\nlabel: punct-ok",
            &["secret", "tail-leak", "xyz-leak", "part1", "part2-leak"],
            &["token: [redacted] # keep-comment", "label: punct-ok"],
            true,
        ),
        (
            "\"password\": yaml-secret, \"other\": leaked-val",
            &["yaml-secret", "leaked-val"],
            &[],
            true,
        ),
        (
            "\"password\": brace-secret}tail-leak",
            &["brace-secret", "tail-leak"],
            &[],
            true,
        ),
        (
            "# {\n\"password\": comment-secret, \"other\": comment-tail",
            &["comment-secret", "comment-tail"],
            &["# {"],
            true,
        ),
    ]);
    // These values stay as they are, so the text must be reported as incomplete.
    for text in [
        "api_key:\n  opaque-indented-88",
        "password: |\n  opaque-block-91",
        "\"password\": |\n  opaque-block-91",
        "\"password\": [redacted]\n  sneaky-body",
        "password: [redacted] trailing-token",
        "password: [redacted],tail-leak",
        "\"password\": [redacted],tail-leak",
        "\"password\": [redacted], \"other\": 1",
        "api_key: # comment before block\n  indented-after-comment",
        "\"password\":\n- listed",
    ] {
        assert!(!redact_session_text(text, PREFIXES).complete, "{text:?}");
    }
}

#[test]
fn a_cut_off_pem_key_is_hidden_to_the_end_and_reported() {
    let scrubbed = redact_session_text(
        "keep -----BEGIN RSA PRIVATE KEY-----\nMIIEmadeup\nmore\n\nlast line",
        PREFIXES,
    );
    assert_eq!(scrubbed.text, "keep [redacted]");
    assert!(!scrubbed.complete);
    check(&[
        (
            "-----BEGIN PRIVATE KEY-----\nMIIEmadeup\n-----END PRIV",
            &["MIIE", "END"],
            &[],
            false,
        ),
        (
            "{\"k\": \"-----BEGIN PRIVATE KEY-----\\nMIIEmadeup\"}",
            &["MIIE"],
            &[],
            false,
        ),
        (
            "/x/-----BEGIN PRIVATE KEY-----",
            &["BEGIN"],
            &["/x/[redacted]"],
            false,
        ),
        (
            "-----BEGIN CERTIFICATE-----\npublic\n-----END CERTIFICATE-----",
            &[],
            &["public"],
            true,
        ),
    ]);
}
