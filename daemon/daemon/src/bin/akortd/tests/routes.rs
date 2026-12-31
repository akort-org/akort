use super::*;

#[test]
fn route_endpoints_and_the_delegated_cgroup_parse() {
    let parsed = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--route-endpoint",
            "acct-a=https://llm.example:8443/v1;secret=env:LLM_KEY",
            "--route-endpoint",
            "acct-b=https://b.example;secret=file:/etc/akort/b.key",
            "--route-endpoint",
            "acct-c=http://127.0.0.1:8080",
            "--cgroup-delegated",
            CGROUP_DIR,
        ]),
        no_env,
    )
    .unwrap();
    assert_eq!(
        parsed.route_endpoints["acct-a"],
        AccountEndpoint {
            url: "https://llm.example:8443/v1".into(),
            secret: Some(SecretRef::Env("LLM_KEY".into())),
        }
    );
    assert_eq!(
        parsed.route_endpoints["acct-b"].secret,
        Some(SecretRef::File("/etc/akort/b.key".into()))
    );
    assert_eq!(parsed.route_endpoints["acct-c"].secret, None);
    assert_eq!(parsed.cgroup_delegated, Some(PathBuf::from(CGROUP_DIR)));
    let bare = parse(args(&["--state-dir", S_DIR]), no_env).unwrap();
    assert!(bare.route_endpoints.is_empty() && bare.cgroup_delegated.is_none());
}

#[test]
fn secret_env_names_refuse_hyphens_assignments_and_blanks_without_echoing_them() {
    let hyphenated =
        route_endpoint_entry("acct=https://example.com;secret=env:ROUTE-API-KEY").unwrap_err();
    assert!(!hyphenated.contains("ROUTE-API-KEY"), "{hyphenated}");

    let assigned =
        route_endpoint_entry("acct=https://example.com;secret=env:KEY=hunter2").unwrap_err();
    assert!(!assigned.contains("hunter2"), "{assigned}");

    assert!(route_endpoint_entry("acct=https://example.com;secret=env:").is_err());

    let forge_err = forge_token_entry("github=env:A-B").unwrap_err();
    assert!(!forge_err.contains("A-B"), "{forge_err}");
}

#[test]
fn forge_token_flag_parses_and_rejects_bad_or_secret_shaped_input_without_echoing() {
    let env_token = parse(
        args(&["--state-dir", S_DIR, "--forge-token", "github=env:GH_TOKEN"]),
        no_env,
    )
    .unwrap();
    assert_eq!(
        env_token.forge_tokens["github"],
        SecretRef::Env("GH_TOKEN".into())
    );
    let file_token = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--forge-token",
            "github=file:/run/secrets/gh",
        ]),
        no_env,
    )
    .unwrap();
    assert_eq!(
        file_token.forge_tokens["github"],
        SecretRef::File("/run/secrets/gh".into())
    );
    let duplicate = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--forge-token",
            "github=env:A",
            "--forge-token",
            "github=env:B",
        ]),
        no_env,
    )
    .err()
    .expect("duplicate --forge-token should fail");
    assert!(
        duplicate.contains("duplicate entry for github"),
        "{duplicate}"
    );

    let unknown = parse(
        args(&["--state-dir", S_DIR, "--forge-token", "gitlab=env:GH_TOKEN"]),
        no_env,
    )
    .err()
    .expect("unknown forge should fail");
    assert!(
        !unknown.contains("gitlab") && !unknown.contains("GH_TOKEN"),
        "{unknown}"
    );

    let secret_shaped = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--forge-token",
            "github=ghp_supersecret123",
        ]),
        no_env,
    )
    .err()
    .expect("secret-shaped --forge-token should fail");
    assert!(
        !secret_shaped.contains("ghp_supersecret123"),
        "{secret_shaped}"
    );

    let equals_env = parse(
        args(&["--state-dir", S_DIR, "--forge-token=github=env:GH_TOKEN"]),
        no_env,
    )
    .unwrap();
    assert_eq!(
        equals_env.forge_tokens["github"],
        SecretRef::Env("GH_TOKEN".into())
    );
    let equals_secret = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--forge-token=github=ghp_supersecret456",
        ]),
        no_env,
    )
    .err()
    .expect("secret-shaped equals --forge-token should fail");
    assert!(
        !equals_secret.contains("ghp_supersecret456"),
        "{equals_secret}"
    );
    let bad_env_name = parse(
        args(&[
            "--state-dir",
            S_DIR,
            "--forge-token",
            "github=env:GH_TOKEN=supersecret789",
        ]),
        no_env,
    )
    .err()
    .expect("env name containing = should fail");
    assert!(!bad_env_name.contains("supersecret789"), "{bad_env_name}");
}

#[test]
fn malformed_route_endpoints_and_cgroup_dirs_are_startup_errors() {
    for bad in [
        "acct",
        "=https://x",
        "acct=ftp://x",
        "acct=https://x;secret=env:",
        "acct=https://x;secret=file:relative",
        "acct=https://x;secret=vault:k",
        "acct=https://x;token=env:K",
    ] {
        assert!(
            parse(
                args(&["--state-dir", S_DIR, "--route-endpoint", bad]),
                no_env
            )
            .is_err(),
            "{bad:?}"
        );
    }
    let twice = args(&[
        "--state-dir",
        S_DIR,
        "--route-endpoint",
        "a=https://x",
        "--route-endpoint",
        "a=https://y",
    ]);
    assert!(parse(twice, no_env).is_err());
    let relative = args(&["--state-dir", S_DIR, "--cgroup-delegated", "cg"]);
    assert!(parse(relative, no_env).is_err());
}

#[test]
fn route_inputs_follow_the_local_v1_url_policy_and_never_echo_the_value() {
    for bad in [
        "acct=http://example.com",
        "acct=https://user:hunter2@example.com",
        "acct=https://example.com?key=hunter2",
        "acct=https://exa mple.com#hunter2",
        "acct=https://example.com:0",
        "acct=hunter2",
        "acct=https://example.com;secret=file:hunter2",
    ] {
        let error = route_endpoint_entry(bad).unwrap_err();
        assert!(
            !error.contains("hunter2") && !error.contains("example.com"),
            "{error}"
        );
    }
    assert!(route_endpoint_entry("acct=http://[::1]:8080").is_ok());
}

#[test]
fn a_route_flag_never_echoes_a_pasted_url_in_either_form() {
    // These pass for account ids, so only a second one is refused.
    let accepted = [
        "owner:hunter2@gpu.example?x=https://other.example/v1",
        "hunter2@gpu.example?x=https://other.example/v1",
    ];
    let pasted = [
        "https://owner:hunter2@gpu.example/v1?x=https://other.example/v1",
        "acct=https://owner:hunter2@gpu.example/v1",
        "acct=https://gpu.example/v1;secret=hunter2",
        "=https://owner:hunter2@gpu.example/v1",
        "https://owner:hunter2@gpu.example/v1",
    ];
    let refused = |raw: &[&str]| {
        let flags = [&["--state-dir", S_DIR][..], raw].concat();
        let error = parse(args(&flags), no_env).err().expect("refused");
        assert!(error.starts_with("--route-endpoint"), "{error}");
        for leaked in ["example", "owner", "hunter2"] {
            assert!(!error.contains(leaked), "{error}");
        }
    };
    for raw in pasted {
        refused(&["--route-endpoint", raw]);
        refused(&[&format!("--route-endpoint={raw}")]);
        refused(&[&format!("--route-endpoints={raw}")]);
        refused(&[&format!("--route-endpoint:{raw}")]);
    }
    for raw in accepted {
        let joined = format!("--route-endpoint={raw}");
        for flag in [&["--route-endpoint", raw][..], &[joined.as_str()][..]] {
            let once = [&["--state-dir", S_DIR][..], flag].concat();
            assert!(parse(args(&once), no_env).is_ok());
            refused(&[flag, flag].concat());
        }
    }
}

#[test]
fn a_route_flag_takes_every_id_an_added_account_can_have() {
    for id in ["GPU-West", "gpu.example", "GPU West"] {
        let flag = format!("--route-endpoint={id}=https://x");
        let parsed = parse(args(&["--state-dir", S_DIR, &flag]), no_env).unwrap();
        assert!(parsed.route_endpoints.contains_key(id), "{id}");
    }
    let twice = ["--state-dir", S_DIR, "--route-endpoint=GPU-West=https://x"];
    let twice = [&twice[..], &twice[2..]].concat();
    let error = parse(args(&twice), no_env).err().expect("refused");
    assert!(error.contains("GPU-West is given twice"), "{error}");
}

#[test]
fn a_route_flag_with_an_equals_sign_parses_like_the_spaced_one() {
    let joined = "--route-endpoint=acct=https://gpu.example/v1;secret=env:GPU_KEY";
    let parsed = parse(args(&["--state-dir", S_DIR, joined]), no_env).unwrap();
    let expected = AccountEndpoint {
        url: "https://gpu.example/v1".into(),
        secret: Some(SecretRef::Env("GPU_KEY".into())),
    };
    assert_eq!(parsed.route_endpoints["acct"], expected);
    let twice = ["--route-endpoint", "acct=https://x", joined];
    let twice = [&["--state-dir", S_DIR][..], &twice[..]].concat();
    assert!(parse(args(&twice), no_env).is_err());
}
