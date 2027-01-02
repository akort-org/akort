//! The texts at which a rewritten scan showed what the base hides, and what the second pass has to get right when it
//! reads the output of the first one.

use akort_redact::{TooLong, redact_imported_text};

use crate::{PREFIXES, assert_hidden, assert_variants, redact};

/// Everything called `moon` is a secret.
#[track_caller]
fn hides_moons(texts: &[&str], promised: usize) {
    assert_variants(texts.len(), promised);
    for text in texts {
        assert_hidden(&redact(text).text, &["moon"]);
        assert_hidden(&redact(&format!("{text}\nafter")).text, &["moon"]);
    }
}

#[track_caller]
fn check(text: &str, shown: &str, complete: bool) {
    let found = redact(text);
    assert_eq!(
        (found.text.as_str(), found.complete),
        (shown, complete),
        "{text}"
    );
}

#[test]
fn f415_a_flag_inside_of_a_quoted_text_with_a_sign() {
    let cases = [
        r#""a --password moon-77" = ok"#,
        "'a --password moon-77' = ok",
        r#""a --password moon-77" = "ok""#,
    ];
    hides_moons(&cases, 3);
}

#[test]
fn f416_an_object_inside_of_a_login_inside_of_a_value() {
    let text = r#"password: "a https://u{"b":"token: moon-1"}@h/ d" moon-2"#;
    hides_moons(&[text], 1);
}

#[test]
fn f417_a_long_name_with_an_escaped_quote() {
    let dashes = "-".repeat(1025);
    let double = format!(r#""a\"{dashes}pass": "moon-77""#);
    let single = format!(r"'a\'{dashes}pass': 'moon-77'");
    hides_moons(&[&double, &single], 2);
}

#[test]
fn f418_an_escape_inside_of_a_login_in_json() {
    let logins = [
        r"\u0020user:moon-77",
        r"\u00a0user:moon-77",
        r"\u2028user:moon-77",
        r"user\u002fmoon-77",
        r"user\u003fmoon-77",
        r"user\u0023moon-77",
        r"user\u0022moon-77",
        r"user\u0027moon-77",
        r"user\u0029moon-77",
    ];
    assert_variants(logins.len(), 9);
    for login in logins {
        check(
            &format!(r#"{{"u":"https://{login}@h"}}"#),
            r#"{"u":"https://[redacted]@h"}"#,
            true,
        );
    }
}

/// What stands behind a lone closing line is a text of its own, with quotes and indents of its own.
#[test]
fn f419_a_name_directly_behind_a_lone_closing_line() {
    check(
        "ask(\"-----END PRIVATE KEY-----password:\" moon-77\"",
        "[redacted]password:\"[redacted]\"",
        false,
    );
    check(
        "  -----END PRIVATE KEY-----password:\n  note: moon-77",
        "[redacted]password:\n  [redacted]",
        false,
    );
}

#[test]
fn a_name_in_an_object_whose_quotes_cross_the_ones_outside() {
    let cases = [
        "password=x {\"k\":\n\"token: 'a\"} token: q' moon",
        "\"pa\\x\": \"b\ntoken: c\" moon",
        r#"password: "a {"b":"c"} token: moon-1" moon-2"#,
        "password: x {\"a\":1,\n\"token\": 5} moon",
    ];
    hides_moons(&cases, 4);
}

/// The base writes an object anew on one line, so the indent of its last line is lost. A name behind it is taken to
/// have none, so a deeper line below it is hidden whatever the first line of the object had.
#[test]
fn a_name_behind_an_object_over_several_lines() {
    let cases = [
        // The object began deeper than it ended: compared with its first line, `note` is not deeper than the name.
        (
            "      {\n \"a\": 1\n} password:\n  note: moon",
            "      {\"a\":1} password:\n  [redacted]",
        ),
        (
            "      {\n \"a\": 1\n} password:moon\n  note: moon",
            "      {\"a\":1} password:[redacted]\n  [redacted]",
        ),
        // It ended deeper, so nobody can tell any more that `note` is a name of its own. Too much, not too little.
        (
            "x {\n \"a\": 1\n  } password:\n  note: moon",
            "x {\"a\":1} password:\n  [redacted]",
        ),
    ];
    assert_variants(cases.len(), 3);
    for (text, shown) in cases {
        check(text, shown, false);
    }
    // On the same level it is another name, as everywhere.
    check(
        "{\n \"a\": 1\n} password:\nlabel: ok",
        "{\"a\":1} password:\nlabel: ok",
        true,
    );
}

/// A quote inside of an object opens nothing behind it.
#[test]
fn an_apostrophe_in_an_object_is_not_counted_behind_it() {
    check(
        r#"{"a":"it's"} password:' moon' x"#,
        r#"{"a":"it's"} password:'[redacted]' x"#,
        true,
    );
    check(
        r#"{"a":"it's"} ask('password:') ok"#,
        r#"{"a":"it's"} ask('password:') ok"#,
        true,
    );
}

/// The base hides a name that looks like a token, and the value keeps its place behind the marker.
#[test]
fn a_hidden_name_still_has_a_value() {
    check("tok_my_password:moon", "[redacted]:[redacted]", true);
    check("tok_my_password=moon)moon", "[redacted]=[redacted]", true);
    check(
        "see ghp_abcdefgh1: works",
        "see [redacted]: [redacted]",
        true,
    );
}

/// Of `secrets={` the base hides the bracket too; a deeper line says that one was there.
#[test]
fn a_hidden_bracket_goes_on_in_deeper_lines() {
    check(
        "secrets={\n a: \"moon\"\n}",
        "secrets=[redacted]\n [redacted]",
        false,
    );
}

/// A place in a decoded string is found again in the written one, whatever stands escaped before it.
#[test]
fn a_string_of_an_object_is_judged_decoded() {
    let cases = [
        (
            r#"{"a":"\ud83e\udd80\t\"é\" password:moon","b":1}"#,
            r#"{"a":"🦀\t\"é\" password:[redacted]","b":1}"#,
            true,
        ),
        (
            r#"{"a":"x\npassword:moon\nb: \\"}"#,
            r#"{"a":"x\npassword:[redacted]\nb: \\"}"#,
            true,
        ),
        (
            r#"{"a":"{\"b\":\"password:moon\\n\\u0007c\"}"}"#,
            r#"{"a":"{\"b\":\"password:[redacted]\\n\\u0007c\"}"}"#,
            true,
        ),
        (
            r#"{"a":["password:\nmoon"],"b":"ok"}"#,
            r#"{"a":["password:\n[redacted]"],"b":"ok"}"#,
            false,
        ),
    ];
    assert_variants(cases.len(), 4);
    for (text, shown, complete) in cases {
        check(text, shown, complete);
    }
}

/// `\x` is no JSON, so the base reads the text as broken and only says that it is incomplete. Without the `\x`, which it
/// hides, the output is a valid object, whose names would count as judged although they were not.
#[test]
fn an_object_with_a_visible_secret_is_plain_text() {
    check(
        "{\"a\":\"token=\\x\",\n\"password\":[\"moon\"]}",
        "{\"a\":\"token=[redacted]\n\"password\":[redacted]",
        false,
    );
}

/// Only `Bearer` and `Basic` at the end of a line say that the value goes on below.
#[test]
fn a_word_that_ends_like_a_scheme_hides_only_its_line() {
    let values = [
        "let secret = this.token",
        "let password = get_token",
        "let secret = token",
        "const auth_key = my_basic",
    ];
    assert_variants(values.len(), 4);
    for line in values {
        let (name, _) = line.split_once(" = ").expect("a value");
        check(
            &format!("{line}\nfn stays() {{}}"),
            &format!("{name} = [redacted]\nfn stays() {{}}"),
            true,
        );
    }
    for scheme in ["Bearer", "Basic"] {
        check(
            &format!("password:{scheme}\nmoon"),
            "password:[redacted]",
            false,
        );
    }
}

/// A wrong closing line hides all from the first marker on, and what stands before it is judged like any text.
#[test]
fn a_wrong_closing_line_leaves_the_text_before_it() {
    check(
        "password:made-up\n-----BEGIN PRIVATE KEY-----\na\n-----END CERTIFICATE-----\nmoon\n-----END PRIVATE KEY-----\nmoon",
        "password:[redacted]\n[redacted]",
        false,
    );
    check(
        "-----BEGIN CERT----- -----END PRIVATE KEY-----\nmoon\n-----END PRIVATE KEY-----\nmoon",
        "[redacted]",
        false,
    );
}

/// Too long is a reason of its own, and no text comes with it.
#[test]
fn a_text_of_more_than_256_kib_is_too_long() {
    const LIMIT: usize = 262_144;

    let longest = "a".repeat(LIMIT);
    check(&longest, &longest, true);
    // Bytes count, not characters.
    for text in [format!("{longest}a"), "é".repeat(LIMIT / 2 + 1)] {
        let bytes = text.len();
        assert_eq!(
            redact_imported_text(&text, PREFIXES),
            Err(TooLong { bytes })
        );
    }
}
