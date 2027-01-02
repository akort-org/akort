use super::*;

#[cfg(unix)]
#[test]
fn an_explicit_bridge_path_is_canonical_and_serves_stdio_like_the_sibling_default() {
    let dir = std::env::temp_dir().join(format!("akortd-explicit-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let real = dir.join(BRIDGE_BINARY);
    let plain = dir.join("plain");
    std::fs::write(&plain, b"").unwrap();
    std::fs::write(&real, b"").unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let link = dir.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let canonical = std::fs::canonicalize(&real).unwrap();

    let explicit = parse(
        args(&["--state-dir", S_DIR, "--mcp-bridge", link.to_str().unwrap()]),
        no_env,
    )
    .unwrap();
    let normalized = normalize_bridge(explicit.mcp_bridge.clone().unwrap()).unwrap();
    assert_eq!(normalized.command, canonical.to_string_lossy());
    assert_eq!(
        normalized.args,
        ["stdio"],
        "the path-only form selects the stdio MCP server"
    );
    let sibling = normalize_bridge(sibling_bridge(&dir.join("akortd")).unwrap()).unwrap();
    assert_eq!(sibling, normalized);

    let settings = provider_settings(&Args {
        mcp_bridge: Some(normalized.clone()),
        ..explicit
    });
    assert_eq!(settings.mcp_bridge, Some(normalized));
    assert_eq!(settings.bridge_path, Some(canonical));

    let custom = McpBridge {
        command: real.to_string_lossy().into_owned(),
        args: vec!["--stdio".into()],
    };
    assert_eq!(normalize_bridge(custom).unwrap().args, ["--stdio"]);
    let not_a_launchable_path = [
        "akort-mcp-bridge-not-here".to_owned(),
        "/nonexistent/akort-mcp-bridge".to_owned(),
        "Cargo.toml".to_owned(),
        plain.to_string_lossy().into_owned(),
    ];
    for refused in not_a_launchable_path {
        let bridge = McpBridge {
            command: refused.clone(),
            args: Vec::new(),
        };
        assert!(normalize_bridge(bridge).is_err(), "{refused}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[cfg(unix)]
#[test]
fn the_delegated_cgroup_subtree_is_probed_at_startup() {
    assert!(probe_cgroup_delegation(std::path::Path::new("/nonexistent/akort")).is_err());
    let tmp = std::env::temp_dir();
    let error = probe_cgroup_delegation(&tmp).unwrap_err();
    assert!(
        error.contains("cgroup v2") || error.contains("delegated"),
        "{error}"
    );
    if let Some(own) = akort_daemon_containment::process::cgroup::self_delegated_root() {
        probe_cgroup_delegation(&own).unwrap();
        let link = tmp.join(format!("akortd-cgroup-link-{}", std::process::id()));
        std::os::unix::fs::symlink(&own, &link).unwrap();
        let followed = probe_cgroup_delegation(&link);
        std::fs::remove_file(&link).unwrap();
        assert!(
            followed.is_err(),
            "the operational open refuses a symlinked root"
        );
    } else {
        akort_daemon_kernel::test_support::without_rig("no writable delegated cgroup v2 subtree");
    }
}

#[test]
fn the_default_bridge_is_the_sibling_binary_when_it_exists() {
    let dir = std::env::temp_dir().join(format!("akortd-bridge-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("akortd");
    assert_eq!(sibling_bridge(&exe), None);
    std::fs::write(dir.join(BRIDGE_BINARY), b"").unwrap();
    let bridge = sibling_bridge(&exe).unwrap();
    assert_eq!(PathBuf::from(&bridge.command), dir.join(BRIDGE_BINARY));
    assert_eq!(bridge.args, ["stdio"]);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn mcp_hmac_key_persists_0600_reloads_and_refuses_symlinks_and_bad_modes() {
    let dir = temp_state_dir("mcp-hmac");
    let daemon = AkortDaemon::open(DaemonConfig::new(&dir).with_atlas_seed()).unwrap();
    let key1 = load_or_create_mcp_hmac_key(&dir).expect("create key");
    let key_path = dir.join(MCP_HMAC_KEY_FILE);
    assert!(key_path.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::symlink_metadata(&key_path)
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "MCP HMAC key must be mode 0600");
    }
    let key2 = load_or_create_mcp_hmac_key(&dir).expect("reload key");
    assert_eq!(*key1, *key2, "key persists across restarts");

    let auth1 = akort_daemon_mcp::mcp::McpTokenAuthority::from_key(*key1);
    let auth2 = akort_daemon_mcp::mcp::McpTokenAuthority::from_key(*key2);
    let ephemeral = akort_daemon_mcp::mcp::McpTokenAuthority::new().expect("ephemeral");
    let mission_id = daemon.read(|state| state.internal.agents["agent-w001"].mission_id.clone());
    let minted = auth1
        .mint_agent_token(
            &daemon,
            akort_daemon_mcp::mcp::auth::MintTokenSpec {
                agent_id: "agent-w001".into(),
                role_key: "implementer".into(),
                mission_id,
                owner_epoch: 1,
                pin_generation: 1,
            },
        )
        .await
        .expect("mint token");
    auth2
        .verify_agent_token(&daemon, minted.bearer())
        .await
        .expect("reloaded authority verifies token minted before restart");
    assert!(
        ephemeral
            .verify_agent_token(&daemon, minted.bearer())
            .await
            .is_err(),
        "different key rejects token"
    );

    std::fs::write(&key_path, [0x11u8; 16]).unwrap();
    assert!(
        load_or_create_mcp_hmac_key(&dir).is_err(),
        "short key fails closed"
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(&key_path, [0x22u8; 32]).unwrap();
        std::fs::set_permissions(&key_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            load_or_create_mcp_hmac_key(&dir).is_err(),
            "group/world readable key fails closed"
        );

        let real_target = dir.join("other-key");
        std::fs::write(&real_target, [0x33u8; 32]).unwrap();
        std::fs::set_permissions(&real_target, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::remove_file(&key_path).unwrap();
        std::os::unix::fs::symlink(&real_target, &key_path).unwrap();
        assert!(
            load_or_create_mcp_hmac_key(&dir).is_err(),
            "symlink key fails closed"
        );

        let dangling = dir.join("does-not-exist");
        std::fs::remove_file(&key_path).unwrap();
        std::os::unix::fs::symlink(&dangling, &key_path).unwrap();
        assert!(
            load_or_create_mcp_hmac_key(&dir).is_err(),
            "dangling symlink fails closed"
        );
        assert!(!dangling.exists(), "dangling symlink target is not created");
    }

    daemon.shutdown();
    let _ = std::fs::remove_dir_all(&dir);
}
