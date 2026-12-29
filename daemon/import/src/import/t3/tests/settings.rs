// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;

use serde_json::{Value, json};

use super::logs::logged;
use super::{T3_BASE, t3_db};
use crate::harness::session_store::test_support::TempDir;
use crate::import::snapshots::{
    MAX_RECORD_BYTES, MigrationMcpServer, MigrationMcpTransport, MigrationPlan, T3_DB, scan,
};
use crate::import::source::SourceKind;

mod strict;

const TOKEN: &str = "sk-canary-0f1e2d3c";
const PASSWORD: &str = "hunter2";
const UUID: &str = "3f2b8c1d-9a4e-4f6b-8c2d-1e5f7a9b3c4d";

struct Read {
    plan: MigrationPlan,
    log: String,
}

impl Read {
    fn server(&self, path: &str) -> Option<&MigrationMcpServer> {
        self.plan.mcp_servers.iter().find(|s| s.source_path == path)
    }

    fn paths(&self) -> Vec<&str> {
        self.plan
            .mcp_servers
            .iter()
            .map(|s| s.source_path.as_str())
            .collect()
    }

    fn markers(&self) -> Vec<&str> {
        self.plan.markers.iter().map(|m| m.title.as_str()).collect()
    }

    #[track_caller]
    fn hides(&self, canary: &str) {
        let plan = format!("{:?}", self.plan);
        assert!(!plan.contains(canary), "{canary} in the plan: {plan}");
        let log = &self.log;
        assert!(!log.contains(canary), "{canary} in the log: {log}");
    }
}

/// Scans a snapshot with a UUID project, a short-id project and the given config files.
fn read_files(files: &[(&str, &[u8])]) -> Read {
    let state = TempDir::new("snap-settings-state");
    let source = TempDir::new("snap-settings-src");
    let root = fs::canonicalize(&source.0).unwrap();
    t3_db(
        &root.join(T3_DB),
        &format!(
            "{T3_BASE}
             INSERT INTO projection_threads VALUES ('t1');
             INSERT INTO projection_thread_messages VALUES ('m1', 't1', 'user', 'hi', '1');
             CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT);
             INSERT INTO projection_projects VALUES
               ('{UUID}', 'Acme Web'), ('p1', 'Beta'), ('p2', 'Beta'),
               ('mixed', 'zQ4xR7wLp2Kd9'), ('zQ4xR7wLp2Kd9', 'Gamma');"
        ),
    );
    for (name, bytes) in files {
        fs::write(root.join(name), bytes).unwrap();
    }
    let (scanned, log) = logged(|| scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0));
    let plan = scanned.unwrap().migration.expect("plan");
    Read { plan, log }
}

fn read_text(settings: &str) -> Read {
    read_files(&[("settings.json", settings.as_bytes())])
}

fn read(settings: &Value) -> Read {
    read_text(&settings.to_string())
}

fn stdio(command: &str, args: &[&str]) -> Value {
    json!({"transport": {"type": "stdio", "command": command, "args": args}})
}

/// The server `bad` is refused as a whole while its neighbour is imported.
#[track_caller]
fn refuses(server: &str, canaries: &[&str]) {
    let read = read_text(&format!(
        r#"{{"mcpServers": {{"bad": {server}, "good": {{"command": "mcp-server"}}}}}}"#
    ));
    assert_eq!(read.paths(), ["mcp:good"], "{server}");
    assert_eq!(read.markers(), ["1 MCP server needs manual setup"]);
    assert!(read.log.contains("umcode_mcp_manual"));
    for canary in canaries {
        read.hides(canary);
    }
}

#[test]
fn ordinary_servers_are_imported_unchanged() {
    let servers = [
        ("npx", vec!["-y", "@scope/server"]),
        ("uvx", vec!["mcp-server-x"]),
        ("node", vec!["./server.js"]),
        ("docker", vec!["run", "-i", "--rm", "org/image"]),
        (
            "npx",
            vec!["-y", "@scope/server-filesystem", "/home/me/Documents"],
        ),
    ];
    let mut map = serde_json::Map::new();
    for (n, (command, args)) in servers.iter().enumerate() {
        map.insert(format!("s{n}"), stdio(command, args));
    }
    map.insert(
        "web".into(),
        json!({"enabled": false, "transport": {"type": "http", "url": "http://localhost:3000/mcp"}}),
    );
    map.insert(
        "flat".into(),
        json!({"serverUrl": "https://mcp.example.com/sse"}),
    );
    let read = read(&json!({"mcpServers": map}));
    assert!(read.markers().is_empty());
    for (n, (command, args)) in servers.iter().enumerate() {
        let server = read.server(&format!("mcp:s{n}")).expect("imported");
        let expected = MigrationMcpTransport::Stdio {
            command: (*command).to_owned(),
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            cwd: None,
            safe_env: Default::default(),
        };
        assert_eq!(server.transport, expected);
        assert!(server.enabled_in_source);
    }
    let web = read.server("mcp:web").unwrap();
    assert!(!web.enabled_in_source);
    assert_eq!(web.detail, "http · http://localhost:3000/mcp");
    assert!(read.server("mcp:flat").is_some());
}

#[test]
fn a_canary_in_any_stored_value_refuses_the_whole_server() {
    let arg = |args: &[&str]| stdio("npx", args).to_string();
    let url = |url: &str| json!({"transport": {"type": "http", "url": url}}).to_string();
    for server in [
        stdio(TOKEN, &[]).to_string(),
        stdio(&format!("/opt/{TOKEN}"), &[]).to_string(),
        arg(&[TOKEN]),
        arg(&["-y", "pkg", TOKEN]),
        arg(&["-y", "pkg", &format!("acme/{TOKEN}")]),
        arg(&["-y", "pkg", "--name", TOKEN]),
        arg(&["-y", "pkg", &format!("--dir=a/{TOKEN}")]),
        arg(&["-y", "pkg", "--api-key", TOKEN]),
        arg(&["-y", "pkg", &format!("--{TOKEN}")]),
        url(&format!("https://mcp.example.com/{TOKEN}")),
        url(&format!("https://mcp.example.com/mcp?key={TOKEN}")),
        url(&format!("https://mcp.example.com/mcp#{TOKEN}")),
        url(&format!("https://u:{TOKEN}@mcp.example.com/mcp")),
        url(&format!("https://{TOKEN}@mcp.example.com/mcp")),
        url(&format!("https://{TOKEN}.example.com/mcp")),
        json!({"command": "npx", "cwd": format!("/srv/{TOKEN}")}).to_string(),
    ] {
        refuses(&server, &[TOKEN, "canary"]);
    }
    for args in [
        &["-y", "pkg", PASSWORD][..],
        &["-y", "pkg", "--name", PASSWORD],
        &["-y", "pkg", "--name=hunter2"],
        &["-y", "pkg", "-phunter2"],
        &["-y", "pkg@hunter2"],
        &["--other", PASSWORD, "pkg"],
    ] {
        refuses(&arg(args), &[PASSWORD]);
    }
    refuses(&stdio("mcp-server", &[PASSWORD]).to_string(), &[PASSWORD]);
    refuses(&url("https://mcp.example.com/hunter2"), &[PASSWORD]);
}

#[test]
fn encoded_repeated_and_wrongly_typed_values_refuse_the_whole_server() {
    for server in [
        r#"{"command": "npx", "args": ["\u0073k-canary-0f1e2d3c"]}"#,
        r#"{"command": "npx", "args": ["-y", "pkg", "a/%73k-canary"]}"#,
        r#"{"command": "npx", "args": ["-y", "pkg", "/a\\x73k-canary"]}"#,
        r#"{"url": "https://mcp.example.com/%73k-canary"}"#,
        r#"{"command": "mcp-server", "command": "sk-canary-0f1e2d3c"}"#,
        r#"{"command": "mcp-server", "\u0063ommand": "sk-canary-0f1e2d3c"}"#,
        r#"{"command": "mcp-server", "args": [["sk-canary-0f1e2d3c"]]}"#,
        r#"{"command": "mcp-server", "args": "sk-canary-0f1e2d3c"}"#,
        r#"{"command": "mcp-server", "args": {"canary": 1}}"#,
        r#"{"command": {"canary": 1}}"#,
        r#"{"command": "mcp-server", "enabled": "canary"}"#,
        r#"{"command": "mcp-server", "url": "https://canary.example.com"}"#,
        r#"{"url": "https://a.example.com", "serverUrl": "https://canary.example.com"}"#,
        r#"{"type": "canary", "command": "mcp-server"}"#,
        r#"{"command": "mcp-server", "transport": {"command": "canary"}}"#,
        r#"{"transport": {"transport": {"command": "canary"}}}"#,
        r#"{"command": "mcp-server", "headers": {"canary": "canary"}}"#,
        r#"{"command": "mcp-server", "env": {"HOME": "/canary", "HOME": "/b"}}"#,
        r#"{"command": "mcp-server", "env": {"HOME": {"canary": 1}}}"#,
        r#"{"command": "mcp-server", "env": "canary"}"#,
        r#"{"command": "mcp-server", "env": [{"name": "HOME", "value": "/canary", "sensitive": "yes"}]}"#,
        r#"{"command": "mcp-server", "env": [{"name": "HOME", "value": "/canary", "sensitive": true, "sensitive": false}]}"#,
        r#"["canary"]"#,
        r#""canary""#,
        r#"{"canary": true}"#,
    ] {
        refuses(server, &["canary"]);
    }
}

#[test]
fn names_are_checked_and_a_repeated_name_refuses_every_entry() {
    let good = r#"{"command": "mcp-server"}"#;
    for name in [
        TOKEN,
        "acme-sk-canary-0f1e2d3c",
        "acme/canary",
        "canary name",
        "canary=x",
        "https://canary",
        "zQ4xR7canary9Lp2",
        "%63anary",
        "",
    ] {
        let read = read_text(&format!(
            r#"{{"mcpServers": {{{}: {good}, "good": {good}}}}}"#,
            Value::from(name)
        ));
        assert_eq!(read.paths(), ["mcp:good"], "{name:?}");
        assert_eq!(read.markers(), ["1 MCP server needs manual setup"]);
        read.hides("canary");
    }
    let read = read_text(&format!(
        r#"{{"mcpServers": {{"twice": {good}, "good": {good}, "\u0074wice": {{"command": "canary"}}}},
             "servers": {{"other": {good}}}, "mcp": {{"servers": {{"nested": {good}}}}},
             "mcp.servers": {{"dotted": {good}}}, "servers": {{"other2": {good}}}}}"#
    ));
    assert_eq!(read.paths(), ["mcp:good", "mcp:dotted", "mcp:nested"]);
    assert_eq!(read.markers(), ["4 MCP servers need manual setup"]);
    read.hides("canary");
}

#[test]
fn variables_and_headers_are_left_out_and_only_counted() {
    let read = read(&json!({"mcpServers": {
        "list": {"transport": {"type": "stdio", "command": "mcp-server", "env": [
            {"name": "NODE_ENV", "value": "production", "sensitive": false},
            {"name": "HOME", "value": "/canary", "sensitive": true},
            {"name": "LANG", "value": "", "valueRedacted": true},
            {"name": "TZ", "value": "Etc/UTC", "storedAs": {"server": "canary", "variable": "x"}},
            {"name": "LC_CANARY", "value": "C"},
            {"name": "CANARY_TOKEN", "value": TOKEN},
            {"name": "PATH", "value": format!("/bin:{TOKEN}")},
        ]}},
        "map": {"command": "mcp-server", "env": {"RUST_LOG": "info", "LC_ALL": PASSWORD}},
        "web": {"transport": {"type": "http", "url": "https://mcp.example.com/mcp",
            "headers": [{"name": "X-Canary", "value": TOKEN}],
            "oauth": {"clientId": "canary", "clientSecret": {"value": TOKEN}}}},
    }}));
    assert!(read.markers().is_empty());
    let env = |path: &str| match &read.server(path).unwrap().transport {
        MigrationMcpTransport::Stdio { safe_env, .. } => format!("{safe_env:?}"),
        MigrationMcpTransport::Http { .. } => panic!("{path} is stdio"),
    };
    assert_eq!(env("mcp:list"), r#"{"NODE_ENV": "production"}"#);
    assert_eq!(env("mcp:map"), r#"{"RUST_LOG": "info"}"#);
    let detail = |path: &str| read.server(path).unwrap().detail.as_str();
    assert_eq!(
        detail("mcp:list"),
        "6 variables not imported · stdio · mcp-server"
    );
    assert_eq!(
        detail("mcp:map"),
        "1 variable not imported · stdio · mcp-server"
    );
    assert_eq!(
        detail("mcp:web"),
        "headers not imported · sign-in not imported · http · https://mcp.example.com/mcp"
    );
    for canary in [TOKEN, PASSWORD, "canary", "CANARY", "Canary"] {
        read.hides(canary);
    }
}

fn overrides(global: &Value, projects: &Value) -> Value {
    json!({"mcpServers": global, "projectSettingsOverrides": projects})
}

#[test]
fn a_project_override_becomes_its_own_server_with_a_stable_path() {
    let settings = overrides(
        &json!({"docs": stdio("mcp-docs", &[]), "same": stdio("mcp-same", &[])}),
        &json!({
            UUID: {"defaultModel": "canary", "mcpServers": {
                "docs": {"enabled": false, "transport": {"type": "stdio", "command": "mcp-docs2"}},
                "same": stdio("mcp-same", &[]),
                "toggled": {"enabled": false},
            }},
            "p1": {"mcpServers": {"extra": stdio("mcp-extra", &[])}},
            "gone": {"mcpServers": {"canary": stdio("canary", &[]), "toggled": {"enabled": true}}},
        }),
    );
    let first = read(&settings);
    let paths = first.paths();
    assert_eq!(paths.len(), 4, "{paths:?}");
    assert_eq!(paths[..2], ["mcp:docs", "mcp:same"]);
    let own = &first.plan.mcp_servers[2];
    assert_eq!(own.server_key, "docs-acme-web");
    assert!(!own.enabled_in_source);
    let digest = own
        .source_path
        .strip_prefix("mcp:project-")
        .and_then(|rest| rest.strip_suffix("/docs"))
        .expect("digest path");
    assert!(digest.len() == 10 && digest.bytes().all(|b| b.is_ascii_lowercase()));
    let extra = first.server("mcp:p1/extra").unwrap();
    assert_eq!(extra.server_key, "extra-beta");
    assert_eq!(first.markers(), ["1 MCP server needs manual setup"]);
    first.hides("canary");
    let servers = format!("{:?}", first.plan.mcp_servers);
    assert!(!servers.contains(UUID) && !first.log.contains(UUID));

    let second = read(&settings);
    assert_eq!(second.paths(), paths, "a second scan finds the same paths");
}

#[test]
fn derived_names_that_could_hold_a_secret_or_collide_need_manual_setup() {
    let server = || json!({"mcpServers": {"x": stdio("mcp-x", &[])}});
    for id in [
        "mixed",
        "zQ4xR7wLp2Kd9",
        &UUID.to_uppercase(),
        "3f2b8c1d-9a4e-4f6b-8c2d-1e5f7a9b3c4e",
        TOKEN,
    ] {
        let read = read(&overrides(&json!({}), &json!({id: server()})));
        assert!(read.paths().is_empty(), "{id}");
        assert_eq!(read.markers(), ["1 MCP server needs manual setup"], "{id}");
        assert!(!read.log.contains(id));
        let markers = format!("{:?}", read.plan.markers);
        assert!(!markers.contains(id));
        read.hides(TOKEN);
    }
    // Two projects of one title, and a global server that already has the derived name.
    let both = read(&overrides(
        &json!({}),
        &json!({"p1": server(), "p2": server()}),
    ));
    assert!(both.paths().is_empty());
    assert_eq!(both.markers(), ["2 MCP servers need manual setup"]);
    let taken = read(&overrides(
        &json!({"x-beta": stdio("mcp-y", &[])}),
        &json!({"p1": server()}),
    ));
    assert!(taken.paths().is_empty());
    assert_eq!(taken.markers(), ["2 MCP servers need manual setup"]);
}

#[test]
fn a_refused_transport_repeated_by_an_override_counts_once() {
    let refused = stdio("npx", &["-y", "pkg", PASSWORD]);
    let read = read(&overrides(
        &json!({"x": refused}),
        &json!({"p1": {"mcpServers": {"x": refused}}}),
    ));
    assert_eq!(read.markers(), ["1 MCP server needs manual setup"]);
    read.hides(PASSWORD);
}

#[test]
fn sibling_secrets_are_never_read() {
    let read = read(&json!({
        "providerInstances": {"canary": {"environment": [{"name": "A", "value": TOKEN}],
            "config": {"apiKey": TOKEN, "serverPassword": TOKEN}}},
        "sourceControlHosts": {"github": {"tokens": {"a": TOKEN}, "token": TOKEN}},
        "usageLimitSources": {"a": {"managementKey": TOKEN}},
        "textGenerators": {"a": {"apiKey": TOKEN}},
        "cloudSpeechCredentials": {"openai": TOKEN, "xai": TOKEN, "openrouter": TOKEN},
        "easDeviceHosts": [{"accessToken": TOKEN}],
        "simlockDeviceHosts": [{"agentToken": TOKEN}],
        "projectSettingsOverrides": {"p1": {"providerInstances": {"a": TOKEN}}},
        "defaultModel": "claude-opus-4-6",
        "mcpServers": {"good": {"command": "mcp-server", "apiKey": TOKEN}},
    }));
    assert_eq!(read.paths(), ["mcp:good"]);
    assert!(read.markers().is_empty());
    read.hides(TOKEN);
    read.hides("canary");
}

#[test]
fn preferences_are_read_in_both_shapes_next_to_a_broken_server() {
    for options in [
        json!([{"id": "fastMode", "value": true}, {"id": "effort", "value": "low"},
               {"id": "reasoningEffort", "value": "high"}]),
        json!({"reasoningEffort": "high", "effort": "low", "fastMode": true}),
    ] {
        let settings = json!({
            "defaultModelSelection": {"instanceId": "anthropic-main", "provider": "x",
                "model": "claude-opus-4-6", "options": options},
            "defaultProvider": "y", "defaultModel": "z", "defaultEffort": "max",
            "mcpServers": {"bad": 7},
        });
        // Comments and trailing commas, as Umcode itself accepts them.
        let text = settings.to_string();
        let text = format!("// note\n{},/* end */}}", &text[..text.len() - 1]);
        let read = read_text(&text);
        let prefs = read.plan.preferences.clone().expect("preferences");
        assert_eq!(prefs.default_provider.as_deref(), Some("anthropic-main"));
        assert_eq!(prefs.default_model.as_deref(), Some("claude-opus-4-6"));
        assert_eq!(prefs.default_effort.as_deref(), Some("high"));
        assert_eq!(read.markers(), ["1 MCP server needs manual setup"]);
    }
}

#[test]
fn a_refused_preference_is_dropped_and_only_its_field_is_logged() {
    let read = read_text(
        r#"{"defaultModelSelection": {"instanceId": "sk-canary-0f1e2d3c", "model": "claude-opus-4-6",
              "options": [{"id": "effort", "value": "canary"}]}, "defaultProvider": "claude"}"#,
    );
    let prefs = read.plan.preferences.clone().expect("preferences");
    assert_eq!(prefs.default_model.as_deref(), Some("claude-opus-4-6"));
    assert_eq!((prefs.default_provider, prefs.default_effort), (None, None));
    assert_eq!(read.log.matches("umcode_preference_dropped").count(), 2);
    read.hides("canary");

    let read = read_text(
        r#"{"defaultModel": "a", "defaultModel": "canary", "defaultEffort": {"canary": 1},
            "defaultModelSelection": ["canary"], "defaultProvider": "claude"}"#,
    );
    let prefs = read.plan.preferences.clone().expect("preferences");
    assert_eq!(prefs.default_provider.as_deref(), Some("claude"));
    assert_eq!((prefs.default_model, prefs.default_effort), (None, None));
    read.hides("canary");
}

#[test]
fn an_unreadable_file_gives_one_marker_and_the_other_file_is_still_read() {
    let mcp: (&str, &[u8]) = (
        "mcp.json",
        br#"{"servers": {"web": {"url": "https://a.example/mcp"}}}"#,
    );
    let too_large = vec![b' '; MAX_RECORD_BYTES + 1];
    for (settings, reason) in [
        (&b"{\"canary\": sk-canary-0f1e2d3c}"[..], "line=1"),
        (b"\"canary\"", "line=1"),
        (b"{\"canary\": \"\xff\"}", "not_utf8"),
        (b"{\"mcpServers\": \"canary\"}", "unexpected_shape"),
        (&too_large, "too_large"),
    ] {
        let read = read_files(&[("settings.json", settings), mcp]);
        assert_eq!(read.markers(), ["Umcode settings could not be read"]);
        assert_eq!(read.paths(), ["mcp:web"]);
        assert!(read.log.contains("umcode_settings_unreadable"));
        assert!(read.log.contains(reason), "{reason}: {}", read.log);
        read.hides("canary");
    }
}

#[test]
fn a_rejected_scan_says_nothing_about_the_settings() {
    let state = TempDir::new("snap-settings-reject-state");
    let source = TempDir::new("snap-settings-reject-src");
    let root = fs::canonicalize(&source.0).unwrap();
    fs::write(root.join(T3_DB), "not a database").unwrap();
    let settings = json!({"mcpServers": {TOKEN: {"command": TOKEN}}}).to_string();
    fs::write(root.join("settings.json"), settings).unwrap();
    let (scanned, log) = logged(|| scan(SourceKind::T3Code, root.to_str().unwrap(), &state.0));
    let rejection = format!("{:?}", scanned.err().expect("rejected"));
    assert!(!rejection.contains(TOKEN) && !log.contains(TOKEN));
}
