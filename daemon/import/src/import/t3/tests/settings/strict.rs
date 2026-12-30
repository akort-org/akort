// SPDX-License-Identifier: AGPL-3.0-only
//! Inputs that once passed a check or were decoded although they could hold a credential.

use serde_json::{Value, json};

use super::{Read, overrides, read, read_text, refuses, stdio};
use crate::import::snapshots::MigrationMcpTransport;

fn kept_variables(read: &Read) -> String {
    match &read.server("mcp:s").expect("imported").transport {
        MigrationMcpTransport::Stdio { safe_env, .. } => format!("{safe_env:?}"),
        MigrationMcpTransport::Http { .. } => panic!("stdio"),
    }
}

/// A lone surrogate is valid for a skipped string and an error for a decoded one.
#[test]
fn secret_and_unlisted_variables_are_never_decoded() {
    for env in [
        r#"[{"name": "HOME", "value": "\ud800", "sensitive": true}]"#,
        r#"[{"name": "HOME", "value": "\ud800", "valueRedacted": true}]"#,
        r#"[{"name": "HOME", "value": "\ud800", "storedAs": {}}]"#,
        r#"[{"name": "GITHUB_TOKEN", "value": "\ud800"}]"#,
        r#"{"OPENAI_API_KEY": "\ud800"}"#,
    ] {
        let read = read_text(&format!(
            r#"{{"mcpServers": {{"s": {{"command": "mcp-server", "env": {env}}}}}}}"#
        ));
        assert_eq!(read.paths(), ["mcp:s"], "{env}");
        let detail = &read.server("mcp:s").unwrap().detail;
        assert!(detail.starts_with("1 variable not imported"), "{detail}");
    }
    for env in [r#"{"OPENAI_API_KEY": 1}"#, r#"[{"name": "A", "value": 1}]"#] {
        refuses(
            &format!(r#"{{"command": "mcp-server", "env": {env}}}"#),
            &[],
        );
    }
}

#[test]
fn listed_variables_with_a_loose_value_are_left_out() {
    for (name, value) in [
        ("HOME", "/sk\u{200b}-live-canary"),
        ("HOME", "/home/me:/canary"),
        ("PATH", "/bin:/my canary"),
        ("PATH", "/bin:/ca=nary"),
        ("RUST_LOG", "canary2=info"),
        ("RUST_LOG", "sk\u{200b}-live-canary=info"),
        ("RUST_LOG", "user:canary=info"),
        ("RUST_LOG", "=info"),
        ("TZ", "canarysecret"),
        ("TZ", "canary/secret"),
        ("TZ", "Etc/canary"),
        ("LANG", "C_canary"),
    ] {
        let read = read(&json!({"mcpServers":
            {"s": {"command": "mcp-server", "env": {name: value}}}}));
        assert_eq!(kept_variables(&read), "{}", "{name}={value}");
        read.hides("canary");
    }
}

#[test]
fn an_invisible_character_never_splits_a_token() {
    let hidden = "sk\u{200b}-live-canary";
    for server in [
        json!({"command": hidden}),
        stdio("mcp-server", &[&format!("a/{hidden}")]),
        stdio("npx", &[hidden]),
        json!({"url": format!("https://mcp.example.com/{hidden}")}),
    ] {
        refuses(&server.to_string(), &["canary"]);
    }
    let read = read(&json!({"mcpServers": {hidden: {"command": "mcp-server"}}}));
    assert!(read.paths().is_empty());
    read.hides("canary");
}

#[test]
fn numbers_behind_letters_in_a_url_refuse_the_server() {
    for path in [
        "s/a1234567890",
        "s/v1234567890",
        "s/AB123456789",
        "s/a1234",
        "s/v1hunter",
        "s/12345-67890",
        "12345/67890",
        "s/a12-b34-c56-d78-e90",
    ] {
        let url = format!("https://mcp.example.com/{path}");
        refuses(&json!({"url": url}).to_string(), &[path]);
    }
    refuses(r#"{"url": "https://a1234567890.example.com/mcp"}"#, &[]);
    for path in ["v1", "v10/mcp", "api2/mcp", "v1beta1", "2025-06-18/mcp"] {
        let url = format!("https://mcp.example.com/{path}");
        let read = read(&json!({"mcpServers": {"s": {"url": url}}}));
        assert_eq!(read.paths(), ["mcp:s"], "{path}");
    }
}

#[test]
fn nothing_after_a_double_dash_is_a_runner_option() {
    for (command, args) in [
        ("npx", &["-y", "--", "--yes", "hunter2"][..]),
        ("npx", &["-y", "--", "-p", "hunter2", "pkg"]),
        ("python3", &["--", "-m", "hunter2"]),
        ("npx", &["--", "pkg", "hunter2"]),
        ("npx", &["--", "--", "hunter2"]),
    ] {
        refuses(&stdio(command, args).to_string(), &["hunter2"]);
    }
    let args = ["exec", "--", "@scope/server", "--port", "3000"];
    let read = read(&json!({"mcpServers": {"s": stdio("npm", &args)}}));
    assert_eq!(read.paths(), ["mcp:s"]);
}

#[test]
fn a_repeated_key_counts_even_when_one_value_is_null() {
    let good = r#"{"good": {"command": "mcp-server"}}"#;
    for settings in [
        format!(r#"{{"mcpServers": {good}, "mcpServers": null}}"#),
        format!(r#"{{"servers": null, "servers": {good}}}"#),
        format!(r#"{{"mcp.servers": {good}, "mcp.servers": null}}"#),
        format!(r#"{{"mcp": {{"servers": {good}}}, "mcp": null}}"#),
        format!(r#"{{"mcp": {{"servers": {good}, "servers": null}}}}"#),
        format!(
            r#"{{"projectSettingsOverrides": {{"p1": {{"mcpServers": {good}}}}},
                "projectSettingsOverrides": null}}"#
        ),
        format!(
            r#"{{"projectSettingsOverrides": {{"p1": {{"mcpServers": {good}}}, "p1": null}}}}"#
        ),
        format!(
            r#"{{"projectSettingsOverrides":
                {{"p1": {{"mcpServers": {good}, "mcpServers": null}}}}}}"#
        ),
        r#"{"mcpServers": {"good": {"command": "mcp-server"}, "good": null, "good": null}}"#.into(),
    ] {
        let read = read_text(&settings);
        assert!(read.paths().is_empty(), "{settings}");
        assert_eq!(read.markers().len(), 1, "{settings}");
    }
    refuses(r#"{"command": "mcp-server", "command": null}"#, &[]);
    refuses(
        r#"{"command": "mcp-server", "headers": null, "headers": null}"#,
        &[],
    );
}

#[test]
fn runner_options_with_a_sensitive_looking_name_are_known() {
    let read = read(&json!({"mcpServers": {
        "dn": stdio("deno", &["run", "--allow-env", "npm:@acme/mcp"]),
        "py": stdio("python3", &["-E", "server.py"]),
    }}));
    assert_eq!(read.paths(), ["mcp:dn", "mcp:py"]);
    for args in [
        &["run", "--allow-env=HUNTER", "npm:@acme/mcp"][..],
        &["run", "npm:@acme/mcp", "--allow-env"],
    ] {
        refuses(&stdio("deno", args).to_string(), &["HUNTER"]);
    }
}

#[test]
fn an_override_that_differs_outside_its_transport_is_not_dropped() {
    let transport = json!({"type": "stdio", "command": "mcp-server"});
    let plain = json!({"transport": transport});
    let project = |def: &Value| json!({"p1": {"mcpServers": {"s": def}}});
    for refused in [
        json!({"transport": transport, "cwd": "/work"}),
        json!({"transport": transport, "headers": {}}),
        json!({"transport": transport, "enabled": true, "disabled": true}),
    ] {
        let below = read(&overrides(&json!({"s": plain}), &project(&refused)));
        assert_eq!(below.paths(), ["mcp:s"], "{refused}");
        assert_eq!(below.markers(), ["1 MCP server needs manual setup"]);
        let above = read(&overrides(&json!({"s": refused}), &project(&plain)));
        assert_eq!(above.paths(), ["mcp:p1/s"], "{refused}");
        assert_eq!(above.markers(), ["1 MCP server needs manual setup"]);
    }
}

#[test]
fn a_repeated_model_option_is_dropped_even_when_one_value_is_null() {
    for options in [
        r#"[{"id": "reasoningEffort", "value": "high"}, {"id": "reasoningEffort", "value": null}]"#,
        r#"[{"id": "reasoningEffort", "value": "high"}, {"id": "reasoningEffort"}]"#,
        r#"[{"id": "reasoning\u0045ffort", "value": "low"}, {"id": "reasoningEffort", "value": "high"}]"#,
        r#"{"reasoningEffort": "high", "reasoningEffort": null}"#,
    ] {
        let read = read_text(&format!(
            r#"{{"defaultModel": "m", "defaultModelSelection": {{"options": {options}}}}}"#
        ));
        let prefs = read.plan.preferences.as_ref().expect("the model");
        assert_eq!(prefs.default_effort, None, "{options}");
        assert_eq!(read.log.matches("umcode_preference_dropped").count(), 1);
    }
}

#[test]
fn a_lone_comma_and_an_open_comment_make_the_file_unreadable() {
    for settings in [
        r#"{"mcpServers": { , }}"#,
        r#"{"servers": [,]}"#,
        r#"{"mcpServers": {"good": {"command": "mcp-server",,}}}"#,
        r#"{"mcpServers": {"good": {"command": "mcp-server"}}} /* open"#,
        r#"{"mcpServers": {"good": {"command": "mcp-server"}}} /*/"#,
    ] {
        let read = read_text(settings);
        assert!(read.paths().is_empty(), "{settings}");
        assert_eq!(read.markers(), ["Umcode settings could not be read"]);
        assert!(read.log.contains("line=1"), "{settings}: {}", read.log);
    }
}
