// SPDX-License-Identifier: AGPL-3.0-only

use akort_redact::BearerPrefixes;

use super::*;

const PREFIXES: BearerPrefixes<'static> = BearerPrefixes::new(["akort-agent:", "akort-bridge:"]);

/// One made-up secret of each shape that fits the form of an id.
const SECRETS: [&str; 6] = [
    "sk-ant-api03-madeup1234567890",
    "ghp_abcdefghijklmnop",
    "AKIAMADEUP1234567890",
    "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ1c2VyIn0.signature123456",
    "akort-agent:tok123:deadbeefcafebabe",
    "akort-bridge:b-1:ffeeddccbbaa9988",
];

/// Refused alone and in both places of a key that is sent directly, so there is no key to read or store with.
#[track_caller]
fn assert_refused(raw: &str) {
    assert_eq!(Opaque::new(raw, PREFIXES), Err(Refused), "{raw:?}");
    for (location, id) in [(raw, "id"), ("place", raw)] {
        let key = ThreadKey::new(SourceId::Codex, location, id, PREFIXES);
        assert_eq!(key, Err(Refused), "{raw:?}");
    }
}

#[track_caller]
fn assert_kept(raw: &str) {
    let key = ThreadKey::new(SourceId::T3Code, raw, raw, PREFIXES).expect(raw);
    assert_eq!((key.location.as_str(), key.id.as_str()), (raw, raw));
}

fn encoded(raw: &str) -> String {
    raw.bytes().map(|b| format!("%{b:02X}")).collect()
}

#[test]
fn ids_of_the_sources_are_kept_as_they_are() {
    for raw in [
        "0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f",
        "sessions/2026/04/01/rollout-2026-04-01T10-11-12-0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f.jsonl",
        "projects/-home-someone--work-app/0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f.jsonl",
        "thread:delegated-task:command%3Amcp%3A0198b1c0-7c2e-7a40-9d11-2a3b4c5d6e7f%3Adelegate-task%3Abuild",
        "claude",
        "a..b",
    ] {
        assert_kept(raw);
    }
    assert_kept(&"x".repeat(512));
}

#[test]
fn an_id_of_another_form_is_refused() {
    for raw in [
        "", "a b", " a", "a\nb", "a\0b", "a\\b", "a=b", "é", "..", "../a", "a/../b", "a/..",
    ] {
        assert_refused(raw);
    }
    assert_refused(&"x".repeat(513));
}

#[test]
fn an_id_that_holds_a_secret_is_refused() {
    for secret in SECRETS {
        assert_refused(secret);
        assert_refused(&format!("sessions/{secret}"));
    }
}

#[test]
fn a_token_encoded_once_or_twice_is_refused() {
    for secret in SECRETS {
        let once = encoded(secret);
        assert_refused(&once);
        assert_refused(&once.replace('%', "%25"));
    }
    assert_refused("thread:x%3Aakort-agent%3Atok123%3Adeadbeefcafebabe");
}

#[test]
fn a_token_right_after_an_encoded_slash_is_refused() {
    for secret in SECRETS {
        for slash in ["%2F", "%2f", "%252F"] {
            assert_refused(&format!("sessions{slash}{secret}"));
        }
    }
}

#[test]
fn a_token_with_a_broken_escape_is_refused() {
    for secret in SECRETS {
        for broken in ["%", "%z", "%zz", "%4"] {
            assert_refused(&format!("{}{broken}", encoded(secret)));
        }
    }
    for between in [
        "%67hp_abcdefgh%zzijklmnop",
        "%73k-ant-api03%zz-madeup1234567890",
        "akort-agent%3Atok123%zz%3Adeadbeefcafebabe",
        "%zz%2Fghp_abcdefghijklmnop",
        "%FF%2Fghp_abcdefghijklmnop",
        // Broken until `%33` became `3`.
        "%7%33k-ant-api03-madeup1234567890",
    ] {
        assert_refused(between);
    }
}

#[test]
fn a_harmless_name_with_a_percent_sign_is_kept() {
    for raw in [
        "100%",
        "50%-done",
        "%",
        "%zz",
        "%F",
        "name%20of%20it",
        "a%2525b",
    ] {
        assert_kept(raw);
    }
}

#[test]
fn escapes_that_are_no_utf8_are_kept() {
    for raw in ["a%FFb", "%E2%82", "%25FF", "%C3%28-name"] {
        assert_kept(raw);
    }
}

#[test]
fn a_refused_id_is_in_no_text_about_it() {
    let refused = Opaque::new(SECRETS[1], PREFIXES).expect_err("refused");
    let error = ReadError::from(refused);
    for shown in [
        format!("{refused} {refused:?}"),
        format!("{error} {error:?}"),
    ] {
        assert!(!shown.contains("ghp_"), "{shown}");
    }
    assert_eq!(error.reason(), "its id cannot be shown");
}

#[test]
fn a_source_keeps_its_stored_word() {
    let words = SourceId::ALL.map(SourceId::as_str);
    assert_eq!(words, ["local", "t3_code", "claude_code", "codex"]);
    for id in SourceId::ALL {
        assert_eq!(SourceId::parse(id.as_str()), Some(id));
    }
    assert_eq!(SourceId::parse("repo"), None);
}

#[test]
fn skipped_things_are_counted_by_reason() {
    let mut skipped = Vec::new();
    for (reason, count) in [
        ("empty", Some(2)),
        ("archived", None),
        ("side chat", Some(0)),
        ("empty", Some(1)),
        ("archived", Some(4)),
    ] {
        Skipped::add(&mut skipped, reason, count);
    }
    let found: Vec<_> = skipped.iter().map(|s| (s.reason, s.count)).collect();
    assert_eq!(found, [("empty", Some(3)), ("archived", None)]);
}
