use std::sync::Arc;

use akort_proto::v1;
use akort_proto::v1::CapabilitySupport::{Supported, Unavailable};
use serde_json::Value;

use crate::adapters::claude::test_support::{
    CLAUDE_COMPETING_ORCHESTRATION_TOOLS, CLAUDE_WRITE_TOOLS,
};
use crate::adapters::claude::{claude_disallowed_tools, claude_disallowed_tools_arg};
use crate::adapters::codex::codex_disabled_features;
use crate::adapters::local_v1::StaticEndpoints;
use crate::adapters::opencode::opencode_rules;
use crate::adapters::opencode::test_support::{OPENCODE_TOOLS, OPENCODE_WRITE_TOOLS};
use crate::authz::CanonicalRole;
use crate::daemon::AkortDaemon;
use crate::mcp::advisories::AdvisoryTracker;
use crate::observers::AdvisoryBridge;
use crate::pool::*;
use crate::process::ProcfsHost;
use crate::provider_wiring::production;
use crate::providers::core::provider::{ProviderSettings, RuntimeWiring};
use crate::providers::core::registry::ProviderRegistry;
use crate::providers::types::descriptor::CAPABILITY_KEYS;
use crate::state::AccountEndpoint;
use crate::usage::UsageSample;

fn registry() -> Arc<ProviderRegistry> {
    production(&ProviderSettings::default()).unwrap()
}

fn adapters() -> RuntimeTable {
    let endpoint = AccountEndpoint {
        url: "http://127.0.0.1:9".into(),
        secret: None,
    };
    registry().runtimes(&RuntimeWiring {
        host: Arc::new(ProcfsHost),
        observer: None,
        endpoints: Some(Arc::new(StaticEndpoints(
            [("a".to_owned(), endpoint)].into(),
        ))),
        permissions: Arc::new(akort_providers::permission::FakeBroker),
    })
}

fn key(account: &str) -> SessionKey {
    SessionKey {
        agent_id: "agent-1".into(),
        harness_key: "h".into(),
        provider_key: "anthropic".into(),
        account_key: account.into(),
    }
}

fn bare_binding() -> SessionBinding {
    SessionBinding::fresh(Prepared::default())
}

#[test]
fn adapters_match_runtime_class_table() {
    let expected = [
        (
            "claude",
            RuntimeClass::PerSessionSubprocess,
            Unavailable,
            false,
        ),
        ("codex", RuntimeClass::Multiplexed, Supported, true),
        ("opencode", RuntimeClass::Multiplexed, Supported, true),
        ("antigravity", RuntimeClass::Multiplexed, Supported, true),
        ("local-v1", RuntimeClass::InProcess, Supported, false),
    ];
    let low_memory_index = CAPABILITY_KEYS
        .iter()
        .position(|key| *key == "low_memory")
        .unwrap();
    let registry = registry();
    let adapters = adapters();
    assert_eq!(adapters.adapter_keys().count(), expected.len());
    for (adapter_key, class, low_memory, reconnectable) in expected {
        let adapter = adapters.get(adapter_key).unwrap();
        assert_eq!(adapter.adapter_key(), adapter_key);
        assert_eq!(adapter.runtime_class(), class, "{adapter_key}");
        let meta = &registry.catalog().by_harness(adapter_key).unwrap().meta;
        assert_eq!(
            meta.turn_support[low_memory_index], low_memory,
            "{adapter_key}"
        );
        assert_eq!(
            adapter.seals_agent_bearer(),
            meta.seals_agent_bearer,
            "{adapter_key}"
        );
        assert_eq!(adapter.reconnectable(), reconnectable, "{adapter_key}");
    }
    assert!(adapters.get("acp").is_none());
}

#[tokio::test]
async fn non_reconnectable_adapters_refuse_reattach() {
    let binding = SessionBinding {
        control_channel_uri: Some("uri".into()),
        ..bare_binding()
    };
    let adapters = adapters();
    for adapter_key in ["claude", "local-v1"] {
        let refused = adapters
            .get(adapter_key)
            .unwrap()
            .reattach(&key("a"), &binding)
            .await;
        assert_eq!(refused, Err(ReattachRefused::NotReconnectable));
    }
}

#[tokio::test]
async fn local_v1_runs_in_process() {
    let adapter = adapters().get("local-v1").unwrap();
    let binding = bare_binding();
    let spec = LaunchSpec::default();
    let launch = adapter.spawn(&key("a"), &spec, &binding).await.unwrap();
    assert_eq!(
        (launch.pid, launch.control_channel_uri.as_deref()),
        (None, None)
    );
    assert_eq!(binding.check(RuntimeClass::InProcess, &launch), Ok(()));
    let resumed = adapter
        .resume(&key("a"), &spec, &launch.external_session_id, &binding)
        .await
        .unwrap();
    assert_eq!(resumed.external_session_id, launch.external_session_id);
    assert_eq!(
        adapter.terminate(&launch).await,
        Ok(TerminateOutcome::Unbound)
    );
}

#[tokio::test]
async fn fake_usage_over_150k_advises_the_parent_lead_once_per_crossing() {
    use crate::clock::ManualClock;
    use crate::daemon::DaemonConfig;
    use crate::fixture::{at, ids};
    use crate::mcp::advisories::{ADVISORY_MARKER_PREFIX, AdvisoryKind, HIGH_CONTEXT_TOKENS};
    use crate::session_store::test_support::TempDir;

    let dir = TempDir::new("usage-bridge");
    let daemon = AkortDaemon::open(
        DaemonConfig::new(&dir.0)
            .with_clock(Arc::new(ManualClock::new(at(10, 50))))
            .with_atlas_seed(),
    )
    .unwrap();
    daemon
        .host(|tx| {
            for (id, parent, role) in [
                ("agent-usage-lead", ids::AGENT_COORDINATOR, "lead"),
                ("agent-usage-worker", "agent-usage-lead", "implementer"),
            ] {
                tx.put(v1::Agent {
                    r#ref: Some(tx.make_ref("agents", id, 1)),
                    parent_id: Some(parent.into()),
                    thread_id: format!("thread-{id}"),
                    role_key: role.into(),
                    state: Some(v1::AgentState::Running as i32),
                    ..Default::default()
                });
            }
            Ok(())
        })
        .await
        .unwrap()
        .unwrap();

    let bridge = AdvisoryBridge::new(daemon.clone(), Arc::new(AdvisoryTracker::new()));
    let fake = FakeAdapter::new("claude", RuntimeClass::PerSessionSubprocess)
        .with_observer(Arc::new(bridge));
    let worker = SessionKey {
        agent_id: "agent-usage-worker".into(),
        ..key("a")
    };
    let usage = |context_tokens| UsageSample {
        context_tokens,
        ..UsageSample::default()
    };
    let advisories = || {
        let marker = format!(
            "{ADVISORY_MARKER_PREFIX}{}:agent-usage-worker",
            AdvisoryKind::HighContext.as_str()
        );
        let rows = daemon.transcript_rows("thread-agent-usage-lead");
        rows.expect("rows")
            .iter()
            .filter(|item| {
                matches!(&item.body, Some(v1::transcript_item::Body::Marker(m)) if m.marker_id == marker)
            })
            .count()
    };

    fake.emit_usage(&worker, usage(HIGH_CONTEXT_TOKENS)).await;
    assert_eq!(advisories(), 0);
    fake.emit_usage(&worker, usage(HIGH_CONTEXT_TOKENS + 1_000))
        .await;
    assert_eq!(advisories(), 1);
    fake.emit_usage(&worker, usage(HIGH_CONTEXT_TOKENS + 50_000))
        .await;
    assert_eq!(advisories(), 1);
    daemon.shutdown();
}

#[test]
fn tool_suppression_policy_covers_all_canonical_roles() {
    assert_eq!(LaunchSpec::default().role(), None);
    let mut unknown = LaunchSpec::default();
    unknown
        .env
        .insert(ENV_AGENT_ROLE.to_owned(), "unknown-role".to_owned());
    assert_eq!(unknown.role(), None);
    let mut alias = LaunchSpec::default();
    alias
        .env
        .insert(ENV_AGENT_ROLE.to_owned(), "speccer".to_owned());
    assert_eq!(alias.role(), Some(CanonicalRole::Researcher));

    let mut read_only_count = 0usize;
    for role in CanonicalRole::ALL {
        let spec = LaunchSpec::default().with_role(role);
        assert_eq!(spec.role(), Some(role));
        let expected_ro = matches!(
            role,
            CanonicalRole::Researcher
                | CanonicalRole::Reviewer
                | CanonicalRole::SpecReviewer
                | CanonicalRole::Watcher
        );
        assert_eq!(role_is_read_only(role), expected_ro, "{role:?}");
        if expected_ro {
            read_only_count += 1;
        }

        let claude = claude_disallowed_tools(Some(role));
        for tool in CLAUDE_COMPETING_ORCHESTRATION_TOOLS {
            assert!(claude.contains(tool), "{role:?} missing {tool}");
        }
        for tool in CLAUDE_WRITE_TOOLS {
            assert_eq!(claude.contains(tool), expected_ro, "{role:?} {tool}");
        }
        for coding_tool in ["Read", "Bash", "Grep", "Glob"] {
            assert!(
                !claude.contains(&coding_tool),
                "{role:?} must keep {coding_tool}"
            );
        }
        assert_eq!(claude_disallowed_tools_arg(Some(role)), claude.join(","));

        let rules = opencode_rules(Some(role));
        // As OpenCode reads them: the last one that fits decides.
        let effect = |tool: &str, resource: &str| {
            let fits = |pattern: &Value, text: &str| {
                let parts: Vec<&str> = pattern.as_str().unwrap().split('*').collect();
                match parts.as_slice() {
                    [whole] => *whole == text,
                    [start, between @ .., end] => {
                        text.starts_with(start)
                            && text.ends_with(end)
                            && between.iter().all(|part| text.contains(part))
                    }
                    [] => false,
                }
            };
            let last = rules
                .iter()
                .rfind(|rule| fits(&rule["action"], tool) && fits(&rule["resource"], resource));
            last.unwrap()["effect"].as_str().unwrap().to_owned()
        };
        for tool in OPENCODE_TOOLS
            .iter()
            .chain(&["akort_akort_ask_parent", "external_directory"])
        {
            assert_eq!(effect(tool, "src/lib.rs"), "allow", "{role:?} {tool}");
        }
        for tool in OPENCODE_WRITE_TOOLS {
            let expected = if expected_ro { "deny" } else { "allow" };
            assert_eq!(effect(tool, "src/lib.rs"), expected, "{role:?} {tool}");
        }
        for tool in [
            "question",
            "execute",
            "subagent",
            "task",
            "todowrite",
            "opencode_session_create",
            "automation_create",
            "a_tool_of_tomorrow",
        ] {
            assert_eq!(effect(tool, "x"), "deny", "{role:?} {tool}");
        }
        for (file, expected) in [
            (".env", "ask"),
            ("a/.env.local", "ask"),
            (".env.example", "allow"),
        ] {
            assert_eq!(effect("read", file), expected, "{role:?} {file}");
        }

        let codex = codex_disabled_features(Some(role));
        assert!(codex.contains(&"features.multi_agent"));
        assert_eq!(
            codex.contains(&"features.apply_patch_freeform"),
            expected_ro,
            "{role:?}"
        );
    }
    assert_eq!(read_only_count, 4);
    assert_eq!(
        claude_disallowed_tools(None),
        CLAUDE_COMPETING_ORCHESTRATION_TOOLS
    );
    assert_eq!(
        opencode_rules(None),
        opencode_rules(Some(CanonicalRole::Implementer))
    );
    assert_eq!(codex_disabled_features(None), vec!["features.multi_agent"]);
}
