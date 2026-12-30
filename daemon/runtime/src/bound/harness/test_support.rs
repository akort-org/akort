//! A seeded daemon and the owner's harness requests.

use std::sync::Arc;

use akort_proto::v1;

use crate::daemon::{AkortDaemon, DaemonConfig};

#[doc(hidden)]
pub fn temp_daemon() -> (Arc<AkortDaemon>, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "akort-harness-mod-{}",
        uuid::Uuid::now_v7().simple()
    ));
    let daemon =
        crate::daemon::test_support::template::open(DaemonConfig::new(&dir).with_atlas_seed())
            .expect("open");
    (daemon, dir)
}

#[doc(hidden)]
pub fn cmd_meta(env: &str, entity_id: &str, expected_revision: u64) -> Option<v1::CommandMeta> {
    Some(v1::CommandMeta {
        client_request_id: uuid::Uuid::now_v7().to_string(),
        device_id: "desktop-local".into(),
        target: Some(v1::Target {
            environment_id: env.to_owned(),
            entity_id: Some(entity_id.to_owned()),
            ..Default::default()
        }),
        expected_revision,
    })
}

#[doc(hidden)]
pub fn plain(value: &str) -> v1::ConfigValue {
    v1::ConfigValue {
        value: Some(v1::config_value::Value::Plain(value.into())),
    }
}

#[doc(hidden)]
pub fn secret_ref(id: &str) -> v1::ConfigValue {
    v1::ConfigValue {
        value: Some(v1::config_value::Value::SecretRef(id.into())),
    }
}

#[doc(hidden)]
pub fn stdio_config(
    args: Vec<v1::ConfigValue>,
    env: &[(&str, v1::ConfigValue)],
) -> v1::McpServerConfig {
    v1::McpServerConfig {
        transport: Some(v1::mcp_server_config::Transport::Stdio(
            v1::McpStdioTransport {
                command: "npx".into(),
                args,
                env: env
                    .iter()
                    .map(|(k, v)| ((*k).to_owned(), v.clone()))
                    .collect(),
            },
        )),
        ..Default::default()
    }
}

#[doc(hidden)]
pub fn set_request(
    env: &str,
    key: &str,
    action: v1::McpServerAction,
    config: Option<v1::McpServerConfig>,
) -> v1::SetMcpServerRequest {
    v1::SetMcpServerRequest {
        meta: cmd_meta(env, key, 0),
        config_ref: None,
        action: Some(action as i32),
        config,
    }
}
