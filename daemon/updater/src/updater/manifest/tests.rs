use ed25519_dalek::{Signer, SigningKey};

use super::*;

fn test_keypair(seed_byte: u8) -> (SigningKey, String) {
    let signing = SigningKey::from_bytes(&[seed_byte; 32]);
    let pub_b64 = URL_SAFE_NO_PAD.encode(signing.verifying_key().as_bytes());
    (signing, pub_b64)
}

fn sample_manifest(version: &str, min_schema_version: u32) -> ReleaseManifest {
    let mut targets = BTreeMap::new();
    for target in KNOWN_TARGETS {
        targets.insert(
            (*target).to_owned(),
            TargetArtifact {
                url: format!(
                    "https://github.com/akort-org/akort/releases/download/v{version}/akort-{version}-{target}.tar.gz"
                ),
                sha256: "a".repeat(64),
                size_bytes: 1024,
            },
        );
    }
    ReleaseManifest {
        version: version.to_owned(),
        source_sha: "b".repeat(40),
        min_schema_version,
        targets,
        changelog: "Release notes — UTF-8 ✓".to_owned(),
        ed25519_sig: None,
    }
}

fn sign_manifest(manifest: &ReleaseManifest, key: &SigningKey) -> Vec<u8> {
    let canonical = canonical_unsigned_bytes(manifest).expect("canonical bytes");
    let sig = key.sign(&canonical);
    let mut signed = manifest.clone();
    signed.ed25519_sig = Some(URL_SAFE_NO_PAD.encode(sig.to_bytes()));
    serde_json::to_vec(&signed).expect("serialize signed")
}

#[test]
fn empty_or_placeholder_key_fails_closed() {
    assert!(matches!(
        parse_verifying_key(""),
        Err(DaemonError::QuarantineRejected(_))
    ));
    let empty_opts = ManifestVerifyOptions {
        public_key_b64url: "",
        current_version: "1.0.0",
        current_schema_version: 1,
        target: "linux-x86_64",
        allow_http_loopback: false,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    assert!(matches!(
        verify_manifest_with(b"{}", &empty_opts),
        Err(DaemonError::QuarantineRejected(_))
    ));
    assert!(parse_verifying_key("REPLACE_WITH_KEY").is_err());
    let zeros = URL_SAFE_NO_PAD.encode([0u8; 32]);
    assert!(parse_verifying_key(&zeros).is_err());
}

#[test]
fn canonical_bytes_sort_keys_matching_python_contract() {
    let mut targets = BTreeMap::new();
    targets.insert(
        "linux-x86_64".to_owned(),
        TargetArtifact {
            url: "https://example.test/a.tar.gz".to_owned(),
            sha256: "0".repeat(64),
            size_bytes: 42,
        },
    );
    let manifest = ReleaseManifest {
        version: "1.0.1".to_owned(),
        source_sha: "1".repeat(40),
        min_schema_version: 14,
        targets,
        changelog: "ok".to_owned(),
        ed25519_sig: Some("ignored".to_owned()),
    };
    let raw =
        String::from_utf8(canonical_unsigned_bytes(&manifest).expect("canonical")).expect("utf8");
    let expected = format!(
        "{{\"changelog\":\"ok\",\"min_schema_version\":14,\"source_sha\":\"{}\",\"targets\":{{\"linux-x86_64\":{{\"sha256\":\"{}\",\"size_bytes\":42,\"url\":\"https://example.test/a.tar.gz\"}}}},\"version\":\"1.0.1\"}}",
        "1".repeat(40),
        "0".repeat(64)
    );
    assert_eq!(raw, expected);
}

#[test]
fn verifies_valid_signed_manifest_and_rejects_tamper_downgrade_schema_target_dups() {
    let (key, pub_b64) = test_keypair(7);
    let manifest = sample_manifest("1.2.0", 14);
    let raw = sign_manifest(&manifest, &key);
    let opts = ManifestVerifyOptions {
        public_key_b64url: &pub_b64,
        current_version: "1.1.0",
        current_schema_version: 14,
        target: "linux-x86_64",
        allow_http_loopback: false,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    let verified = verify_manifest_with(&raw, &opts).expect("valid manifest");
    assert!(verified.is_newer);
    assert_eq!(verified.manifest.version, "1.2.0");

    // Tampered changelog fails signature check.
    let mut tampered: serde_json::Value = serde_json::from_slice(&raw).expect("json");
    tampered["changelog"] = serde_json::Value::String("tampered".into());
    let tampered_raw = serde_json::to_vec(&tampered).expect("encode");
    assert!(verify_manifest_with(&tampered_raw, &opts).is_err());

    // Downgrade rejected (1.2.0 -> 1.2.0-rc.1 and 1.2.0 -> 1.1.9).
    let downgrade_opts = ManifestVerifyOptions {
        current_version: "1.3.0",
        ..opts.clone()
    };
    assert!(verify_manifest_with(&raw, &downgrade_opts).is_err());

    let pre_manifest = sample_manifest("1.2.0-rc.1", 14);
    let pre_raw = sign_manifest(&pre_manifest, &key);
    let release_opts = ManifestVerifyOptions {
        current_version: "1.2.0",
        ..opts.clone()
    };
    assert!(verify_manifest_with(&pre_raw, &release_opts).is_err());

    // Schema below current rejected.
    let schema_opts = ManifestVerifyOptions {
        current_schema_version: 15,
        ..opts.clone()
    };
    assert!(verify_manifest_with(&raw, &schema_opts).is_err());

    // Unknown target rejected.
    let target_opts = ManifestVerifyOptions {
        target: "plan9-mips",
        ..opts.clone()
    };
    assert!(verify_manifest_with(&raw, &target_opts).is_err());

    // Duplicate JSON keys rejected.
    let dup = format!(
        "{{\"version\":\"1.2.0\",{}",
        std::str::from_utf8(&raw)
            .expect("utf8")
            .trim_start_matches('{')
    );
    assert!(verify_manifest_with(dup.as_bytes(), &opts).is_err());
}

#[test]
fn semver_ordering_handles_prerelease_and_numeric_precedence() {
    assert!(SemVer::parse("1.0.0-alpha").unwrap() < SemVer::parse("1.0.0-alpha.1").unwrap());
    assert!(SemVer::parse("1.0.0-alpha.2").unwrap() < SemVer::parse("1.0.0-alpha.10").unwrap());
    assert!(SemVer::parse("1.0.0-rc.1").unwrap() < SemVer::parse("1.0.0").unwrap());
    assert_eq!(
        SemVer::parse("1.0.0+build.1").unwrap(),
        SemVer::parse("1.0.0+build.2").unwrap()
    );
    assert!(SemVer::parse("01.0.0").is_err());
    assert!(SemVer::parse("1.0.0-01").is_err());
    assert!(SemVer::parse("1.0.0-alpha.01").is_err());
    assert!(SemVer::parse("1.0.0-0a").is_ok());
}

#[test]
fn known_targets_are_the_four_shipped_ones_and_a_manifest_listing_windows_is_refused() {
    assert_eq!(
        KNOWN_TARGETS,
        [
            "linux-x86_64",
            "linux-aarch64",
            "macos-arm64",
            "macos-x86_64"
        ]
    );
    let (key, pub_b64) = test_keypair(7);
    let opts = ManifestVerifyOptions {
        public_key_b64url: &pub_b64,
        current_version: "1.1.0",
        current_schema_version: 14,
        target: "linux-x86_64",
        allow_http_loopback: false,
        allow_same_version: false,
        max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
    };
    let mut manifest = sample_manifest("1.2.0", 14);
    verify_manifest_with(&sign_manifest(&manifest, &key), &opts).expect("the four targets");
    let artifact = manifest.targets["linux-x86_64"].clone();
    manifest.targets.insert("windows-x86_64".into(), artifact);
    assert!(matches!(
        verify_manifest_with(&sign_manifest(&manifest, &key), &opts),
        Err(DaemonError::QuarantineRejected(reason))
            if reason.contains("manifest targets must contain exactly")
    ));
}

#[test]
fn updates_are_supported_on_exactly_the_shipped_hosts() {
    let shipped = matches!(
        (std::env::consts::OS, std::env::consts::ARCH),
        ("linux" | "macos", "x86_64" | "aarch64")
    );
    assert_eq!(updates_supported(), shipped);
}

#[test]
fn test_builds_have_no_release_key() {
    assert!(release_public_key().is_empty());
}
