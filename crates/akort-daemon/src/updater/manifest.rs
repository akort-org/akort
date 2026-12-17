// SPDX-License-Identifier: AGPL-3.0-only
//! Fail-closed Ed25519 release manifest verification, SemVer downgrade protection,
//! and strict HTTPS URL validation.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ed25519_dalek::{Signature, VerifyingKey};
use http::Uri;
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::{Deserialize, Serialize};

use crate::error::DaemonError;

/// Embedded Ed25519 release verifying key (base64url, no padding), parsed by `scripts/release/manifest.py`.
///
/// Unprovisioned (`""`) builds fail closed until the real release verifying key is provisioned
/// prior to signed release candidates (tracked by `F430`).
pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "";

/// Supported release target triples matching `scripts/release/manifest.py`.
pub const KNOWN_TARGETS: &[&str] = &[
    "linux-x86_64",
    "linux-aarch64",
    "macos-arm64",
    "macos-x86_64",
    "windows-x86_64",
];

/// Hard upper bound on a fetched `release-manifest.json` payload (256 KiB).
pub const MAX_MANIFEST_BYTES: usize = 256 * 1024;

/// Hard upper bound on a target release artifact size (512 MiB).
pub const MAX_ARTIFACT_SIZE_BYTES: u64 = 512 * 1024 * 1024;

const PLACEHOLDER_MARKERS: &[&str] = &["REPLACE", "PLACEHOLDER", "TODO", "CHANGEME", "<", ">"];
const B64URL_PUBKEY_LEN: usize = 43;
const B64URL_SIG_LEN: usize = 86;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetArtifact {
    pub url: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub version: String,
    pub source_sha: String,
    pub min_schema_version: u32,
    pub targets: BTreeMap<String, TargetArtifact>,
    pub changelog: String,
    #[serde(default)]
    pub ed25519_sig: Option<String>,
}

/// Verification policy inputs for [`verify_manifest_with`].
#[derive(Debug, Clone)]
pub struct ManifestVerifyOptions<'a> {
    pub public_key_b64url: &'a str,
    pub current_version: &'a str,
    pub current_schema_version: u32,
    pub target: &'a str,
    /// Production always requires HTTPS; tests may explicitly opt in to loopback HTTP.
    pub allow_http_loopback: bool,
    /// When `false`, manifest versions equal to `current_version` are rejected as non-upgrades.
    pub allow_same_version: bool,
    /// Maximum allowed artifact size in bytes (clamped to [`MAX_ARTIFACT_SIZE_BYTES`]).
    pub max_artifact_bytes: u64,
}

impl<'a> ManifestVerifyOptions<'a> {
    pub fn production(
        current_version: &'a str,
        current_schema_version: u32,
        target: &'a str,
    ) -> Self {
        Self {
            public_key_b64url: RELEASE_SIGNING_PUBLIC_KEY_B64URL,
            current_version,
            current_schema_version,
            target,
            allow_http_loopback: false,
            allow_same_version: false,
            max_artifact_bytes: MAX_ARTIFACT_SIZE_BYTES,
        }
    }
}

/// A cryptographically verified release manifest bound to a concrete target artifact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedManifest {
    pub manifest: ReleaseManifest,
    pub target: String,
    pub artifact: TargetArtifact,
    pub is_newer: bool,
}

/// SemVer 2.0.0 version for downgrade protection.
#[derive(Debug, Clone)]
pub struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: Vec<PreIdent>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PreIdent {
    Numeric(String),
    AlphaNum(String),
}

impl SemVer {
    pub fn parse(raw: &str) -> Result<Self, DaemonError> {
        if raw.is_empty() || raw.len() > 128 || raw.contains("..") {
            return Err(DaemonError::Invalid(format!(
                "invalid semantic version: {raw:?}"
            )));
        }
        let (without_build, build) = match raw.split_once('+') {
            Some((left, right)) => (left, Some(right)),
            None => (raw, None),
        };
        if let Some(build) = build
            && (build.is_empty()
                || build.split('.').any(|seg| {
                    seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                }))
        {
            return Err(DaemonError::Invalid(format!(
                "invalid semantic version build metadata: {raw:?}"
            )));
        }
        let (core, pre_raw) = match without_build.split_once('-') {
            Some((left, right)) => (left, Some(right)),
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major_s = parts
            .next()
            .ok_or_else(|| DaemonError::Invalid(format!("invalid semantic version: {raw:?}")))?;
        let minor_s = parts
            .next()
            .ok_or_else(|| DaemonError::Invalid(format!("invalid semantic version: {raw:?}")))?;
        let patch_s = parts
            .next()
            .ok_or_else(|| DaemonError::Invalid(format!("invalid semantic version: {raw:?}")))?;
        if parts.next().is_some() {
            return Err(DaemonError::Invalid(format!(
                "invalid semantic version: {raw:?}"
            )));
        }
        let major = parse_core_number(major_s, raw)?;
        let minor = parse_core_number(minor_s, raw)?;
        let patch = parse_core_number(patch_s, raw)?;

        let mut pre = Vec::new();
        if let Some(pre_raw) = pre_raw {
            if pre_raw.is_empty() {
                return Err(DaemonError::Invalid(format!(
                    "empty pre-release in semantic version: {raw:?}"
                )));
            }
            for seg in pre_raw.split('.') {
                if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return Err(DaemonError::Invalid(format!(
                        "invalid pre-release segment in semantic version: {raw:?}"
                    )));
                }
                if seg.bytes().all(|b| b.is_ascii_digit()) {
                    if seg.len() > 1 && seg.starts_with('0') {
                        return Err(DaemonError::Invalid(format!(
                            "leading zero in numeric pre-release identifier: {raw:?}"
                        )));
                    }
                    pre.push(PreIdent::Numeric(seg.to_owned()));
                } else {
                    pre.push(PreIdent::AlphaNum(seg.to_owned()));
                }
            }
        }

        Ok(Self {
            major,
            minor,
            patch,
            pre,
        })
    }
}

fn parse_core_number(seg: &str, full: &str) -> Result<u64, DaemonError> {
    if seg.is_empty()
        || !seg.bytes().all(|b| b.is_ascii_digit())
        || (seg.len() > 1 && seg.starts_with('0'))
    {
        return Err(DaemonError::Invalid(format!(
            "invalid numeric component in semantic version: {full:?}"
        )));
    }
    seg.parse::<u64>()
        .map_err(|_| DaemonError::Invalid(format!("semantic version overflow: {full:?}")))
}

fn cmp_numeric_str(a: &str, b: &str) -> Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

impl Ord for PreIdent {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Numeric(a), Self::Numeric(b)) => cmp_numeric_str(a, b),
            (Self::Numeric(_), Self::AlphaNum(_)) => Ordering::Less,
            (Self::AlphaNum(_), Self::Numeric(_)) => Ordering::Greater,
            (Self::AlphaNum(a), Self::AlphaNum(b)) => a.cmp(b),
        }
    }
}

impl PartialOrd for PreIdent {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for SemVer {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for SemVer {}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => {
                    for (a, b) in self.pre.iter().zip(other.pre.iter()) {
                        let ord = a.cmp(b);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    self.pre.len().cmp(&other.pre.len())
                }
            })
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Maps the compiled host OS/arch to the release manifest target triple.
pub fn current_target() -> Result<&'static str, DaemonError> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("linux", "x86_64") => Ok("linux-x86_64"),
        ("linux", "aarch64") => Ok("linux-aarch64"),
        ("macos", "aarch64") => Ok("macos-arm64"),
        ("macos", "x86_64") => Ok("macos-x86_64"),
        ("windows", "x86_64") => Ok("windows-x86_64"),
        (os, arch) => Err(DaemonError::QuarantineRejected(format!(
            "unsupported updater target platform: {os}-{arch}"
        ))),
    }
}

/// Validates a base64url-no-pad 32-byte Ed25519 verifying key fail-closed.
pub fn parse_verifying_key(b64url: &str) -> Result<VerifyingKey, DaemonError> {
    let trimmed = b64url.trim();
    if trimmed.is_empty() {
        return Err(DaemonError::QuarantineRejected(
            "release signing public key is not provisioned".into(),
        ));
    }
    let upper = trimmed.to_ascii_uppercase();
    if PLACEHOLDER_MARKERS
        .iter()
        .any(|marker| upper.contains(marker))
    {
        return Err(DaemonError::QuarantineRejected(
            "release signing public key contains a placeholder value".into(),
        ));
    }
    if trimmed.len() != B64URL_PUBKEY_LEN || !is_b64url_no_pad(trimmed) {
        return Err(DaemonError::QuarantineRejected(
            "release signing public key must be 43 base64url-no-pad chars".into(),
        ));
    }
    let decoded = URL_SAFE_NO_PAD.decode(trimmed.as_bytes()).map_err(|_| {
        DaemonError::QuarantineRejected("release signing public key is not valid base64url".into())
    })?;
    let bytes: [u8; 32] = decoded.try_into().map_err(|_| {
        DaemonError::QuarantineRejected("release signing public key must decode to 32 bytes".into())
    })?;
    if bytes == [0u8; 32] {
        return Err(DaemonError::QuarantineRejected(
            "release signing public key cannot be all zeros".into(),
        ));
    }
    VerifyingKey::from_bytes(&bytes).map_err(|_| {
        DaemonError::QuarantineRejected(
            "release signing public key is not a valid Ed25519 point".into(),
        )
    })
}

/// Validates a release manifest or artifact URL fail-closed.
///
/// Production accepts only `https://` URLs with a valid host, no embedded credentials,
/// no fragment, and no control/whitespace characters. Tests may opt in to loopback `http://`.
pub fn validate_update_url(raw: &str, allow_http_loopback: bool) -> Result<Uri, DaemonError> {
    if raw.is_empty()
        || raw.len() > 2048
        || raw.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || raw.contains('#')
    {
        return Err(DaemonError::Invalid(format!(
            "malformed update URL: {raw:?}"
        )));
    }
    let uri: Uri = raw
        .parse()
        .map_err(|_| DaemonError::Invalid(format!("malformed update URL: {raw:?}")))?;
    let authority = uri
        .authority()
        .ok_or_else(|| DaemonError::Invalid(format!("update URL missing host: {raw:?}")))?;
    if authority.as_str().contains('@') {
        return Err(DaemonError::Invalid(
            "update URL must not contain userinfo".into(),
        ));
    }
    let host = authority.host();
    if host.is_empty() {
        return Err(DaemonError::Invalid("update URL missing host".into()));
    }
    match uri.scheme_str() {
        Some("https") => {}
        Some("http") if allow_http_loopback && is_loopback_host(host) => {}
        _ => {
            return Err(DaemonError::Invalid(format!(
                "update URL must use https: {raw:?}"
            )));
        }
    }
    let path = uri.path();
    if path.is_empty() || path == "/" || path.ends_with('/') {
        return Err(DaemonError::Invalid(format!(
            "update URL must name a resource path: {raw:?}"
        )));
    }
    if path.split('/').any(|seg| seg == "..") {
        return Err(DaemonError::Invalid(
            "update URL must not contain path traversal segments".into(),
        ));
    }
    Ok(uri)
}

fn is_loopback_host(host: &str) -> bool {
    let bare = host
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(host);
    bare.eq_ignore_ascii_case("localhost")
        || bare
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

fn is_b64url_no_pad(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub(crate) fn is_lowercase_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validates that a release version string is safe as a single directory component under `$STATE_DIR/updates/`.
pub fn validate_safe_version(version: &str) -> Result<SemVer, DaemonError> {
    if version.contains('/')
        || version.contains('\\')
        || version.contains('\0')
        || version.starts_with('.')
    {
        return Err(DaemonError::Invalid(format!(
            "unsafe release version string: {version:?}"
        )));
    }
    SemVer::parse(version)
}

/// Canonical unsigned JSON bytes matching `scripts/release/manifest.py`:
/// compact UTF-8 JSON with sorted keys and no `ed25519_sig` field.
pub fn canonical_unsigned_bytes(manifest: &ReleaseManifest) -> Result<Vec<u8>, DaemonError> {
    // Field order MUST stay strictly lexicographical to match Python `sort_keys=True`.
    #[derive(Serialize)]
    struct CanonicalTarget<'a> {
        sha256: &'a str,
        size_bytes: u64,
        url: &'a str,
    }

    #[derive(Serialize)]
    struct CanonicalManifest<'a> {
        changelog: &'a str,
        min_schema_version: u32,
        source_sha: &'a str,
        targets: BTreeMap<&'a str, CanonicalTarget<'a>>,
        version: &'a str,
    }

    let targets = manifest
        .targets
        .iter()
        .map(|(k, v)| {
            (
                k.as_str(),
                CanonicalTarget {
                    sha256: v.sha256.as_str(),
                    size_bytes: v.size_bytes,
                    url: v.url.as_str(),
                },
            )
        })
        .collect();

    let canonical = CanonicalManifest {
        changelog: manifest.changelog.as_str(),
        min_schema_version: manifest.min_schema_version,
        source_sha: manifest.source_sha.as_str(),
        targets,
        version: manifest.version.as_str(),
    };
    serde_json::to_vec(&canonical).map_err(DaemonError::from)
}

/// Verifies `release-manifest.json` fail-closed against the embedded release verifying key
/// for the current binary version and host target.
pub fn verify_manifest_json(raw: &[u8]) -> Result<ReleaseManifest, DaemonError> {
    let target = current_target()?;
    let options = ManifestVerifyOptions::production(env!("CARGO_PKG_VERSION"), 1, target);
    verify_manifest_with(raw, &options).map(|verified| verified.manifest)
}

/// Verifies `release-manifest.json` fail-closed with explicit policy options.
pub fn verify_manifest_with(
    raw: &[u8],
    options: &ManifestVerifyOptions<'_>,
) -> Result<VerifiedManifest, DaemonError> {
    let verifying_key = parse_verifying_key(options.public_key_b64url)?;
    if raw.is_empty() {
        return Err(DaemonError::QuarantineRejected(
            "release manifest is empty".into(),
        ));
    }
    if raw.len() > MAX_MANIFEST_BYTES {
        return Err(DaemonError::QuarantineRejected(format!(
            "release manifest exceeds maximum size of {MAX_MANIFEST_BYTES} bytes"
        )));
    }
    if !KNOWN_TARGETS.contains(&options.target) {
        return Err(DaemonError::QuarantineRejected(format!(
            "unknown updater target: {:?}",
            options.target
        )));
    }

    let parsed: StrictSignedManifest = serde_json::from_slice(raw).map_err(|err| {
        DaemonError::QuarantineRejected(format!("invalid release manifest JSON: {err}"))
    })?;

    let sig_b64 = parsed.ed25519_sig;
    if sig_b64.len() != B64URL_SIG_LEN || !is_b64url_no_pad(&sig_b64) {
        return Err(DaemonError::QuarantineRejected(
            "ed25519_sig must be 86 base64url-no-pad chars".into(),
        ));
    }
    let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64.as_bytes()).map_err(|_| {
        DaemonError::QuarantineRejected("ed25519_sig is not valid base64url".into())
    })?;
    let sig_arr: [u8; 64] = sig_bytes.try_into().map_err(|_| {
        DaemonError::QuarantineRejected("ed25519_sig must decode to 64 bytes".into())
    })?;
    let signature = Signature::from_bytes(&sig_arr);

    let manifest = ReleaseManifest {
        version: parsed.version,
        source_sha: parsed.source_sha,
        min_schema_version: parsed.min_schema_version,
        targets: parsed.targets,
        changelog: parsed.changelog,
        ed25519_sig: Some(sig_b64),
    };

    // Cryptographic signature verification precedes trusting any manifest content.
    let canonical = canonical_unsigned_bytes(&manifest)?;
    verifying_key
        .verify_strict(&canonical, &signature)
        .map_err(|_| {
            DaemonError::QuarantineRejected(
                "release manifest Ed25519 signature verification failed".into(),
            )
        })?;

    let candidate_ver = validate_safe_version(&manifest.version).map_err(|err| {
        DaemonError::QuarantineRejected(format!("manifest version rejected: {err}"))
    })?;
    let current_ver = validate_safe_version(options.current_version)?;

    if !is_lowercase_hex(&manifest.source_sha, 40) {
        return Err(DaemonError::QuarantineRejected(
            "manifest source_sha must be 40 lowercase hex chars".into(),
        ));
    }
    if manifest.min_schema_version < 1 {
        return Err(DaemonError::QuarantineRejected(
            "manifest min_schema_version must be >= 1".into(),
        ));
    }
    if manifest.min_schema_version < options.current_schema_version {
        return Err(DaemonError::QuarantineRejected(format!(
            "manifest min_schema_version {} is below current schema version {}",
            manifest.min_schema_version, options.current_schema_version
        )));
    }
    if manifest.targets.len() != KNOWN_TARGETS.len()
        || !KNOWN_TARGETS
            .iter()
            .all(|known| manifest.targets.contains_key(*known))
    {
        return Err(DaemonError::QuarantineRejected(format!(
            "manifest targets must contain exactly {:?}, got {:?}",
            KNOWN_TARGETS,
            manifest.targets.keys().collect::<Vec<_>>()
        )));
    }
    let max_size = options.max_artifact_bytes.min(MAX_ARTIFACT_SIZE_BYTES);
    for (target_name, artifact) in &manifest.targets {
        if !KNOWN_TARGETS.contains(&target_name.as_str()) {
            return Err(DaemonError::QuarantineRejected(format!(
                "manifest contains unknown target {target_name:?}"
            )));
        }
        validate_update_url(&artifact.url, options.allow_http_loopback).map_err(|err| {
            DaemonError::QuarantineRejected(format!("targets.{target_name}.url invalid: {err}"))
        })?;
        if !is_lowercase_hex(&artifact.sha256, 64) {
            return Err(DaemonError::QuarantineRejected(format!(
                "targets.{target_name}.sha256 must be 64 lowercase hex chars"
            )));
        }
        if artifact.size_bytes == 0 || artifact.size_bytes > max_size {
            return Err(DaemonError::QuarantineRejected(format!(
                "targets.{target_name}.size_bytes {} out of allowed range 1..={max_size}",
                artifact.size_bytes
            )));
        }
    }

    let Some(artifact) = manifest.targets.get(options.target).cloned() else {
        return Err(DaemonError::QuarantineRejected(format!(
            "manifest does not provide an artifact for target {:?}",
            options.target
        )));
    };

    let is_newer = match candidate_ver.cmp(&current_ver) {
        Ordering::Less => {
            return Err(DaemonError::QuarantineRejected(format!(
                "downgrade rejected: candidate {} is older than current {}",
                manifest.version, options.current_version
            )));
        }
        Ordering::Equal => {
            if !options.allow_same_version {
                return Err(DaemonError::QuarantineRejected(format!(
                    "candidate version {} is not newer than current {}",
                    manifest.version, options.current_version
                )));
            }
            false
        }
        Ordering::Greater => true,
    };

    Ok(VerifiedManifest {
        manifest,
        target: options.target.to_owned(),
        artifact,
        is_newer,
    })
}

/// Strict deserializer that rejects duplicate JSON keys, unknown keys, and missing keys
/// at every object level so canonical re-serialization can never diverge from parsed fields.
struct StrictTargetArtifact(TargetArtifact);

impl<'de> Deserialize<'de> for StrictTargetArtifact {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TargetVisitor;

        impl<'de> Visitor<'de> for TargetVisitor {
            type Value = StrictTargetArtifact;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a target artifact JSON object with url, sha256, size_bytes")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut url: Option<String> = None;
                let mut sha256: Option<String> = None;
                let mut size_bytes: Option<u64> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "url" => {
                            if url.is_some() {
                                return Err(de::Error::duplicate_field("url"));
                            }
                            url = Some(map.next_value()?);
                        }
                        "sha256" => {
                            if sha256.is_some() {
                                return Err(de::Error::duplicate_field("sha256"));
                            }
                            sha256 = Some(map.next_value()?);
                        }
                        "size_bytes" => {
                            if size_bytes.is_some() {
                                return Err(de::Error::duplicate_field("size_bytes"));
                            }
                            size_bytes = Some(map.next_value()?);
                        }
                        other => {
                            return Err(de::Error::unknown_field(
                                other,
                                &["url", "sha256", "size_bytes"],
                            ));
                        }
                    }
                }

                Ok(StrictTargetArtifact(TargetArtifact {
                    url: url.ok_or_else(|| de::Error::missing_field("url"))?,
                    sha256: sha256.ok_or_else(|| de::Error::missing_field("sha256"))?,
                    size_bytes: size_bytes.ok_or_else(|| de::Error::missing_field("size_bytes"))?,
                }))
            }
        }

        deserializer.deserialize_map(TargetVisitor)
    }
}

struct StrictTargetsMap(BTreeMap<String, TargetArtifact>);

impl<'de> Deserialize<'de> for StrictTargetsMap {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct TargetsVisitor;

        impl<'de> Visitor<'de> for TargetsVisitor {
            type Value = StrictTargetsMap;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a targets map with unique target keys")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut targets = BTreeMap::new();
                while let Some(key) = map.next_key::<String>()? {
                    let value: StrictTargetArtifact = map.next_value()?;
                    if targets.insert(key.clone(), value.0).is_some() {
                        return Err(de::Error::custom(format!("duplicate target key: {key}")));
                    }
                }
                Ok(StrictTargetsMap(targets))
            }
        }

        deserializer.deserialize_map(TargetsVisitor)
    }
}

struct StrictSignedManifest {
    version: String,
    source_sha: String,
    min_schema_version: u32,
    targets: BTreeMap<String, TargetArtifact>,
    changelog: String,
    ed25519_sig: String,
}

impl<'de> Deserialize<'de> for StrictSignedManifest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        const FIELDS: &[&str] = &[
            "version",
            "source_sha",
            "min_schema_version",
            "targets",
            "changelog",
            "ed25519_sig",
        ];

        struct ManifestVisitor;

        impl<'de> Visitor<'de> for ManifestVisitor {
            type Value = StrictSignedManifest;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a signed release manifest JSON object")
            }

            fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Self::Value, M::Error> {
                let mut version: Option<String> = None;
                let mut source_sha: Option<String> = None;
                let mut min_schema_version: Option<u32> = None;
                let mut targets: Option<BTreeMap<String, TargetArtifact>> = None;
                let mut changelog: Option<String> = None;
                let mut ed25519_sig: Option<String> = None;

                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "version" => {
                            if version.is_some() {
                                return Err(de::Error::duplicate_field("version"));
                            }
                            version = Some(map.next_value()?);
                        }
                        "source_sha" => {
                            if source_sha.is_some() {
                                return Err(de::Error::duplicate_field("source_sha"));
                            }
                            source_sha = Some(map.next_value()?);
                        }
                        "min_schema_version" => {
                            if min_schema_version.is_some() {
                                return Err(de::Error::duplicate_field("min_schema_version"));
                            }
                            min_schema_version = Some(map.next_value()?);
                        }
                        "targets" => {
                            if targets.is_some() {
                                return Err(de::Error::duplicate_field("targets"));
                            }
                            targets = Some(map.next_value::<StrictTargetsMap>()?.0);
                        }
                        "changelog" => {
                            if changelog.is_some() {
                                return Err(de::Error::duplicate_field("changelog"));
                            }
                            changelog = Some(map.next_value()?);
                        }
                        "ed25519_sig" => {
                            if ed25519_sig.is_some() {
                                return Err(de::Error::duplicate_field("ed25519_sig"));
                            }
                            ed25519_sig = Some(map.next_value()?);
                        }
                        other => return Err(de::Error::unknown_field(other, FIELDS)),
                    }
                }

                Ok(StrictSignedManifest {
                    version: version.ok_or_else(|| de::Error::missing_field("version"))?,
                    source_sha: source_sha.ok_or_else(|| de::Error::missing_field("source_sha"))?,
                    min_schema_version: min_schema_version
                        .ok_or_else(|| de::Error::missing_field("min_schema_version"))?,
                    targets: targets.ok_or_else(|| de::Error::missing_field("targets"))?,
                    changelog: changelog.ok_or_else(|| de::Error::missing_field("changelog"))?,
                    ed25519_sig: ed25519_sig
                        .ok_or_else(|| de::Error::missing_field("ed25519_sig"))?,
                })
            }
        }

        deserializer.deserialize_map(ManifestVisitor)
    }
}

#[cfg(test)]
mod tests {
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
        let raw = String::from_utf8(canonical_unsigned_bytes(&manifest).expect("canonical"))
            .expect("utf8");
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
}
