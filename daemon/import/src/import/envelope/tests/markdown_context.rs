// SPDX-License-Identifier: AGPL-3.0-only
//! Regression tests for shared Markdown context across leading, trailing, and title scans.

use super::*;

const EMITTED_RUNTIME: &str = "<runtime_info>In case you're asked: you are running in T3 Code through the Codex harness. No need to mention this otherwise. You can embed images and videos in your response using Markdown with absolute file paths.</runtime_info>";

#[test]
fn lazy_quote_continuation_blocks_ownership_and_title_stripping() {
    let single = format!("> Please explain this example:\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&single, false), Signal::None);
    assert_eq!(title_text(&single), Some(single.as_str()));

    let multiline =
        format!("> Please explain this example:\nstill inside quote\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&multiline, false), Signal::None);
    assert_eq!(title_text(&multiline), Some(multiline.as_str()));

    let nested = format!("> > Nested quote:\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&nested, false), Signal::None);
    assert_eq!(title_text(&nested), Some(nested.as_str()));

    let compact_nested = format!(">>Nested quote:\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&compact_nested, false), Signal::None);
    assert_eq!(title_text(&compact_nested), Some(compact_nested.as_str()));

    let after_blank = format!("> Please explain this example:\n\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&after_blank, false), Signal::Strong);
    assert_eq!(
        title_text(&after_blank),
        Some("> Please explain this example:")
    );

    let nested_after_blank = format!("> > Nested quote:\n\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&nested_after_blank, false), Signal::Strong);
    assert_eq!(title_text(&nested_after_blank), Some("> > Nested quote:"));
}

#[test]
fn wrapper_body_with_fenced_or_quoted_close_tag_stays_contained() {
    let backtick_fenced = format!(
        "<environment_context>\n```xml\n</environment_context>\n{EMITTED_RUNTIME}\n```\n\
         </environment_context>\nReal prompt"
    );
    assert_eq!(managed_signal(&backtick_fenced, false), Signal::None);
    assert_eq!(title_text(&backtick_fenced), Some("Real prompt"));

    let tilde_fenced = format!(
        "<permissions instructions>\n~~~xml\n</permissions instructions>\n{EMITTED_RUNTIME}\n~~~\n\
         </permissions instructions>\nReal prompt"
    );
    assert_eq!(managed_signal(&tilde_fenced, false), Signal::None);
    assert_eq!(title_text(&tilde_fenced), Some("Real prompt"));

    let unclosed_backtick =
        format!("<environment_context>\n```xml\n</environment_context>\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&unclosed_backtick, false), Signal::None);
    assert_eq!(title_text(&unclosed_backtick), None);

    let unclosed_tilde =
        format!("<environment_context>\n~~~\n</environment_context>\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&unclosed_tilde, false), Signal::None);
    assert_eq!(title_text(&unclosed_tilde), None);

    let explicit_quoted_close = format!(
        "<system-reminder>\n> </system-reminder>\n{EMITTED_RUNTIME}\n</system-reminder>\nReal prompt"
    );
    assert_eq!(managed_signal(&explicit_quoted_close, false), Signal::None);
    assert_eq!(title_text(&explicit_quoted_close), Some("Real prompt"));

    let quote_before_real_close =
        format!("<system-reminder>\n> quoted note\n</system-reminder>\n{EMITTED_RUNTIME}\nFix it");
    assert_eq!(
        managed_signal(&quote_before_real_close, false),
        Signal::Strong
    );
    assert_eq!(title_text(&quote_before_real_close), Some("Fix it"));
}

#[test]
fn leading_wrapper_before_indented_or_quoted_example_keeps_title() {
    let negated = "<runtime_info>We are not running in T3 Code</runtime_info>";
    let indented = format!("<environment_context>env</environment_context>\n\n    {negated}");
    assert_eq!(managed_signal(&indented, false), Signal::None);
    assert_eq!(title_text(&indented), Some(negated));

    let indented_emitted =
        format!("<environment_context>env</environment_context>\n\n    {EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&indented_emitted, false), Signal::None);
    assert_eq!(title_text(&indented_emitted), Some(EMITTED_RUNTIME));

    let indented_with_trailing = format!(
        "<environment_context>env</environment_context>\n\n    {negated}\n\
         <system-reminder>tail</system-reminder>"
    );
    assert_eq!(managed_signal(&indented_with_trailing, false), Signal::None);
    assert_eq!(title_text(&indented_with_trailing), Some(negated));

    let tilde_example =
        format!("<environment_context>env</environment_context>\n\n~~~xml\n{EMITTED_RUNTIME}\n~~~");
    assert_eq!(managed_signal(&tilde_example, false), Signal::None);
    assert_eq!(
        title_text(&tilde_example),
        Some(format!("~~~xml\n{EMITTED_RUNTIME}\n~~~").as_str())
    );

    let nested_quote_example =
        format!("<environment_context>env</environment_context>\n\n> > {EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&nested_quote_example, false), Signal::None);
    assert_eq!(
        title_text(&nested_quote_example),
        Some(format!("> > {EMITTED_RUNTIME}").as_str())
    );
}

#[test]
fn a_close_tag_ends_a_quote_only_for_a_wrapper_of_the_leading_chain() {
    let quote = "> Please explain this example:";
    let closed = "<system-reminder>note</system-reminder>";
    for before in [
        String::new(),
        format!("{closed}\n"),
        "<system-reminder>\nnote\n</system-reminder>\n".to_owned(),
        "What does <system-reminder> do?\n".to_owned(),
        "`<system-reminder>` is a tag\n".to_owned(),
        "> <system-reminder>\n\n".to_owned(),
        "```\n<system-reminder>\n```\n".to_owned(),
        "<system-reminder/>\n".to_owned(),
        "<environment_context>\nenv\n</environment_context>\n".to_owned(),
        "A span `over\n<system-reminder>\nlines` here\n".to_owned(),
        "Hello\n<system-reminder>\nnot leading\n".to_owned(),
    ] {
        let text = format!("{before}{quote}\n</system-reminder>\n{EMITTED_RUNTIME}");
        assert_ne!(managed_signal(&text, false), Signal::Strong, "{text}");
        if let Some(title) = title_text(&text) {
            assert!(title.contains(EMITTED_RUNTIME), "{title}");
        }
    }
    let stray = format!("{quote}\n</system-reminder>\n{EMITTED_RUNTIME}");
    assert_eq!(managed_signal(&stray, false), Signal::None);
    assert_eq!(title_text(&stray), Some(stray.as_str()));

    for wrapper in [
        format!("<system-reminder>\n{quote}\n</system-reminder>"),
        format!("{closed}\n<system-reminder>\n{quote}\n</system-reminder>"),
        format!("<user_request><system-reminder>\n{quote}\n</system-reminder>\nGo</user_request>"),
    ] {
        let text = format!("{wrapper}\n{EMITTED_RUNTIME}");
        assert_eq!(managed_signal(&text, false), Signal::Strong, "{text}");
    }
}

#[test]
fn a_trailing_note_counts_only_where_umcode_puts_it() {
    for quoted in [
        "> The log ended with these lines:\n>     warning from the wrapper\n</system-reminder>",
        "- > a quote in a list",
        "1. > a quote in a list",
        "> a quote\n>\tindented\nand on",
        "The harness adds this:",
        "Hello\n</user_request>",
    ] {
        let text = format!("{quoted}\n{EMITTED_RUNTIME}");
        assert_ne!(managed_signal(&text, false), Signal::Strong, "{text}");
    }
    for genuine in [
        "Fix the bug\n\n",
        "Fix the bug\r\n\r\n",
        "> a quote\n>     indented\n\n",
        "<user_request>\nFix\n> a quote\n</user_request>\n",
        "<user_request>Fix</user_request>",
        "",
    ] {
        let text = format!("{genuine}{EMITTED_RUNTIME}");
        assert_eq!(managed_signal(&text, false), Signal::Strong, "{text}");
    }
    let quoted_last = format!("<user_request>\nFix\n> a quote\n</user_request>\n{EMITTED_RUNTIME}");
    assert_eq!(title_text(&quoted_last), Some("Fix\n> a quote"));
}
