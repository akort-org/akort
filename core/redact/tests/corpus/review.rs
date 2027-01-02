//! The cases of the first review and the older gaps S2-15, each with its exact output.

use crate::{assert_hidden, assert_variants, redact};

#[track_caller]
fn check(text: &str, shown: &str, complete: bool) {
    let scrubbed = redact(text);
    assert_eq!(
        (scrubbed.text.as_str(), scrubbed.complete),
        (shown, complete),
        "{text}"
    );
}

#[test]
fn f325_overlapping_key_lines_hide_the_rest() {
    check(
        "-----BEGIN PRIVATE KEY-----\nbody-one\n-----END PRIVATE KEY-----BEGIN RSA PRIVATE KEY-----\npassword: \"fake\n-----END RSA PRIVATE KEY-----\nmade-up-tail",
        "[redacted]",
        false,
    );
}

#[test]
fn f329_text_before_a_closing_line() {
    check(
        "-----BEGIN PRIVATE KEY-----\nmade-up-one\ncomment -----END PRIVATE KEY-----\nmade-up-two",
        "[redacted]",
        false,
    );
}

#[test]
fn f329_text_after_a_closing_line() {
    check(
        "-----BEGIN PRIVATE KEY-----\nmade-up-one\n-----END PRIVATE KEY-----extra\nmade-up-two",
        "[redacted]",
        false,
    );
}

/// Too much, not too little: the base hides a key in one line of JSON to the end of the text.
#[test]
fn limit_f330_a_key_in_json_hides_the_rest() {
    let cases = [
        r#"{"message":"-----BEGIN PRIVATE KEY-----\nmade-up-body\n-----END PRIVATE KEY-----","status":"ok"}"#,
        r#"{"message":"-----BEGIN PRIVATE KEY-----\nmade-up-body\n-----END CERTIFICATE-----\nmore","status":"ok"}"#,
    ];
    assert_variants(cases.len(), 2);
    for text in cases {
        check(text, "{\"message\":\"[redacted]", false);
    }
}

#[test]
fn f331_a_quoted_value_may_begin_with_a_sign() {
    let cases = [
        "=made-up-moon77",
        ".made-up",
        ")made-up",
        "+made-up",
        "/made-up",
    ];
    assert_variants(cases.len(), 5);
    for value in cases {
        check(
            &format!("password:\"{value}\""),
            "password:\"[redacted]\"",
            true,
        );
    }
    check("ask(\"password:\")", "ask(\"password:\")", true);
}

#[test]
fn f332_a_header_with_a_sensitive_part_is_hidden_whole() {
    check(
        "Cookie:session_id=fake-11; spare=fake-22",
        "Cookie:[redacted]",
        true,
    );
}

#[test]
fn f332_an_indented_header_is_hidden_whole() {
    check(
        "  Cookie:fake-11; spare=fake-22",
        "  Cookie:[redacted]",
        true,
    );
}

/// Each case is its own test, so that a run says of every one whether it holds.
macro_rules! cases {
    ($($name:ident: $text:expr => $shown:expr, $complete:expr;)*) => {$(
        #[test]
        fn $name() {
            check($text, $shown, $complete);
        }
    )*};
}

cases! {
    header_authorization_without_a_space: "  Authorization:Digest a=made, b=up" => "  Authorization:[redacted]", true;
    header_whose_cookie_is_called_like_a_verb: "Cookie:read=made-up-value" => "Cookie:[redacted]", true;
    header_in_a_command: "curl -H \"Cookie:session_id=made; b=up\" x" => "curl -H \"Cookie:[redacted]", true;
    header_in_a_command_with_a_space: "curl -H 'Cookie: made=1; b=up' x" => "curl -H 'Cookie: [redacted]", true;

    s2_15_1_value_behind_a_scheme: "token=Bearer fake-abc123" => "token=[redacted]", true;
    s2_15_1_scheme_at_the_end_of_a_line: "token:Bearer\nfake-abc123" => "token:[redacted]", false;
    s2_15_2_comma: "DB_PASSWORD=alpha,omega" => "DB_PASSWORD=[redacted]", true;
    s2_15_2_semicolon: "DB_PASSWORD=alpha;omega" => "DB_PASSWORD=[redacted]", true;
    s2_15_2_ampersand: "DB_PASSWORD=alpha&omega" => "DB_PASSWORD=[redacted]", true;
    s2_15_3_pgp_closed: "-----BEGIN PGP PRIVATE KEY BLOCK-----\nmade-up-armor\n-----END PGP PRIVATE KEY BLOCK-----\ntail"
        => "[redacted]\ntail", true;
    s2_15_3_pgp_open: "a\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nmade-up-armor\n-----END PGP PUBLIC KEY BLOCK-----\ntail"
        => "a\n[redacted]", false;
    s2_15_4_closing_line_alone: "made-up-key-body\n-----END PRIVATE KEY-----\ntail" => "[redacted]\ntail", false;
    s2_15_5_bare_name_in_broken_json: r#"{"broken":oops, password:\"fake\"}"# => r#"{"broken":oops, password:[redacted]"#, false;
    s2_15_5_escaped_name_in_broken_json: r#"{"broken":oops, \"password\":\"fake\"}"#
        => r#"{"broken":oops, \"password\":[redacted]"#, true;
    s2_15_6_bracket: "(DB_PASSWORD=alpha)omega" => "(DB_PASSWORD=[redacted]", true;

    quote_without_proof_after_a_colon: "password:\"a\"b c" => "password:[redacted]", false;
    quote_without_proof_after_a_space: "password: \"a\"b c\nok" => "password: [redacted]", false;
    quote_without_proof_in_an_assignment: "PASSWORD='a'b c" => "PASSWORD=[redacted]", false;
    quote_with_proof: "password: \"a\", b" => "password: \"[redacted]\", b", true;
    quote_around_a_name: "password:\"api_key\": two words" => "password:[redacted]", false;
    quote_that_never_closes: "password:\"a b\nc" => "password:[redacted]", false;

    next_line_value: "password:\nmade-up\nok" => "password:\n[redacted]", false;
    next_line_is_a_key: "password:\nlabel: ok" => "password:\nlabel: ok", true;
    next_line_indented: "password:\n  made-up" => "password:\n  [redacted]", false;
    next_line_after_a_quoted_name: "\"password\":\nmade-up" => "\"password\":\n[redacted]", true;

    space_before_the_sign: "db_password = \"made-up\"" => "db_password = \"[redacted]\"", true;
    space_before_the_colon: "password : made-up" => "password : [redacted]", true;
}

cases! {
    quote_opened_by_a_lost_one: "--password=\"a\"x token: \":b\nmade-up" => "--password=[redacted]", false;
    quoted_name_before_a_comment: "\"password\":\n# --token : made-up\n  value" => "\"password\":\n# --token [redacted]\n  [redacted]", false;
    value_at_the_closing_quote: "password:\":a_password: \",b\"x\nc" => "password:[redacted]", false;

    yaml_block: "password: |\n  made\n\n    up\nlabel: ok" => "password: [redacted]", false;
    yaml_folded_block: "a:\n  password: >-\n    made\n    up\n  b: ok" => "a:\n  password: [redacted]", false;

    relative_colon_equals: "password := \"made-up\"" => "password :[redacted]", true;
    relative_arrow: "'password' => 'made-up'" => "'password' =[redacted]", true;
    relative_quoted_colon: "\"password\" : \"made-up\"" => "\"password\" : \"[redacted]\"", true;
    relative_tab: "password\t=\tmade-up" => "password\t=\t[redacted]", true;
    space_form_type: "password : string" => "password : string", true;
    space_form_count: "tokens = 1234" => "tokens = 1234", true;
    space_form_number: "password = 42" => "password = 42", true;

    empty_object: "private_key:{}" => "private_key:{}", true;
    two_names_for_one_later_value: "password: # a \"token\":\n  \"made\" b: c" => "password: # a \"token\":\n  [redacted]", false;
    quoted_name_after_a_blank: "secret= \"api_key\" : made-up" => "secret= [redacted]", false;
    name_in_a_quoted_value: "password: \"x token: a\" b" => "password: \"[redacted]\" b", true;
    cost_member: "{password:form.password}" => "{password:[redacted]", false;
    marker_of_a_bearer: "token: akort-agent:tok:00ff" => "token: [redacted]", true;
    ordinary_word_that_goes_on: "password:read-9f3a" => "password:[redacted]", true;
    header_in_quotes: "Cookie: \"a=made\"; b=up\nok" => "Cookie: [redacted]\nok", true;
    flag_on_the_next_line: "password:\n--token made-up" => "password:\n--token [redacted]", true;
    quoted_text_before_an_equals_sign: "ok \"a session_id=made\" =x" => "ok [redacted]", false;
    quoted_text_with_a_sign_before_a_colon: "label=\"a password: 'made-up' b=\": x" => "label=[redacted]", false;
    quoted_name_with_a_blank_before_an_equals_sign: "\"db password\" = made" => "\"db password\" = [redacted]", true;
    quoted_name_as_a_value: "password:\"api_key\" : x" => "password:[redacted]", false;
    closing_line_after_an_open_quote: "password: \"a\n-----END PRIVATE KEY-----\nb" => "password: [redacted]", false;
    escaped_quote_before_a_name: "say \\\"x password:\" made" => "say \\\"x password:[redacted]", false;
    marker_in_the_input: "password=[redacted]made-up b" => "password=[redacted]", true;
    marker_in_the_input_after_a_space: "password: [redacted] made-up" => "password: [redacted]", false;
}

// What the rule costs, as the documentation of the crate lists it.
cases! {
    cost_other_assignments: "API_KEY=x --password y count=42" => "API_KEY=[redacted]", true;
    cost_comment: "password: x # comment" => "password: [redacted]", true;
    cost_call: "connect(password=x).await;" => "connect(password=[redacted]", true;
    cost_condition: "if(token=x)return y" => "if(token=[redacted]", true;
    cost_header_command: "-H \"Cookie:a=1; b=2\" url" => "-H \"Cookie:[redacted]", true;
    cost_url: "https://a.test/?token=x&page=2" => "https://a.test/?token=[redacted]", true;
    cost_markup: "<label>Password:</label> **b**" => "<label>Password:[redacted]", true;
    cost_type: "token:AuthToken b" => "token:[redacted]", true;
    cost_image: "image: auth-token:1.2.3" => "image: auth-token:[redacted]", true;
    cost_prose: "password:see the wiki" => "password:[redacted]", true;
    cost_code: "let token = next();" => "let token = [redacted]", true;
    cost_message: "Here is the password:\nsee you" => "Here is the password:\n[redacted]", false;
    cost_escape: "printf(\"password:\\n\")" => "printf(\"password:[redacted]", true;
}

#[test]
fn twice_gives_the_same_text_as_once() {
    let cases = [
        "password=[redacted]made-up",
        "password: |\n  made\n  up",
        "password:\nmade-up",
        "{\"a\":\"token=x y\"} password:\"a\"b",
        "https://a:b@c.test/?token=x",
        "-----BEGIN PRIVATE KEY-----\nx",
    ];
    assert_variants(cases.len(), 6);
    for text in cases {
        let once = redact(text).text;
        assert_eq!(redact(&once).text, once, "{text}");
    }
}

// An incomplete text is hidden from the first place whose end is not proven.
cases! {
    open_bracket_after_an_equals_sign: "secrets = {\n a: \"made-up\"\n}" => "secrets = [redacted]", false;
    open_bracket_after_a_colon: "secrets: [\n made,\n up\n]\nok" => "secrets: [redacted]", false;
    deeper_name_below_a_name: "ok: 1\nsecrets:\n  db: made-up\nok: 2" => "ok: 1\nsecrets:\n  [redacted]", false;
    deeper_line_below_a_quoted_header: "Cookie: \"made\"\n  up\nok" => "Cookie: [redacted]\n  [redacted]", false;
    deeper_line_below_a_value: "password: made\n  up: b\nok" => "password: [redacted]\n  [redacted]", false;
    unescaped_quote_in_broken_json: r#"{"password":"my" secret","user":"x"}"# => r#"{"password":[redacted]"#, false;
    name_that_cannot_be_decoded: r#"{"pa\x": made, "b": 1"# => r#"{"pa\x": [redacted]"#, false;
    broken_json_is_text: r#"{"broken":oops, "password":"made", "b":1}"#
        => r#"{"broken":oops, "password":"[redacted]", "b":1}"#, false;
    broken_json_without_a_name: "{\"a\": oops, \"b\": 1" => "{\"a\": oops, \"b\": 1", true;
    code_with_an_open_brace: "fn f() {\n    let token = next();\n    ok();" => "fn f() {\n    let token = [redacted]\n    ok();", true;
    name_at_the_very_end: "{\"password\":" => "{\"password\":", false;
    open_quote_in_a_json_string: r#"{"a":"token: \"made","b":1}"# => r#"{"a":"token: [redacted]","b":1}"#, false;
}

// Known places where a part can show, as the documentation of the crate lists them.
cases! {
    limit_value_below_a_backslash: "PASSWORD=made\\\nup\nok" => "PASSWORD=[redacted]\nup\nok", true;
    limit_value_below_a_scheme: "password: Bearer\nmade-up" => "password: [redacted]\nmade-up", true;
    limit_value_below_another_scheme: "password:api-key\nmade-up" => "password:[redacted]\nmade-up", true;
    limit_type_that_goes_on: "password:string.made-up" => "password:string.made-up", true;
    limit_escaped_quote_in_single_quotes: "ask('a\\') password:' made-up'" => "ask('a\\') password:' made-up'", true;
    limit_two_keys_on_one_line: "-----BEGIN PRIVATE KEY----- -----BEGIN RSA PRIVATE KEY-----\nx\n-----END PRIVATE KEY-----\nmade-up" => "[redacted]\nmade-up", true;
    limit_object_in_a_quoted_text: "ask('{\"a\":1} password:') ok" => "ask('{\"a\":1} password:[redacted]", false;
    limit_escaped_quote_at_the_end_of_a_string: r#"{"a":"password: \"made-up\\\""}"# => r#"{"a":"password: \"[redacted]\""}"#, true;
    limit_value_below_an_open_quote: "password: x token: \"a\nmade-up\" b" => "password: [redacted]\nmade-up\" b", true;
    limit_open_brace_without_an_indent: "secrets={\na: \"made-up\"\n}" => "secrets=[redacted]\na: \"made-up\"\n}", true;
    limit_comment_behind_an_empty_value: "password: # made-up" => "password: # made-up", true;
    limit_comma_in_broken_json: r#"{"password":"my", secret"}"# => r#"{"password":"[redacted]", secret"}"#, false;
    limit_quote_inside_a_value: "password: \"my\" secret\"" => "password: \"[redacted]\" secret\"", true;
    limit_value_in_pieces: "password = \"made\" +\n\"up\"" => "password = \"[redacted]\" +\n\"up\"", true;
}

/// F384: what the credential rule takes for white space also keeps the value of a hidden scheme going.
#[test]
fn f384_a_scheme_before_white_space_beyond_ascii_keeps_its_value() {
    let blanks = [
        "\u{a0}", "\u{85}", "\u{2003}", "\u{2028}", "\u{b}", " \u{a0} ",
    ];
    assert_variants(blanks.len(), 6);
    for blank in blanks {
        for scheme in ["Bearer", "basic", "x/Bearer"] {
            let text = format!("password:{scheme}{blank}\nmoon-77");
            check(&text, "password:[redacted]", false);
            check(
                &format!("{text}\npassword: \"other"),
                "password:[redacted]",
                false,
            );
        }
    }
}

/// F385: what goes on below a hidden value is hidden, or the text is incomplete.
#[test]
fn f385_a_quoted_text_over_two_lines_below_a_value() {
    let cases = [
        "password: x\n# \"a\n  moon-77\": b\nafter",
        "password: x\n# token: \"a\n  moon-77\"",
        "password: x\n# token: \"a\n  moon-77\"\nafter",
    ];
    assert_variants(cases.len(), 3);
    for text in cases {
        let scrubbed = redact(text);
        assert!(!scrubbed.complete, "{text:?}: {scrubbed:?}");
        assert_hidden(&scrubbed.text, &["moon-77"]);
    }
}

/// An object in a comment below a name: its deeper lines would count as the value, but the base writes it on one line.
#[test]
fn limit_an_object_in_a_comment_below_a_name() {
    check(
        "password:made-up\n# log {\n  \"note\":\"x\"\n}\nok",
        "password:[redacted]\n# log {\"note\":\"x\"}\nok",
        true,
    );
    check(
        "password: made-up\n# log {\n  \"note\":\"x\"\n}\nok",
        "password: [redacted]\n# log {\"note\":\"x\"}\nok",
        false,
    );
}

/// The dashes are escapes, so the whole text shows no key, and nobody asks again for the string.
#[test]
fn limit_a_wrong_closing_line_behind_escaped_dashes() {
    check(
        r#"{"a":"\u002d----BEGIN PRIVATE KEY-----\nx\n-----END CERTIFICATE-----\n\u002d----BEGIN PRIVATE KEY-----\nmade-up"}"#,
        r#"{"a":"[redacted]\nmade-up"}"#,
        true,
    );
}
