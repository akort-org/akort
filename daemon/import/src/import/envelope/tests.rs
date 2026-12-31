// SPDX-License-Identifier: AGPL-3.0-only
//! Table-driven synthetic tests for injected envelope stripping and ownership signals.

use super::*;

#[test]
fn every_known_drop_tag_is_stripped_from_leading_and_trailing_positions() {
    let tags = [
        "system-reminder",
        "ide_opened_file",
        "ide_selection",
        "local-command-caveat",
        "local-command-stdout",
        "local-command-stderr",
        "command-name",
        "command-message",
        "command-args",
        "external_umcode_orchestration",
        "external_umcode_orchestration_roles",
        "external_umcode_orchestration_status",
        "external_umcode_orchestration_promotion",
        "external_custom-1",
        "t3_code_instructions",
        "t3_code_orchestration_instructions",
        "role_guidelines",
        "t3_context",
        "runtime_info",
        "ADDITIONAL_METADATA",
        "environment_context",
        "user_instructions",
        "INSTRUCTIONS",
        "recommended_plugins",
        "in-app-browser-context",
        "task-notification",
        "bash-input",
        "bash-stdout",
        "bash-stderr",
    ];
    for tag in tags {
        let leading = format!("<{tag}>injected</{tag}>\nUser prompt");
        assert_eq!(title_text(&leading), Some("User prompt"), "leading {tag}");

        let trailing = format!("User prompt\n<{tag}>injected</{tag}>");
        assert_eq!(title_text(&trailing), Some("User prompt"), "trailing {tag}");

        let only = format!("  <{tag}>only boilerplate</{tag}>  ");
        assert_eq!(title_text(&only), None, "only {tag}");
    }
}

#[test]
fn title_text_handles_chains_unwrap_attributes_nesting_unclosed_and_prose() {
    let cases = [
        (
            "chained leading and trailing with unwrap",
            "<external_umcode_orchestration updated_at=\"2026-01-01\">meta</external_umcode_orchestration>\
             <t3_code_instructions>rules</t3_code_instructions>\n\
             <user_request>\n<role_guidelines role=\"implementer\" bytes=\"42\">g</role_guidelines>\n\
             Fix parser edge case\n<system-reminder>note</system-reminder>\n</user_request>\
             <runtime_info>info</runtime_info>",
            Some("Fix parser edge case"),
        ),
        (
            "wake unwrap with attributes and nested reminder",
            "<wake id=\"w1\" from=\"parent\"><system-reminder>ctx</system-reminder>Resume work</wake>",
            Some("Resume work"),
        ),
        (
            "codex heading and request marker",
            "# AGENTS.md instructions for /work/repo\n\n<INSTRUCTIONS>rules</INSTRUCTIONS>\n\
             <environment_context>env</environment_context>\n## My request for Codex:\nAdd unit tests",
            Some("Add unit tests"),
        ),
        (
            "interrupted markers alone are boilerplate",
            "[Request interrupted by user]",
            None,
        ),
        (
            "interrupted for tool use alone is boilerplate",
            "[Request interrupted by user for tool use]\n<system-reminder>x</system-reminder>",
            None,
        ),
        (
            "interrupted marker followed by real prompt",
            "[Request interrupted by user]\nActually run the migration",
            Some("Actually run the migration"),
        ),
        (
            "same-name nested drop tag",
            "<system-reminder>outer <system-reminder>inner</system-reminder> tail</system-reminder>Real title",
            Some("Real title"),
        ),
        (
            "same-name nested trailing drop tag",
            "Real title <system-reminder>outer <system-reminder>inner</system-reminder> tail</system-reminder>",
            Some("Real title"),
        ),
        (
            "attribute with closing angle bracket inside quotes",
            "<role_guidelines note=\"a > b\" role=\"impl\" bytes=\"1\">body</role_guidelines>Keep this",
            Some("Keep this"),
        ),
        (
            "unclosed leading drop tag yields none",
            "<t3_code_instructions>cut off before close\nreal text?",
            None,
        ),
        (
            "unclosed leading opening tag yields none",
            "<external_umcode_orchestration updated_at=\"cut",
            None,
        ),
        (
            "unclosed nested same-name tag yields none",
            "<system-reminder>a <system-reminder>b</system-reminder> still open",
            None,
        ),
        (
            "unclosed unwrap tag yields none",
            "<user_request>never closed",
            None,
        ),
        (
            "tag name boundary prevents prefix collision",
            "<command-names>not a command-name</command-names>",
            Some("<command-names>not a command-name</command-names>"),
        ),
        (
            "empty external suffix is unknown",
            "<external_>keep</external_>",
            Some("<external_>keep</external_>"),
        ),
        (
            "unknown html and jsx tags stay untouched",
            "<Button variant=\"primary\"><div>Submit</div></Button>",
            Some("<Button variant=\"primary\"><div>Submit</div></Button>"),
        ),
        (
            "mid-sentence prose mentions stay untouched",
            "Why does <system-reminder> or <role_guidelines> appear in logs?",
            Some("Why does <system-reminder> or <role_guidelines> appear in logs?"),
        ),
        (
            "only boilerplate chain yields none",
            "# AGENTS.md instructions for /r\n<INSTRUCTIONS>x</INSTRUCTIONS><system-reminder>y</system-reminder>",
            None,
        ),
    ];
    for (label, input, expected) in cases {
        assert_eq!(title_text(input), expected, "{label}");
    }
}

#[test]
fn managed_signal_distinguishes_exact_injected_shapes_weak_and_prose() {
    let cases = [
        (
            "exact orchestration root",
            "<external_umcode_orchestration updated_at=\"1\">x</external_umcode_orchestration>hi",
            false,
            Signal::Strong,
        ),
        (
            "exact orchestration roles",
            "<external_umcode_orchestration_roles>x</external_umcode_orchestration_roles>hi",
            false,
            Signal::Strong,
        ),
        (
            "exact orchestration status",
            "<external_umcode_orchestration_status>x</external_umcode_orchestration_status>hi",
            false,
            Signal::Strong,
        ),
        (
            "exact orchestration promotion",
            "<external_umcode_orchestration_promotion>x</external_umcode_orchestration_promotion>hi",
            false,
            Signal::Strong,
        ),
        (
            "role_guidelines with role and bytes",
            "<system-reminder>ok</system-reminder><role_guidelines role=\"implementer\" bytes=\"99\">g</role_guidelines>hi",
            false,
            Signal::Strong,
        ),
        (
            "role_guidelines inside wake",
            "<wake id=\"1\"><role_guidelines role=\"lead\" bytes=\"12\">g</role_guidelines>hi</wake>",
            false,
            Signal::Strong,
        ),
        (
            "t3_context with version",
            "<t3_context version=\"1\">ctx</t3_context>hi",
            false,
            Signal::Strong,
        ),
        (
            "t3_code_instructions followed by user_request",
            "<t3_code_instructions>rules</t3_code_instructions>\n<user_request>do it</user_request>",
            false,
            Signal::Strong,
        ),
        (
            "t3_code_orchestration_instructions followed by cut user_request",
            "<t3_code_orchestration_instructions>rules</t3_code_orchestration_instructions><user_request>cut",
            true,
            Signal::Strong,
        ),
        (
            "cut strong block accepted only when cut is true",
            "<role_guidelines role=\"impl\" bytes=\"100\">cut mid-body",
            true,
            Signal::Strong,
        ),
        (
            "unclosed strong block rejected when not cut",
            "<role_guidelines role=\"impl\" bytes=\"100\">unclosed",
            false,
            Signal::None,
        ),
        (
            "bare role_guidelines without required attrs is not strong",
            "<role_guidelines>just talking about guidelines</role_guidelines>",
            false,
            Signal::None,
        ),
        (
            "quoted bare role_guidelines is not strong",
            "> <role_guidelines role=\"implementer\" bytes=\"99\">quoted</role_guidelines>",
            false,
            Signal::None,
        ),
        (
            "t3_context without version is not strong",
            "<t3_context>plain</t3_context>hi",
            false,
            Signal::None,
        ),
        (
            "t3_code_instructions without user_request is not strong",
            "<t3_code_instructions>rules</t3_code_instructions>plain text",
            false,
            Signal::None,
        ),
        (
            "other external tag is weak",
            "<external_other_tool>x</external_other_tool>hi",
            false,
            Signal::Weak,
        ),
        (
            "unknown external_umcode_orchestration suffix is weak",
            "<external_umcode_orchestration_extra>x</external_umcode_orchestration_extra>hi",
            false,
            Signal::Weak,
        ),
        (
            "leading runtime_info is weak",
            "<system-reminder>a</system-reminder><runtime_info>info</runtime_info>hi",
            false,
            Signal::Weak,
        ),
        (
            "weak followed by strong upgrades to strong",
            "<external_other>x</external_other><t3_context version=\"2\">c</t3_context>hi",
            false,
            Signal::Strong,
        ),
        (
            "mid-sentence strong tag is ignored",
            "Please explain <external_umcode_orchestration>x</external_umcode_orchestration>",
            false,
            Signal::None,
        ),
    ];
    for (label, input, cut, expected) in cases {
        assert_eq!(managed_signal(input, cut), expected, "{label}");
    }
}

#[test]
fn thread_title_scrubs_before_clipping_and_handles_multibyte_cuts() {
    let prefix = "a ".repeat(58);
    let raw = format!("<system-reminder>x</system-reminder>{prefix}ghp_abcdefghijklmnop1234");
    let title = thread_title(&raw).unwrap();
    assert!(!title.contains("ghp_"), "{title}");
    assert!(title.len() <= MAX_TITLE_BYTES, "{}", title.len());

    let multi = format!(
        "<wake id=\"1\">{}ğüşöç🚀日本語</wake><system-reminder>end</system-reminder>",
        "é".repeat(70)
    );
    for bound in 0..=multi.len() {
        let _ = thread_title_bounded(&multi, bound);
    }
    let clipped = thread_title(&multi).unwrap();
    assert!(clipped.starts_with('é'));
    assert!(clipped.len() <= MAX_TITLE_BYTES);
    assert_eq!(
        thread_title("<system-reminder>only</system-reminder>"),
        None
    );
}

#[test]
fn hostile_unclosed_and_nested_inputs_stay_linear() {
    let unclosed = "<system-reminder>".repeat(20_000);
    assert_eq!(title_text(&unclosed), None);
    assert_eq!(managed_signal(&unclosed, false), Signal::None);

    let trailing_closes = format!("hello {}", "</system-reminder>".repeat(20_000));
    assert_eq!(title_text(&trailing_closes), Some(trailing_closes.as_str()));

    let deep_unwrap = format!(
        "{}hello{}",
        "<user_request>".repeat(200),
        "</user_request>".repeat(200)
    );
    assert_eq!(title_text(&deep_unwrap), None);
    assert_eq!(managed_signal(&deep_unwrap, false), Signal::None);
}

#[test]
fn a_block_that_mentions_its_own_tag_still_ends_at_its_close() {
    let raw = "<system-reminder>text in `<system-reminder>` blocks</system-reminder>\n\
               <system-reminder>more</system-reminder>\nFix the parser";
    assert_eq!(title_text(raw), Some("Fix the parser"));
    let managed = "<system-reminder>in `<system-reminder>` blocks</system-reminder>\n\
                   <external_umcode_orchestration>note</external_umcode_orchestration>\nGo";
    assert_eq!(managed_signal(managed, false), Signal::Strong);
    let trailing = "Fix it <system-reminder>in `<system-reminder>` blocks</system-reminder>";
    assert_eq!(title_text(trailing), Some("Fix it"));
    let quote_last = "<system-reminder>it said \"hi\"</system-reminder>Go";
    assert_eq!(title_text(quote_last), Some("Go"));
    let after_quote = "<system-reminder>\"example\"<system-reminder>inner</system-reminder>\
                       private tail</system-reminder>Fix";
    assert_eq!(title_text(after_quote), Some("Fix"));
    let between_quotes = "<system-reminder>\"example\"<system-reminder>\"inner\"</system-reminder>\
                          private tail</system-reminder>Fix";
    assert_eq!(title_text(between_quotes), Some("Fix"));
    let trailing = "Fix <system-reminder>private \"a\"<system-reminder>\"b\"</system-reminder>\
                    c</system-reminder>";
    assert_eq!(title_text(trailing), Some("Fix"));
    let in_code = "<system-reminder>\nIt consumes `prefix </system-reminder> suffix`.\n\
                   Private draft.\n</system-reminder>\nFix the build";
    assert_eq!(title_text(in_code), Some("Fix the build"));
    let in_longer_code = "<system-reminder>\nIt consumes `` `prefix` </system-reminder> suffix ``.\n\
                          Private draft.\n</system-reminder>\nFix the build";
    assert_eq!(title_text(in_longer_code), Some("Fix the build"));
    let at_the_end = "Fix it\n<system-reminder>\nPrivate.\n\
                      It reads `a <system-reminder> b` and \"c <system-reminder> d\".\n\
                      </system-reminder>";
    assert_eq!(title_text(at_the_end), Some("Fix it"));
    let only_close_is_quoted = "<t3_context version=\"1\"> what does `x </t3_context> y` do?";
    assert_eq!(managed_signal(only_close_is_quoted, false), Signal::None);
    assert_eq!(title_text(only_close_is_quoted), None);
    let lone_mark = "<system-reminder>a 5\" screen</system-reminder>\nBuy \"it\"";
    assert_eq!(title_text(lone_mark), Some("Buy \"it\""));
    let unfinished =
        "<t3_context version=\"1\">Explain <t3_context version=\"2\">example</t3_context>";
    assert_eq!(managed_signal(unfinished, false), Signal::None);
    assert_eq!(title_text(unfinished), None);
}

#[test]
fn an_empty_example_of_an_injected_tag_proves_nothing() {
    for example in [
        "<t3_context version=\"1\" /> Explain this syntax",
        "<t3_context version=\"1\"></t3_context> Explain this syntax",
        "<external_umcode_orchestration/> Explain this syntax",
        "<t3_code_instructions/><user_request>Explain</user_request>",
        "<t3_context version=>Example</t3_context>\nWhy is this rejected?",
        "<role_guidelines role=\"\" bytes=\"abc\">Example</role_guidelines>",
    ] {
        assert_eq!(managed_signal(example, false), Signal::None, "{example}");
    }
}

#[test]
fn unclosed_quotes_and_long_chains_stay_cheap() {
    let quotes = format!("<wake>{}", "<wake 'a ".repeat(100_000));
    assert_eq!(title_text(&quotes), None);
    let marks = format!("<wake>{}", "`<wake>` \"</wake>\" ".repeat(50_000));
    assert_eq!(title_text(&marks), None);
    let chain = "<wake></wake>".repeat(100_000);
    assert_eq!(title_text(&chain), None);
    assert_eq!(managed_signal(&chain, false), Signal::None);
}

#[test]
fn a_block_that_seems_to_end_too_early_hides_the_rest_too() {
    // A fence over several lines is not read as a quotation.
    let fenced = "<system-reminder>\n```\n</system-reminder>\n```\nPrivate draft.\n\
                  </system-reminder>\nFix the build";
    assert_eq!(title_text(fenced), Some("Fix the build"));
    let at_the_end = "Fix the build\n<system-reminder>\nPrivate draft.\n```\n<system-reminder>\n\
                      ```\n</system-reminder>";
    assert_eq!(title_text(at_the_end), Some("Fix the build"));
    let other_close = "<system-reminder>Context</system-reminder>\n<ide_selection>\n\
                       </system-reminder>\nPrivate draft.\n</ide_selection>\nFix the build";
    assert_eq!(title_text(other_close), Some("Fix the build"));
    let other_opening = "Fix the build\n<ide_selection>\nPrivate draft.\n<system-reminder>\n\
                         </ide_selection>\n<system-reminder>Context</system-reminder>";
    assert_eq!(title_text(other_opening), Some("Fix the build"));
    let two_blocks =
        "<system-reminder>a</system-reminder>\n<system-reminder>b</system-reminder>\nGo";
    assert_eq!(title_text(two_blocks), Some("Go"));
    let asked = "<system-reminder>a</system-reminder>\nWhat does `</system-reminder>` do?";
    assert_eq!(
        title_text(asked),
        Some("What does `</system-reminder>` do?")
    );
    let copied = "</ide_selection>\nPrivate draft.\n<ide_selection>";
    let selected = format!("<ide_selection>\n{copied}\n</ide_selection>\nFix the build");
    assert_eq!(title_text(&selected), Some("Fix the build"));
    let selected = format!("Fix the build\n<ide_selection>\n{copied}\n</ide_selection>");
    assert_eq!(title_text(&selected), Some("Fix the build"));
    for wrapper in ["user_request", "wake"] {
        let selected = format!(
            "<ide_selection>\n</ide_selection>\n<{wrapper}>Private draft.</{wrapper}>\n\
             </ide_selection>\nFix the build"
        );
        assert_eq!(title_text(&selected), Some("Fix the build"));
    }
    let wrapped = "<t3_code_instructions>x</t3_code_instructions><user_request>Why <ide_selection>?\
                   </user_request><system-reminder>y</system-reminder>";
    assert_eq!(title_text(wrapped), Some("Why <ide_selection>?"));
    let alone = format!("<ide_selection>\n{copied}\n</ide_selection>");
    assert_eq!(title_text(&alone), None);
    let alone = format!("<ide_selection>\n{copied}\n</ide_selection>\n</ide_selection>");
    assert_eq!(title_text(&alone), None);
    let in_wrapper = "<wake>\n<ide_selection>\n</ide_selection>\nPrivate draft.\n</wake>\n\
                      </ide_selection>\nFix the build\n</wake>";
    assert_eq!(title_text(in_wrapper), None);
    let on_both_sides = format!(
        "<ide_selection>\n{copied}\n</ide_selection>\nFix\n<system-reminder>x</system-reminder>"
    );
    assert_eq!(title_text(&on_both_sides), None);
    let own_tags = "Why is </system-reminder> before <system-reminder> here?";
    assert_eq!(title_text(own_tags), Some(own_tags));
}

/// Every selection of this very file is a hostile one: it is full of tags, quotations and escapes.
#[test]
fn no_selected_source_reaches_a_title() {
    let lines: Vec<&str> = include_str!("tests.rs").lines().collect();
    for size in [1, 3, 10, 40] {
        for selected in lines.windows(size) {
            let selected = selected.join("\n");
            for name in ["ide_selection", "system-reminder"] {
                let block = format!("<{name}>\n{selected}\n</{name}>");
                assert_eq!(title_text(&block), None, "{block}");
                let context = "<runtime_info>x</runtime_info>";
                for message in [
                    format!("{block}\nZz own words"),
                    format!("Zz own words\n{block}"),
                    format!("{context}\n{block}\nZz own words"),
                    format!("{block}\nZz own words\n{context}"),
                    format!("{context}\nZz own words\n{block}"),
                    format!("{block}\n<user_request>Zz own words</user_request>"),
                ] {
                    let title = title_text(&message);
                    assert!(
                        title.is_none_or(|title| title == "Zz own words"),
                        "{title:?} of {message}"
                    );
                }
            }
        }
    }
}

#[test]
fn many_blocks_before_a_long_line_stay_cheap() {
    let blocks = "<system-reminder label=\"x\">x</system-reminder>".repeat(240);
    let text = format!("{blocks}{}", "\"".repeat(512 * 1024 - blocks.len()));
    let (signal, log) = crate::import::t3::tests::logs::logged(|| managed_signal(&text, false));
    assert_eq!(signal, Signal::None);
    assert!(log.contains("reason=\"ownership_scan_limit\""), "{log}");
    // The limit on scanned text ends this; without it the marks would be the title.
    assert_eq!(title_text(&text), None);
}
