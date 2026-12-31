use akort_gpui::views::agent_chat::rich_text;
use akort_ui_kit::images::{decode, sanitize};

#[test]
fn svg_and_html_sanitizers_deny_scripts_handlers_and_mixed_case_tags() {
    for svg in [
        br#"<svg><script>alert(1)</script></svg>"#.as_slice(),
        br#"<svg><svg:script>alert(1)</svg:script></svg>"#.as_slice(),
        br#"<svg><ScRiPt>alert(1)</sCrIpT></svg>"#.as_slice(),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::ScriptElement)
        );
    }
    for (attr, svg) in [
        ("onload", br#"<svg><rect onload="x()" /></svg>"#.as_slice()),
        (
            "onerror",
            br#"<svg><image onerror="x()" /></svg>"#.as_slice(),
        ),
        (
            "onclick",
            br#"<svg><rect onclick="x()" /></svg>"#.as_slice(),
        ),
        (
            "onmouseover",
            br#"<svg><rect onmouseover="x()" /></svg>"#.as_slice(),
        ),
        (
            "onbegin",
            br#"<svg><rect onbegin="x()" /></svg>"#.as_slice(),
        ),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::EventHandlerAttribute(
                attr.to_owned()
            ))
        );
    }

    assert_eq!(
        sanitize::sanitize_html_inert(r#"<p>hi</p><script>alert(1)</script>"#),
        Err(sanitize::SanitizeViolation::ScriptElement)
    );
    assert_eq!(
        sanitize::sanitize_html_inert(r#"<p onclick="x()">hi</p>"#),
        Err(sanitize::SanitizeViolation::EventHandlerAttribute(
            "onclick".to_owned()
        ))
    );
    let inspected = sanitize::inspect_html_inert(
        r#"<p>Hello <b>world</b></p><script>x()</script><a href="https://x.test" onload="y()">go</a>"#,
    );
    assert!(inspected.plain_preview.contains("Hello world"));
    assert!(
        inspected
            .violations
            .contains(&sanitize::SanitizeViolation::ScriptElement)
    );
    assert!(
        inspected
            .violations
            .contains(&sanitize::SanitizeViolation::EventHandlerAttribute(
                "onload".to_owned()
            ))
    );
}

#[test]
fn svg_sanitizer_denies_dangerous_schemes_and_obfuscated_variants() {
    let cases: [(&[u8], sanitize::SanitizeViolation); 7] = [
        (
            br#"<svg><a href="javascript:alert(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("javascript:".to_owned()),
        ),
        (
            br#"<svg><a href="java&#x09;script:alert(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("javascript:".to_owned()),
        ),
        (
            br#"<svg><a href="&#106;avascript:alert(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("javascript:".to_owned()),
        ),
        (
            br#"<svg><a href="vbscript:msgbox(1)">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("vbscript:".to_owned()),
        ),
        (
            br#"<svg><a href="data:text/html,<b>x</b>">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("data:text/html".to_owned()),
        ),
        (
            br#"<svg><a href="data:image/svg+xml,<svg/>">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("data:image/svg+xml".to_owned()),
        ),
        (
            br#"<svg><a href="data:application/octet-stream;base64,AA==">x</a></svg>"#,
            sanitize::SanitizeViolation::DangerousUriScheme("data:application/".to_owned()),
        ),
    ];
    for (svg, expected) in cases {
        assert_eq!(sanitize::sanitize_svg(svg), Err(expected));
    }
}

#[test]
fn svg_sanitizer_denies_network_host_file_and_app_bridge_access() {
    let network_cases: [(&[u8], &str); 6] = [
        (
            br#"<svg><image href="http://evil.test/a.png" /></svg>"#,
            "http://",
        ),
        (
            br#"<svg><image href="https://evil.test/a.png" /></svg>"#,
            "https://",
        ),
        (br#"<svg><image href="//evil.test/a.png" /></svg>"#, "//"),
        (
            br#"<svg><a href="ws://evil.test/socket">x</a></svg>"#,
            "ws://",
        ),
        (
            br#"<svg><style>@import url(https://x.test/a.css);</style></svg>"#,
            "@import",
        ),
        (
            br#"<svg><style>rect { fill: url(https://x.test/p.svg); }</style></svg>"#,
            "https://",
        ),
    ];
    for (svg, token) in network_cases {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::NetworkAccessDenied(
                token.to_owned()
            ))
        );
    }

    for svg in [
        br#"<?xml-stylesheet href="a.css"?><svg />"#.as_slice(),
        br#"<!ENTITY xxe SYSTEM "http://evil.test/x"><svg />"#.as_slice(),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::ExternalEntityOrStylesheet)
        );
    }

    let host_file_cases: [(&[u8], &str); 3] = [
        (
            br#"<svg><image xlink:href="file:///etc/passwd" /></svg>"#,
            "file://",
        ),
        (
            br#"<svg><a href="filesystem:https://x.test/temporary">x</a></svg>"#,
            "filesystem:",
        ),
        (
            br#"<svg><image href="blob:https://x.test/1" /></svg>"#,
            "blob:",
        ),
    ];
    for (svg, token) in host_file_cases {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::HostFileAccessDenied(
                token.to_owned()
            ))
        );
    }

    let bridge_cases: [(&[u8], &str); 5] = [
        (br#"<svg><a href="akort://open">x</a></svg>"#, "akort://"),
        (br#"<svg><a href="app://open">x</a></svg>"#, "app://"),
        (br#"<svg><a href="ipc://open">x</a></svg>"#, "ipc://"),
        (
            br#"<svg><a href="window.akort.open()">x</a></svg>"#,
            "window.akort",
        ),
        (
            br#"<svg><a href="postMessage('x')">x</a></svg>"#,
            "postmessage(",
        ),
    ];
    for (svg, token) in bridge_cases {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::AppBridgeAccessDenied(
                token.to_owned()
            ))
        );
    }
}

#[test]
fn svg_sanitizer_denies_active_and_animation_elements() {
    for (tag, svg) in [
        (
            "foreignobject",
            br#"<svg><foreignObject><div>x</div></foreignObject></svg>"#.as_slice(),
        ),
        (
            "iframe",
            br#"<svg><iframe src="x"></iframe></svg>"#.as_slice(),
        ),
        (
            "object",
            br#"<svg><object data="x"></object></svg>"#.as_slice(),
        ),
        ("embed", br#"<svg><embed src="x" /></svg>"#.as_slice()),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::ActiveElementDenied(
                tag.to_owned()
            ))
        );
    }
    for (tag, svg) in [
        (
            "animate",
            br#"<svg><animate attributeName="x" /></svg>"#.as_slice(),
        ),
        (
            "animatetransform",
            br#"<svg><animateTransform attributeName="transform" /></svg>"#.as_slice(),
        ),
        (
            "set",
            br#"<svg><set attributeName="x" to="1" /></svg>"#.as_slice(),
        ),
    ] {
        assert_eq!(
            sanitize::sanitize_svg(svg),
            Err(sanitize::SanitizeViolation::AnimationElementDenied(
                tag.to_owned()
            ))
        );
    }
    assert_eq!(
        sanitize::sanitize_svg(
            br#"<svg><style>@keyframes spin { from { opacity: 0; } to { opacity: 1; } }</style></svg>"#
        ),
        Err(sanitize::SanitizeViolation::AnimationElementDenied(
            "@keyframes".to_owned()
        ))
    );
    assert_eq!(
        sanitize::sanitize_svg(
            br#"<svg><style>rect { animation: spin 1s infinite; }</style></svg>"#
        ),
        Err(sanitize::SanitizeViolation::AnimationElementDenied(
            "animation:".to_owned()
        ))
    );
}

#[test]
fn svg_external_use_and_image_denied_but_safe_fragment_use_allowed() {
    assert_eq!(
        sanitize::sanitize_svg(br#"<svg><use href="https://evil.test/sprite.svg#r" /></svg>"#),
        Err(sanitize::SanitizeViolation::NetworkAccessDenied(
            "https://".to_owned()
        ))
    );
    assert_eq!(
        sanitize::sanitize_svg(br#"<svg><image xlink:href="file:///etc/passwd" /></svg>"#),
        Err(sanitize::SanitizeViolation::HostFileAccessDenied(
            "file://".to_owned()
        ))
    );
    let safe = br##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64"><defs><rect id="r" width="10" height="10"/></defs><use href="#r"/></svg>"##;
    let sanitized = sanitize::sanitize_svg(safe).expect("safe fragment reference allowed");
    assert_eq!(sanitized.width, Some(64));
    assert_eq!(sanitized.height, Some(64));
    assert_eq!(sanitized.bytes, safe.to_vec());
}

type ViolationPredicate = fn(&sanitize::SanitizeViolation) -> bool;

#[test]
fn mermaid_sanitizer_denies_unsafe_directives_and_parser_accepts_valid_diagrams() {
    let denied: [(&str, ViolationPredicate); 6] = [
        ("graph TD\nA[\"<script>x</script>\"]", |v| {
            matches!(v, sanitize::SanitizeViolation::ScriptElement)
        }),
        ("graph TD\nclick A href \"javascript:alert(1)\"", |v| {
            matches!(v, sanitize::SanitizeViolation::DangerousUriScheme(_))
        }),
        ("graph TD\nclick A href \"https://x.test\"", |v| {
            matches!(v, sanitize::SanitizeViolation::NetworkAccessDenied(_))
        }),
        ("graph TD\nclick A href \"file:///etc/passwd\"", |v| {
            matches!(v, sanitize::SanitizeViolation::HostFileAccessDenied(_))
        }),
        ("graph TD\nclick A href \"akort://open\"", |v| {
            matches!(v, sanitize::SanitizeViolation::AppBridgeAccessDenied(_))
        }),
        ("graph TD\nA(onclick=go())", |v| {
            matches!(v, sanitize::SanitizeViolation::EventHandlerAttribute(_))
        }),
    ];
    for (source, predicate) in denied {
        let err = sanitize::sanitize_mermaid_source(source).expect_err("unsafe mermaid denied");
        assert!(predicate(&err), "unexpected violation: {err:?}");
    }

    let flow = rich_text::parse_inert_mermaid("graph TD\nA[Start] -->|go| B(End)").expect("flow");
    let rich_text::MermaidDiagram::Flowchart { edges, nodes, .. } = flow else {
        panic!("expected flowchart");
    };
    assert_eq!(nodes.len(), 2);
    assert_eq!(edges.len(), 1);
    assert_eq!(edges[0].label.as_deref(), Some("go"));

    let seq = rich_text::parse_inert_mermaid(
        "sequenceDiagram\nparticipant A as Alice\nparticipant B as Bob\nA->>B: hi",
    )
    .expect("sequence");
    let rich_text::MermaidDiagram::Sequence { messages, .. } = seq else {
        panic!("expected sequence");
    };
    assert_eq!(messages.len(), 1);

    let state =
        rich_text::parse_inert_mermaid("stateDiagram-v2\nIdle --> Busy : start").expect("state");
    let rich_text::MermaidDiagram::State { transitions } = state else {
        panic!("expected state");
    };
    assert_eq!(transitions.len(), 1);

    let raw = rich_text::parse_inert_mermaid("pie title Pets\n\"Dogs\" : 386").expect("raw inert");
    assert!(matches!(raw, rich_text::MermaidDiagram::RawInert { .. }));
}

#[test]
fn svg_physical_units_and_doctype_rules_are_enforced() {
    let huge_in =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="86in" height="10in"><rect/></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, huge_in),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));

    let huge_square_in =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="85in" height="85in"><rect/></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, huge_square_in),
        Err(decode::DecodeError::PixelCapExceeded { .. })
    ));

    let exact_in =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="85in" height="10in"><rect/></svg>"#;
    let exact_validated = decode::validate_image_bytes(decode::SupportedImageFormat::Svg, exact_in)
        .expect("85in x 10in is 8160x960 within caps");
    assert_eq!((exact_validated.width, exact_validated.height), (8160, 960));

    let huge_cm =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="300cm" height="10cm"><rect/></svg>"#;
    assert!(matches!(
        decode::validate_image_bytes(decode::SupportedImageFormat::Svg, huge_cm),
        Err(decode::DecodeError::DimensionCapExceeded { .. })
    ));

    let valid_4096 =
        br#"<svg xmlns="http://www.w3.org/2000/svg" width="4096" height="4096"><rect/></svg>"#;
    let validated = decode::validate_image_bytes(decode::SupportedImageFormat::Svg, valid_4096)
        .expect("4096x4096 SVG is within 32MP pixel cap");
    assert_eq!((validated.width, validated.height), (4096, 4096));

    let system_ui_and_w3c_doctype = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd">
<svg xmlns="http://www.w3.org/2000/svg" width="64" height="32">
  <text font-family="system-ui">Hello</text>
</svg>"#;
    let clean = sanitize::sanitize_svg(system_ui_and_w3c_doctype)
        .expect("standard W3C SVG 1.1 doctype + system-ui font should pass");
    assert_eq!((clean.width, clean.height), (Some(64), Some(32)));
    assert!(
        !std::str::from_utf8(&clean.bytes)
            .expect("utf8")
            .contains("<!DOCTYPE")
    );
}

#[test]
fn entity_normalization_is_linear_on_200k_ampersands() {
    let input = format!("{};", "&".repeat(200_000));
    let started = std::time::Instant::now();
    let normalized = sanitize::normalize_for_scheme_check(&input);
    let elapsed = started.elapsed();
    assert_eq!(normalized.len(), 200_001);
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "entity decode took {elapsed:?}, expected linear time"
    );
}

#[test]
fn mermaid_participant_declarations_do_not_leak_into_messages() {
    let src = "sequenceDiagram\nparticipant Alice\nparticipant Bob\nAlice->>Bob: Ping";
    let parsed = rich_text::parse_inert_mermaid(src).expect("valid sequence diagram");
    let rich_text::MermaidDiagram::Sequence {
        participants,
        messages,
    } = parsed
    else {
        panic!("expected sequence diagram");
    };
    assert_eq!(participants, vec!["Alice".to_owned(), "Bob".to_owned()]);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].from, "Alice");
    assert_eq!(messages[0].to, "Bob");
    assert_eq!(messages[0].label, "Ping");
}
