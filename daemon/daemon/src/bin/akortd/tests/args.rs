use super::*;

#[test]
fn workspaces_merge_env_and_repeated_flags() {
    let joined = std::env::join_paths(["env-a=/srv/a", "", "env-b=/srv/b"]).unwrap();
    let parsed = parse(
        args(&["--state-dir", S_DIR, "--workspace", "cli=/srv/c=d"]),
        env(&[(WORKSPACES_ENV, joined.to_str().unwrap())]),
    )
    .unwrap();
    assert_eq!(
        parsed.workspaces,
        [
            ("env-a".to_owned(), PathBuf::from("/srv/a")),
            ("env-b".to_owned(), PathBuf::from("/srv/b")),
            ("cli".to_owned(), PathBuf::from("/srv/c=d")),
        ]
    );
}

#[test]
fn the_tray_flags_parse_and_need_the_tray() {
    const DESKTOP: &str = if cfg!(windows) {
        r"C:\bin\akort-desktop.exe"
    } else {
        "/bin/akort-desktop"
    };
    let parsed = |flags: &[&str]| {
        let flags = [&["--state-dir", S_DIR], flags].concat();
        parse(args(&flags), no_env).map(|args| (args.tray, args.desktop_bin, args.desktop_managed))
    };
    assert_eq!(parsed(&[]), Ok((false, None, false)));
    assert_eq!(parsed(&["--tray"]), Ok((true, None, false)));
    assert_eq!(
        parsed(&["--desktop-managed", "--desktop-bin", DESKTOP, "--tray"]),
        Ok((true, Some(PathBuf::from(DESKTOP)), true))
    );
    for bad in [
        &["--desktop-managed"][..],
        &["--desktop-bin", DESKTOP],
        &["--tray", "--desktop-bin", "akort-desktop"],
        &["--tray", "--desktop-bin"],
    ] {
        assert!(parsed(bad).is_err(), "{bad:?}");
    }
    for flag in ["--tray", "--desktop-bin", "--desktop-managed"] {
        assert!(USAGE.contains(flag), "{flag}");
    }
}

#[test]
fn malformed_workspace_entries_are_startup_errors() {
    for bad in ["nodir", "=/srv/x", " =/srv/x", "id="] {
        assert!(
            parse(args(&["--state-dir", S_DIR, "--workspace", bad]), no_env).is_err(),
            "{bad:?}"
        );
        assert!(
            parse(args(&["--state-dir", S_DIR]), env(&[(WORKSPACES_ENV, bad)])).is_err(),
            "env {bad:?}"
        );
    }
    assert!(parse(args(&["--state-dir", S_DIR, "--workspace"]), no_env).is_err());
}

#[test]
fn every_flag_a_provider_needs_reaches_its_settings() {
    for allow in [false, true] {
        let mut flags = vec![
            "--state-dir",
            "/var/akort",
            "--mcp-bridge",
            "/usr/bin/akort-mcp",
            "--mcp-bridge-arg",
            "--stdio",
            "--adapter-bin",
            "antigravity=/opt/ag/bin/antigravity",
            "--adapter-bin",
            "claude=/opt/claude",
        ];
        if allow {
            flags.push("--allow-uncontained-local-workers");
        }
        let mut parsed = parse(args(&flags), env(&[("PATH", "/opt/bin:/usr/bin")])).unwrap();
        assert_eq!(parsed.user_home, None, "only main reads the user's home");
        parsed.user_home = Some(PathBuf::from("/home/someone"));
        let settings = provider_settings(&parsed);
        assert_eq!(settings.state_dir, Some(PathBuf::from("/var/akort")));
        assert_eq!(
            settings.mcp_bridge,
            Some(McpBridge {
                command: "/usr/bin/akort-mcp".into(),
                args: vec!["--stdio".into()],
            })
        );
        assert_eq!(
            settings.bridge_path,
            Some(PathBuf::from("/usr/bin/akort-mcp")),
            "the egress forwarder is the same bridge binary"
        );
        assert_eq!(settings.containment.allow_uncontained_local_workers, allow);
        assert!(
            settings.egress_proxy,
            "a CLI reaches its provider through the agent's egress proxy"
        );
        assert_eq!(
            settings.binaries,
            BTreeMap::from([
                (
                    "antigravity".into(),
                    PathBuf::from("/opt/ag/bin/antigravity")
                ),
                ("claude".into(), PathBuf::from("/opt/claude")),
            ])
        );
        assert_eq!(settings.user_home, parsed.user_home);
        assert_eq!(
            settings.search_path,
            Some(OsString::from("/opt/bin:/usr/bin"))
        );
    }
}

#[cfg(unix)]
#[test]
fn a_sign_in_finds_its_cli_on_the_daemon_path_and_names_a_missing_path() {
    use akort_daemon_routing::routing::provider_port::AccountProviders;
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("akortd-path-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    let cli = dir.join("codex");
    std::fs::write(&cli, b"").unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let flags = ["--state-dir", S_DIR];
    let parsed = parse(args(&flags), env(&[("PATH", dir.to_str().unwrap())])).unwrap();
    let port = AccountPort(providers_of(&parsed));
    assert_eq!(port.login_blocker("codex"), None);
    let command = port.login_command("codex", &dir).unwrap().unwrap();
    assert_eq!(command.binary, cli);

    let port = AccountPort(providers_of(&parse(args(&flags), no_env).unwrap()));
    let blocker = port.login_blocker("codex").unwrap();
    assert!(blocker.contains("akortd has no PATH"), "{blocker}");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn without_coord_url_mode2_is_off() {
    let parsed = coord_args(&["--state-dir", TMP_S_DIR], None).expect("parse");
    let config = parsed.coord.config().expect("config");
    assert!(!config.enabled);
    assert!(config.tls.is_none(), "no TLS config, no egress");
    let blank = coord_args(&["--state-dir", TMP_S_DIR], Some(" ")).expect("parse");
    assert!(!blank.coord.config().expect("config").enabled);
}

#[test]
fn an_empty_or_blank_state_dir_is_a_usage_error() {
    for blank in ["", " ", "\t \n"] {
        let error = parse(args(&["--state-dir", blank]), no_env)
            .err()
            .unwrap_or_else(|| panic!("{blank:?} must be refused"));
        assert!(
            error.contains("--state-dir must name a directory") && error.contains(USAGE),
            "{error}"
        );
    }
}

#[test]
fn the_windows_state_dir_validator_refuses_every_ambiguous_form() {
    for bad in [
        "",
        "   ",
        "C:",
        "C:foo",
        r"c:bar\baz",
        r"\foo",
        "/foo",
        r"\\?\C:\akort",
        r"\\.\C:\akort",
        r"\??\C:\akort",
        r"\\server\share\akort",
        "//server/share",
        r"C:\akort\..\other",
        r"..\akort",
        r".\akort",
        r"C:\akort\trailing.",
        r"C:\akort\trailing ",
        r"C:\akort\NUL",
        r"C:\akort\com1.txt",
        r"C:\akort\LPT²",
        r"C:\ak*rt",
        r"C:\akort\a:b",
        "C:\\akort\\ctrl\u{7}",
    ] {
        assert!(validate_windows_state_dir_arg(bad).is_err(), "{bad:?}");
    }
    for good in [
        r"C:\akort",
        "C:/akort/state",
        r"d:\Users\me\AppData\akort\",
        r"rel\state",
        "rel/state",
        "state",
        r"C:\akort\com10",
        r"C:\akort\.hidden",
    ] {
        assert!(
            validate_windows_state_dir_arg(good).is_ok(),
            "{good:?}: {:?}",
            validate_windows_state_dir_arg(good)
        );
    }
}

#[cfg(windows)]
#[test]
fn windows_parse_refuses_drive_relative_and_device_state_dirs() {
    for bad in [
        "C:foo",
        r"\foo",
        r"\\?\C:\akort",
        r"\\server\share",
        r"C:\a\..\b",
    ] {
        assert!(
            parse(args(&["--state-dir", bad]), no_env).is_err(),
            "{bad:?}"
        );
    }
    let parsed = parse(args(&["--state-dir", r"C:\akort"]), no_env).unwrap();
    assert_eq!(parsed.state_dir, PathBuf::from(r"C:\akort"));
}

#[test]
fn the_mesh_lane_flags_are_unknown_arguments() {
    for flags in [&["--mesh-lanes"][..], &["--mesh-work-root", "/srv/work"]] {
        let raw = [&["--state-dir", S_DIR], flags].concat();
        let error = parse(args(&raw), no_env).err().expect("refused");
        let unknown = format!("unknown argument {:?}", flags[0]);
        assert!(error.starts_with(&unknown), "{error}");
    }
    assert!(!USAGE.contains("--mesh"));
}

#[test]
fn update_flags_parse_with_a_six_hour_default_check() {
    let bare = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
    assert!(!bare.update_preflight);
    assert_eq!(bare.update_check_interval_secs, 21_600);
    let set = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--update-preflight",
            "--update-check-interval-secs",
            "0",
        ]),
        no_env,
    )
    .unwrap();
    assert!(set.update_preflight);
    assert_eq!(set.update_check_interval_secs, 0);
    for bad in ["-1", "soon", ""] {
        let raw = ["--state-dir", S_DIR, "--update-check-interval-secs", bad];
        assert!(parse(args(&raw), no_env).is_err(), "{bad:?}");
    }
    assert!(
        parse(
            args(&["--state-dir", S_DIR, "--update-check-interval-secs"]),
            no_env
        )
        .is_err()
    );
}

#[test]
fn without_listen_the_local_api_is_ipc_only() {
    let parsed = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
    assert_eq!(parsed.listen, None, "no implicit loopback TCP listener");
    assert_eq!(parsed.listen_tls, None);
}

#[test]
fn only_an_absolute_user_home_is_kept() {
    let kept = |home: &str| absolute_user_home(Some(PathBuf::from(home)));
    for dropped in ["", ".", "home/me", "./me", "../me"] {
        assert_eq!(kept(dropped), None, "{dropped:?}");
    }
    assert_eq!(absolute_user_home(None), None);
    let absolute = std::env::temp_dir();
    assert_eq!(absolute_user_home(Some(absolute.clone())), Some(absolute));
}

#[test]
fn coord_url_must_be_https() {
    for url in [
        "http://relay.example",
        "relay.example",
        "https://",
        "https://r.example/?x",
    ] {
        assert!(
            coord_args(&["--state-dir", TMP_S_DIR, "--coord-url", url], None).is_err(),
            "{url}"
        );
        assert!(
            coord_args(&["--state-dir", TMP_S_DIR], Some(url)).is_err(),
            "env {url}"
        );
    }
}

#[test]
fn trusted_egress_upstreams_are_exact_addresses() {
    use akort_daemon_containment::containment::egress::validate_egress_target;

    let parsed = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--egress-trusted",
            "127.0.0.1:8080",
            "--egress-trusted",
            "[::1]:9090",
        ]),
        no_env,
    )
    .unwrap();
    let policy = egress_policy(&parsed.egress_trusted);
    let at = |raw: &str| validate_egress_target(raw.parse().unwrap(), &policy);
    assert!(at("127.0.0.1:8080").is_ok() && at("[::1]:9090").is_ok());
    assert!(
        at("127.0.0.1:8081").is_err(),
        "a neighbouring port stays denied"
    );
    assert!(at("10.0.0.5:8080").is_err());
    assert!(
        validate_egress_target("127.0.0.1:8080".parse().unwrap(), &egress_policy(&[])).is_err()
    );
    for bad in [
        "127.0.0.1",
        "0.0.0.0:80",
        "[::ffff:0.0.0.0]:80",
        "127.0.0.1:0",
        "localhost:80",
    ] {
        let raw = ["--state-dir", S_DIR, "--egress-trusted", bad];
        assert!(parse(args(&raw), no_env).is_err(), "{bad}");
    }
}

#[test]
fn usage_lists_the_route_and_cgroup_flags() {
    let help = parse(args(&["--help"]), no_env).err().unwrap();
    assert!(help.contains("--route-endpoint") && help.contains("--cgroup-delegated"));
}

#[test]
fn mcp_bridge_comes_from_the_env_and_a_relative_state_dir_is_made_absolute() {
    let parsed = parse(
        args(&["--state-dir", "rel/state"]),
        env(&[(MCP_BRIDGE_ENV, "akort-mcp")]),
    )
    .unwrap();
    let settings = provider_settings(&parsed);
    assert_eq!(
        settings.mcp_bridge.map(|bridge| bridge.command),
        Some("akort-mcp".to_owned())
    );
    assert_eq!(
        settings.bridge_path, None,
        "a bare command name is not a path the sandbox can mount"
    );
    let state_dir = settings.state_dir.unwrap();
    assert!(state_dir.is_absolute() && state_dir.ends_with("rel/state"));
    assert_eq!(
        state_dir, parsed.state_dir,
        "daemon and adapters share one path"
    );
    assert!(!settings.containment.allow_uncontained_local_workers);
}

#[cfg(unix)]
#[test]
fn a_relative_state_dir_is_joined_to_the_cwd_without_following_links() {
    let cwd = std::env::current_dir().unwrap();
    let root = std::env::temp_dir().join(format!("akortd-rel-{}", uuid::Uuid::now_v7()));
    std::fs::create_dir_all(root.join("real")).unwrap();
    std::os::unix::fs::symlink("real", root.join("link")).unwrap();
    let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
    let relative = up.join(root.strip_prefix("/").unwrap()).join("link");
    let parsed = parse(args(&["--state-dir", relative.to_str().unwrap()]), no_env).unwrap();
    assert!(parsed.state_dir.is_absolute());
    assert_eq!(
        parsed.state_dir,
        cwd.join(&relative),
        "resolution stays lexical"
    );
    assert!(
        parsed
            .state_dir
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink(),
        "the symlink leaf is kept for the verifier to refuse"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn without_a_bridge_claude_stays_unconfigured_and_bad_adapter_flags_fail_startup() {
    let parsed = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
    assert_eq!(provider_settings(&parsed).mcp_bridge, None);
    assert!(
        parse(
            args(&["--state-dir", S_DIR, "--mcp-bridge-arg", "x"]),
            no_env
        )
        .is_err()
    );
    let unknown = parse(
        args(&["--state-dir", S_DIR, "--adapter-bin", "local-v1=/x"]),
        no_env,
    )
    .unwrap();
    let refused = production(&provider_settings(&unknown)).err().unwrap();
    assert!(refused.to_string().contains("--adapter-bin"), "{refused}");
}

#[test]
fn coord_flags_build_an_enabled_config() {
    let key = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode([4u8; 32]);
    let parsed = coord_args(
        &[
            "--state-dir",
            TMP_S_DIR,
            "--coord-url",
            "https://relay.example",
            "--coord-operator-pub",
            &key,
            "--coord-generic-wake",
        ],
        Some("http://ignored.example"),
    )
    .expect("flag overrides env");
    let config = parsed.coord.config().expect("config");
    assert!(config.enabled);
    assert_eq!(config.coordination_url, "https://relay.example");
    assert_eq!(config.operator_pub, Some([4; 32]));
    assert_eq!(config.wake_privacy, WakePrivacy::Generic);
    assert!(config.tls.is_some());
}

#[test]
fn coord_options_need_a_url_and_valid_values() {
    assert!(coord_args(&["--state-dir", TMP_S_DIR, "--coord-generic-wake"], None).is_err());
    assert!(
        coord_args(
            &[
                "--state-dir",
                TMP_S_DIR,
                "--coord-url",
                "https://r.example",
                "--coord-operator-pub",
                "AAAA"
            ],
            None
        )
        .is_err()
    );
    let missing = coord_args(
        &[
            "--state-dir",
            TMP_S_DIR,
            "--coord-url",
            "https://r.example",
            "--coord-ca",
            "/nonexistent.pem",
        ],
        None,
    )
    .expect("parse");
    assert!(missing.coord.config().is_err());
}
