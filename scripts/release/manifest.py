#!/usr/bin/env python3
"""Build, sign and verify the Akort release manifest (Ed25519 over canonical JSON)."""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import re
import sys
import tempfile
import urllib.parse
from pathlib import Path
from typing import Any

TARGETS = (
    "linux-x86_64",
    "linux-aarch64",
    "macos-arm64",
    "macos-x86_64",
)
MANIFEST_FIELDS = ("version", "source_sha", "min_schema_version", "targets", "changelog")
SIGNATURE_FIELD = "ed25519_sig"
RUST_PUBKEY_CONST = "RELEASE_SIGNING_PUBLIC_KEY_B64URL"
SEMVER_RE = re.compile(r"^[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.-]+)?$")
SHA1_RE = re.compile(r"^[0-9a-f]{40}$")
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
B64URL_RE = re.compile(r"^[A-Za-z0-9_-]+$")
PLACEHOLDER_MARKERS = ("REPLACE", "PLACEHOLDER", "TODO", "CHANGEME", "<", ">")


class ManifestError(Exception):
    pass


def _require_cryptography():
    try:
        from cryptography.exceptions import InvalidSignature
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import (
            Ed25519PrivateKey,
            Ed25519PublicKey,
        )
    except ImportError as exc:  # pragma: no cover - exercised by missing dependency
        raise ManifestError(
            "the 'cryptography' Python package is required (pip install -r scripts/release/requirements.txt)"
        ) from exc
    return InvalidSignature, serialization, Ed25519PrivateKey, Ed25519PublicKey


def b64url_encode(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def b64url_decode_strict(value: str) -> bytes:
    if not B64URL_RE.fullmatch(value):
        raise ManifestError("value is not base64url without padding")
    padded = value + "=" * ((4 - len(value) % 4) % 4)
    try:
        return base64.urlsafe_b64decode(padded.encode("ascii"))
    except Exception as exc:
        raise ManifestError("invalid base64url value") from exc


def decode_key_material(value: str, what: str, expected_sizes: tuple[int, ...]) -> bytes:
    text = value.strip()
    if not text:
        raise ManifestError(f"{what} is empty")
    if text.startswith("-----BEGIN"):
        raw = text.encode("utf-8")
        return raw
    if len(text) == expected_sizes[0] * 2 and re.fullmatch(r"[0-9a-fA-F]+", text):
        raw = bytes.fromhex(text)
    else:
        try:
            raw = b64url_decode_strict(text)
        except ManifestError:
            # Accept standard base64 with padding as a convenience, but not malformed input.
            try:
                padded = text + "=" * ((4 - len(text) % 4) % 4)
                raw = base64.b64decode(padded, validate=True)
            except Exception as exc:
                raise ManifestError(f"{what} is neither base64url/hex nor PEM") from exc
    if len(raw) not in expected_sizes:
        raise ManifestError(
            f"{what} decodes to {len(raw)} bytes; expected one of {sorted(expected_sizes)}"
        )
    return raw


def parse_public_key(value: str) -> bytes:
    raw = decode_key_material(value, "public key", (32,))
    if raw == b"\x00" * 32:
        raise ManifestError("public key is all zeros")
    InvalidSignature, serialization, _, Ed25519PublicKey = _require_cryptography()
    try:
        Ed25519PublicKey.from_public_bytes(raw)
    except Exception as exc:
        raise ManifestError("public key is not a valid Ed25519 verifying key") from exc
    return raw


def load_public_key_from_rust(path: Path) -> bytes:
    if not path.is_file():
        raise ManifestError(f"embedded release public key file not found: {path}")
    source = path.read_text(encoding="utf-8")
    pattern = re.compile(
        r"pub\s+const\s+" + RUST_PUBKEY_CONST + r"\s*:\s*&str\s*=\s*\"([^\"]*)\"\s*;"
    )
    match = pattern.search(source)
    if not match:
        raise ManifestError(f"{path}: const {RUST_PUBKEY_CONST} not found")
    value = match.group(1).strip()
    if not value:
        raise ManifestError(f"{path}: {RUST_PUBKEY_CONST} is empty")
    upper = value.upper()
    if any(marker in upper for marker in PLACEHOLDER_MARKERS):
        raise ManifestError(f"{path}: {RUST_PUBKEY_CONST} still contains a placeholder")
    if len(value) != 43:
        raise ManifestError(
            f"{path}: {RUST_PUBKEY_CONST} must be 43 base64url-no-pad chars for a 32-byte key"
        )
    return parse_public_key(value)


def load_signing_key(value: str, source: str) -> tuple[Any, bytes]:
    _, serialization, Ed25519PrivateKey, _ = _require_cryptography()
    text = value.strip()
    if not text:
        raise ManifestError(f"signing key ({source}) is empty")
    try:
        if text.startswith("-----BEGIN"):
            key = serialization.load_pem_private_key(text.encode("utf-8"), password=None)
            if not isinstance(key, Ed25519PrivateKey):
                raise ManifestError("signing key PEM is not an Ed25519 private key")
            return key, key.public_key().public_bytes(
                serialization.Encoding.Raw, serialization.PublicFormat.Raw
            )
        raw = decode_key_material(text, f"signing key ({source})", (32, 64))
        seed = raw[:32]
        key = Ed25519PrivateKey.from_private_bytes(seed)
        public_raw = key.public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        if len(raw) == 64 and raw[32:] != public_raw:
            raise ManifestError(
                f"signing key ({source}) has a 64-byte keypair whose public half does not match the seed"
            )
        return key, public_raw
    except ManifestError:
        raise
    except Exception as exc:
        raise ManifestError(f"could not parse signing key ({source}): {exc}") from exc


def canonical_bytes(payload: dict[str, Any]) -> bytes:
    return json.dumps(
        payload, sort_keys=True, separators=(",", ":"), ensure_ascii=False
    ).encode("utf-8")


def reject_duplicate_keys(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for key, value in pairs:
        if key in out:
            raise ManifestError(f"duplicate JSON key: {key}")
        out[key] = value
    return out


def load_json_object(path: Path, what: str) -> dict[str, Any]:
    try:
        raw = path.read_text(encoding="utf-8")
    except OSError as exc:
        raise ManifestError(f"cannot read {what} {path}: {exc}") from exc
    try:
        data = json.loads(raw, object_pairs_hook=reject_duplicate_keys)
    except ManifestError:
        raise
    except json.JSONDecodeError as exc:
        raise ManifestError(f"{what} {path} is not valid JSON: {exc}") from exc
    if not isinstance(data, dict):
        raise ManifestError(f"{what} {path} must be a JSON object")
    return data


def sha256_file(path: Path) -> tuple[str, int]:
    digest = hashlib.sha256()
    size = 0
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def validate_version(version: Any) -> str:
    if not isinstance(version, str) or not SEMVER_RE.fullmatch(version):
        raise ManifestError(f"version must be a semantic version string, got {version!r}")
    return version


def validate_source_sha(source_sha: Any) -> str:
    if not isinstance(source_sha, str) or not SHA1_RE.fullmatch(source_sha):
        raise ManifestError(f"source_sha must be 40 lowercase hex chars, got {source_sha!r}")
    return source_sha


def validate_target_record(target: str, record: Any) -> None:
    if not isinstance(record, dict):
        raise ManifestError(f"targets.{target} must be an object")
    expected = {"url", "sha256", "size_bytes"}
    keys = set(record)
    if keys != expected:
        raise ManifestError(
            f"targets.{target} must have exactly keys {sorted(expected)}, got {sorted(keys)}"
        )
    url = record["url"]
    if not isinstance(url, str):
        raise ManifestError(f"targets.{target}.url must be a string")
    parsed = urllib.parse.urlparse(url)
    if parsed.scheme != "https" or not parsed.netloc:
        raise ManifestError(f"targets.{target}.url must be an https URL, got {url!r}")
    digest = record["sha256"]
    if not isinstance(digest, str) or not SHA256_RE.fullmatch(digest):
        raise ManifestError(f"targets.{target}.sha256 must be 64 lowercase hex chars")
    size = record["size_bytes"]
    if isinstance(size, bool) or not isinstance(size, int) or size < 0:
        raise ManifestError(f"targets.{target}.size_bytes must be a non-negative integer")


def validate_unsigned_manifest(manifest: Any) -> dict[str, Any]:
    if not isinstance(manifest, dict):
        raise ManifestError("manifest must be a JSON object")
    keys = set(manifest)
    expected = set(MANIFEST_FIELDS)
    if keys != expected:
        missing = sorted(expected - keys)
        extra = sorted(keys - expected)
        raise ManifestError(f"manifest keys mismatch: missing {missing}, unexpected {extra}")
    validate_version(manifest["version"])
    validate_source_sha(manifest["source_sha"])
    min_schema = manifest["min_schema_version"]
    if isinstance(min_schema, bool) or not isinstance(min_schema, int) or min_schema < 1:
        raise ManifestError("min_schema_version must be a positive integer")
    targets = manifest["targets"]
    if not isinstance(targets, dict):
        raise ManifestError("targets must be an object")
    if set(targets) != set(TARGETS):
        raise ManifestError(
            f"targets must be exactly {sorted(TARGETS)}, got {sorted(targets)}"
        )
    for target in TARGETS:
        validate_target_record(target, targets[target])
    if not isinstance(manifest["changelog"], str):
        raise ManifestError("changelog must be a string")
    return manifest


def unsigned_payload(manifest: dict[str, Any]) -> bytes:
    payload = {key: value for key, value in manifest.items() if key != SIGNATURE_FIELD}
    validate_unsigned_manifest(payload)
    return canonical_bytes(payload)


def sign_manifest(manifest: dict[str, Any], private_key: Any) -> dict[str, Any]:
    payload = unsigned_payload(manifest)
    signature = private_key.sign(payload)
    if len(signature) != 64:
        raise ManifestError(f"unexpected Ed25519 signature length {len(signature)}")
    signed = dict(manifest)
    signed.pop(SIGNATURE_FIELD, None)
    signed[SIGNATURE_FIELD] = b64url_encode(signature)
    return signed


def verify_manifest(manifest: dict[str, Any], public_key_raw: bytes) -> None:
    if not isinstance(manifest, dict):
        raise ManifestError("manifest must be a JSON object")
    if SIGNATURE_FIELD not in manifest:
        raise ManifestError("manifest is missing ed25519_sig")
    keys = set(manifest)
    expected = set(MANIFEST_FIELDS) | {SIGNATURE_FIELD}
    if keys != expected:
        missing = sorted(expected - keys)
        extra = sorted(keys - expected)
        raise ManifestError(f"manifest keys mismatch: missing {missing}, unexpected {extra}")
    signature_text = manifest[SIGNATURE_FIELD]
    if not isinstance(signature_text, str) or not signature_text:
        raise ManifestError("ed25519_sig must be a non-empty string")
    if not B64URL_RE.fullmatch(signature_text):
        raise ManifestError("ed25519_sig must be base64url without padding")
    try:
        signature = b64url_decode_strict(signature_text)
    except ManifestError as exc:
        raise ManifestError(f"invalid ed25519_sig encoding: {exc}") from exc
    if len(signature) != 64:
        raise ManifestError(f"ed25519_sig must decode to 64 bytes, got {len(signature)}")
    payload = unsigned_payload(manifest)
    InvalidSignature, _, _, Ed25519PublicKey = _require_cryptography()
    try:
        verifying_key = Ed25519PublicKey.from_public_bytes(public_key_raw)
        verifying_key.verify(signature, payload)
    except InvalidSignature as exc:
        raise ManifestError("Ed25519 signature verification failed") from exc
    except Exception as exc:
        raise ManifestError(f"Ed25519 verification error: {exc}") from exc


def verify_artifact_files(manifest: dict[str, Any], directory: Path) -> None:
    for target in TARGETS:
        record = manifest["targets"][target]
        name = os.path.basename(urllib.parse.urlparse(record["url"]).path)
        if not name:
            raise ManifestError(f"targets.{target}.url has no filename")
        path = directory / name
        if not path.is_file():
            raise ManifestError(f"artifact file missing for {target}: {path}")
        digest, size = sha256_file(path)
        if digest != record["sha256"]:
            raise ManifestError(
                f"artifact sha256 mismatch for {target}: expected {record['sha256']}, got {digest}"
            )
        if size != record["size_bytes"]:
            raise ManifestError(
                f"artifact size mismatch for {target}: expected {record['size_bytes']}, got {size}"
            )


def cmd_build(args: argparse.Namespace) -> None:
    version = validate_version(args.version)
    source_sha = validate_source_sha(args.source_sha)
    if args.min_schema_version < 1:
        raise ManifestError("--min-schema-version must be positive")
    if args.changelog_file:
        changelog = Path(args.changelog_file).read_text(encoding="utf-8")
    else:
        changelog = args.changelog
    if args.targets_config:
        config = load_json_object(Path(args.targets_config), "targets config")
        if set(config) != set(TARGETS):
            raise ManifestError(
                f"targets config must name exactly {sorted(TARGETS)}, got {sorted(config)}"
            )
        entries = config
    elif args.artifacts_dir:
        base = args.url_base.rstrip("/")
        if not base.startswith("https://"):
            raise ManifestError("--url-base must be an https URL")
        entries = {}
        for target in TARGETS:
            filename = f"akort-{version}-{target}.{args.archive_ext}"
            entries[target] = {
                "path": str(Path(args.artifacts_dir) / filename),
                "url": f"{base}/{filename}",
            }
    else:
        raise ManifestError("either --targets-config or --artifacts-dir is required")

    targets: dict[str, Any] = {}
    for target in TARGETS:
        entry = entries[target]
        if not isinstance(entry, dict) or set(entry) != {"path", "url"}:
            raise ManifestError(
                f"targets config entry for {target} must have exactly 'path' and 'url'"
            )
        artifact_path = Path(entry["path"])
        if not artifact_path.is_file():
            raise ManifestError(f"artifact missing for {target}: {artifact_path}")
        digest, size = sha256_file(artifact_path)
        record = {"url": entry["url"], "sha256": digest, "size_bytes": size}
        validate_target_record(target, record)
        targets[target] = record

    manifest = validate_unsigned_manifest(
        {
            "version": version,
            "source_sha": source_sha,
            "min_schema_version": args.min_schema_version,
            "targets": targets,
            "changelog": changelog,
        }
    )
    output = canonical_bytes(manifest) + b"\n"
    if args.output:
        Path(args.output).write_bytes(output)
    else:
        sys.stdout.buffer.write(output)


def read_signing_key(args: argparse.Namespace) -> tuple[Any, bytes]:
    if args.key_file:
        try:
            material = Path(args.key_file).read_text(encoding="utf-8")
        except OSError as exc:
            raise ManifestError(f"cannot read signing key file {args.key_file}: {exc}") from exc
        source = str(args.key_file)
    else:
        material = os.environ.get(args.key_env, "")
        source = f"env:{args.key_env}"
    return load_signing_key(material, source)


def cmd_sign(args: argparse.Namespace) -> None:
    manifest = load_json_object(Path(args.manifest), "manifest")
    if SIGNATURE_FIELD in manifest:
        manifest.pop(SIGNATURE_FIELD)
    validate_unsigned_manifest(manifest)
    private_key, public_raw = read_signing_key(args)
    if args.pubkey or args.pubkey_from_rust:
        expected_public = resolve_public_key(args)
        if expected_public != public_raw:
            raise ManifestError(
                "signing key does not match the expected release public key"
            )
    signed = sign_manifest(manifest, private_key)
    verify_manifest(signed, public_raw)
    output = canonical_bytes(signed) + b"\n"
    if args.output:
        Path(args.output).write_bytes(output)
    else:
        sys.stdout.buffer.write(output)


def resolve_public_key(args: argparse.Namespace) -> bytes:
    if args.pubkey and args.pubkey_from_rust:
        raise ManifestError("pass only one of --pubkey or --pubkey-from-rust")
    if args.pubkey:
        return parse_public_key(args.pubkey)
    if args.pubkey_from_rust:
        return load_public_key_from_rust(Path(args.pubkey_from_rust))
    raise ManifestError("fail-closed: --pubkey or --pubkey-from-rust is required")


def cmd_verify(args: argparse.Namespace) -> None:
    public_raw = resolve_public_key(args)
    manifest = load_json_object(Path(args.manifest), "manifest")
    verify_manifest(manifest, public_raw)
    if args.expect_version and manifest["version"] != args.expect_version:
        raise ManifestError(
            f"manifest version {manifest['version']} does not match expected {args.expect_version}"
        )
    if args.expect_source_sha and manifest["source_sha"] != args.expect_source_sha:
        raise ManifestError(
            f"manifest source_sha {manifest['source_sha']} does not match expected {args.expect_source_sha}"
        )
    if args.min_schema_version is not None:
        if manifest["min_schema_version"] < args.min_schema_version:
            raise ManifestError(
                f"manifest min_schema_version {manifest['min_schema_version']} is below {args.min_schema_version}"
            )
    if args.verify_files:
        verify_artifact_files(manifest, Path(args.verify_files))
    print(
        f"manifest verified: version={manifest['version']} source_sha={manifest['source_sha']} "
        f"min_schema_version={manifest['min_schema_version']} targets={len(manifest['targets'])}"
    )


def cmd_keygen(args: argparse.Namespace) -> None:
    _, serialization, Ed25519PrivateKey, _ = _require_cryptography()
    private_key = Ed25519PrivateKey.generate()
    seed = private_key.private_bytes(
        serialization.Encoding.Raw,
        serialization.PrivateFormat.Raw,
        serialization.NoEncryption(),
    )
    public_raw = private_key.public_key().public_bytes(
        serialization.Encoding.Raw, serialization.PublicFormat.Raw
    )
    seed_b64url = b64url_encode(seed)
    public_b64url = b64url_encode(public_raw)
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL
    try:
        fd = os.open(args.output_seed, flags, 0o600)
    except FileExistsError as exc:
        raise ManifestError(f"seed file already exists: {args.output_seed}") from exc
    except OSError as exc:
        raise ManifestError(f"cannot create seed file {args.output_seed}: {exc}") from exc
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        handle.write(seed_b64url + "\n")
    print(public_b64url)


def cmd_dry_run(args: argparse.Namespace) -> None:
    _, serialization, Ed25519PrivateKey, _ = _require_cryptography()
    version = validate_version(args.version)
    source_sha = validate_source_sha(args.source_sha)
    if args.key:
        material = Path(args.key).read_text(encoding="utf-8") if Path(args.key).is_file() else args.key
        private_key, public_raw = load_signing_key(material, "--key")
    else:
        private_key = Ed25519PrivateKey.generate()
        public_raw = private_key.public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
    with tempfile.TemporaryDirectory(prefix="akort-release-dry-run-") as tmp:
        root = Path(tmp)
        artifacts = root / "artifacts"
        artifacts.mkdir()
        entries = {}
        for target in TARGETS:
            filename = f"akort-{target}-{version}.tar.gz"
            path = artifacts / filename
            path.write_bytes(f"dry-run artifact for {target} {version}\n".encode("utf-8"))
            entries[target] = {
                "path": str(path),
                "url": f"https://github.com/akort-org/akort/releases/download/v{version}/{filename}",
            }
        config_path = root / "targets.json"
        config_path.write_text(json.dumps(entries), encoding="utf-8")
        unsigned = {
            "version": version,
            "source_sha": source_sha,
            "min_schema_version": args.min_schema_version,
            "targets": {
                target: {
                    "url": entries[target]["url"],
                    "sha256": sha256_file(Path(entries[target]["path"]))[0],
                    "size_bytes": sha256_file(Path(entries[target]["path"]))[1],
                }
                for target in TARGETS
            },
            "changelog": args.changelog,
        }
        signed = sign_manifest(validate_unsigned_manifest(unsigned), private_key)
        verify_manifest(signed, public_raw)
        verify_artifact_files(signed, artifacts)
        # Tamper detection: any field change must fail verification.
        tampered = json.loads(json.dumps(signed))
        tampered["version"] = "9.9.9"
        try:
            verify_manifest(tampered, public_raw)
        except ManifestError:
            pass
        else:
            raise ManifestError("dry-run tamper check unexpectedly verified")
        if args.output:
            Path(args.output).parent.mkdir(parents=True, exist_ok=True)
            Path(args.output).write_bytes(canonical_bytes(signed) + b"\n")
        print(
            f"dry-run ok: built, signed and verified manifest for {version} "
            f"({source_sha[:12]}) across {len(TARGETS)} targets"
        )


def add_pubkey_args(parser: argparse.ArgumentParser) -> None:
    group = parser.add_mutually_exclusive_group(required=True)
    group.add_argument("--pubkey", help="32-byte Ed25519 public key (base64url-no-pad or hex)")
    group.add_argument(
        "--pubkey-from-rust",
        help=f"read {RUST_PUBKEY_CONST} from a Rust source file",
    )


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    build = sub.add_parser("build", help="build an unsigned manifest from artifact files")
    build.add_argument("--version", required=True)
    build.add_argument("--source-sha", required=True)
    build.add_argument("--min-schema-version", type=int, required=True)
    build.add_argument("--changelog", default="")
    build.add_argument("--changelog-file")
    build.add_argument("--targets-config", help="JSON map target -> {path, url}")
    build.add_argument("--artifacts-dir")
    build.add_argument("--url-base")
    build.add_argument("--archive-ext", default="tar.gz")
    build.add_argument("--output")
    build.set_defaults(func=cmd_build)

    sign = sub.add_parser("sign", help="sign an unsigned manifest with Ed25519")
    sign.add_argument("--manifest", required=True)
    sign.add_argument("--key-file")
    sign.add_argument("--key-env", default="AKORT_RELEASE_SIGNING_KEY")
    pub = sign.add_mutually_exclusive_group()
    pub.add_argument("--pubkey")
    pub.add_argument("--pubkey-from-rust")
    sign.add_argument("--output")
    sign.set_defaults(func=cmd_sign)

    verify = sub.add_parser("verify", help="verify a signed manifest fail-closed")
    verify.add_argument("--manifest", required=True)
    add_pubkey_args(verify)
    verify.add_argument("--verify-files", help="directory containing target artifacts")
    verify.add_argument("--expect-version")
    verify.add_argument("--expect-source-sha")
    verify.add_argument("--min-schema-version", type=int)
    verify.set_defaults(func=cmd_verify)

    keygen = sub.add_parser("keygen", help="generate an Ed25519 release keypair")
    keygen.add_argument(
        "--output-seed", required=True, help="write the base64url seed to this file (0600)"
    )
    keygen.set_defaults(func=cmd_keygen)

    dry = sub.add_parser("dry-run", help="build, sign, verify and tamper-test a manifest")
    dry.add_argument("--version", default="0.0.0-dry-run")
    dry.add_argument("--source-sha", default="0" * 40)
    dry.add_argument("--min-schema-version", type=int, default=12)
    dry.add_argument("--changelog", default="dry run manifest")
    dry.add_argument("--key", help="base64url/hex/PEM key or path (default: ephemeral)")
    dry.add_argument("--output")
    dry.set_defaults(func=cmd_dry_run)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        args.func(args)
    except ManifestError as exc:
        print(f"manifest.py: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
