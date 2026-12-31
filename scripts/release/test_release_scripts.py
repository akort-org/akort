#!/usr/bin/env python3
"""Tests for the Akort release tooling: version gate, signed manifest, workflow hygiene."""

from __future__ import annotations

import base64
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
SCRIPTS = REPO_ROOT / "scripts" / "release"
MANIFEST_PY = SCRIPTS / "manifest.py"
CHECK_VERSIONS = SCRIPTS / "check-versions.sh"
SCHEMA_VERSION = SCRIPTS / "schema-version.sh"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "release.yml"
CI_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"

sys.path.insert(0, str(SCRIPTS))
import manifest as m  # noqa: E402


def run(cmd: list[str], cwd: Path | None = None, env: dict | None = None) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True)


class VersionGateTests(unittest.TestCase):
    def test_real_checkout_reports_expected_pre_1_0_0_gaps(self) -> None:
        result = run(["bash", str(CHECK_VERSIONS)])
        combined = result.stdout + result.stderr
        cargo = (REPO_ROOT / "Cargo.toml").read_text(encoding="utf-8")
        version = re.search(r'\[workspace\.package\][^\[]*?version\s*=\s*"([^"]+)"', cargo, re.S).group(1)
        self.assertIn(f"baseline Cargo.toml workspace.package.version = {version}", result.stdout)
        expected = []
        if "MARKETING_VERSION" not in (REPO_ROOT / "apps/mobile-ios/Project.yml").read_text(encoding="utf-8"):
            expected.append("apps/mobile-ios/Project.yml: marketing version")
        if not (REPO_ROOT / "apps/browser-extension/package.json").is_file():
            expected.append("required file missing: apps/browser-extension/package.json")
        nix_text = (REPO_ROOT / "nix/package.nix").read_text(encoding="utf-8")
        if '"akort-browser-host"' not in nix_text:
            expected.append("cargoBuildFlags is missing shipped binary 'akort-browser-host'")
        if '"akort-shim"' not in nix_text:
            expected.append("cargoBuildFlags is missing shipped binary 'akort-shim'")
        if expected:
            self.assertNotEqual(result.returncode, 0)
            for needle in expected:
                self.assertIn(needle, combined)
            self.assertEqual(combined.count("check-versions: FAIL:"), len(expected), combined)
        else:
            self.assertEqual(result.returncode, 0, combined)
            self.assertIn("PASS", result.stdout)

    def make_fixture(self) -> Path:
        root = Path(tempfile.mkdtemp(prefix="akort-check-versions-"))
        self.addCleanup(shutil.rmtree, root, ignore_errors=True)
        (root / "apps/mobile-android/app").mkdir(parents=True)
        (root / "apps/mobile-ios").mkdir(parents=True)
        (root / "nix").mkdir(parents=True)
        (root / "apps/browser-extension").mkdir(parents=True)
        (root / "apps/coordination-portal").mkdir(parents=True)
        (root / "apps/landing").mkdir(parents=True)
        (root / "apps/coordination-server").mkdir(parents=True)
        (root / "Cargo.toml").write_text(
            '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "1.2.3"\n',
            encoding="utf-8",
        )
        (root / "apps/mobile-android/app/build.gradle.kts").write_text(
            'android {\n    defaultConfig {\n        versionName = "1.2.3"\n    }\n}\n',
            encoding="utf-8",
        )
        (root / "apps/mobile-ios/Project.yml").write_text(
            'settings:\n  base:\n    MARKETING_VERSION: "1.2.3"\n',
            encoding="utf-8",
        )
        (root / "nix/package.nix").write_text(
            '{\n  inherit (cargoToml.workspace.package) version;\n'
            '  cargoBuildFlags = [\n    "-p"\n    "akort-daemon"\n    "--bin"\n    "akortd"\n'
            '    "--bin"\n    "akort-mcp-bridge"\n    "--bin"\n    "akort-desktop"\n'
            '    "--bin"\n    "akort-browser-host"\n    "--bin"\n    "akort-shim"\n  ];\n}\n',
            encoding="utf-8",
        )
        for rel in (
            "apps/browser-extension",
            "apps/coordination-portal",
            "apps/landing",
        ):
            (root / rel / "package.json").write_text('{"version": "1.2.3"}\n', encoding="utf-8")
        (root / "apps/coordination-server/Cargo.toml").write_text(
            '[package]\nname = "coordination-server"\nversion = "1.2.3"\n',
            encoding="utf-8",
        )
        return root

    def test_fixture_passes_strict(self) -> None:
        root = self.make_fixture()
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        self.assertIn("PASS", result.stdout)

    def test_mismatched_cargo_vs_android_fails(self) -> None:
        root = self.make_fixture()
        path = root / "apps/mobile-android/app/build.gradle.kts"
        path.write_text(path.read_text().replace("1.2.3", "1.2.4"), encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("versionName", result.stderr)

    def test_mismatched_ios_fails(self) -> None:
        root = self.make_fixture()
        path = root / "apps/mobile-ios/Project.yml"
        path.write_text(path.read_text().replace("1.2.3", "0.9.0"), encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Project.yml", result.stderr)

    def test_mismatched_nix_literal_fails(self) -> None:
        root = self.make_fixture()
        path = root / "nix/package.nix"
        text = path.read_text().replace(
            "inherit (cargoToml.workspace.package) version;", 'version = "1.2.3";'
        )
        path.write_text(text, encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertEqual(result.returncode, 0, result.stderr)
        path.write_text(text.replace('version = "1.2.3"', 'version = "1.2.9"'), encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nix/package.nix", result.stderr)

    def test_nix_missing_browser_host_bin_fails(self) -> None:
        root = self.make_fixture()
        path = root / "nix/package.nix"
        path.write_text(path.read_text().replace('    "akort-browser-host"\n', ""), encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("akort-browser-host", result.stderr)

    def test_nix_missing_shim_bin_fails(self) -> None:
        root = self.make_fixture()
        path = root / "nix/package.nix"
        path.write_text(path.read_text().replace('    "akort-shim"\n', ""), encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("akort-shim", result.stderr)

    def test_mismatched_browser_extension_fails(self) -> None:
        root = self.make_fixture()
        (root / "apps/browser-extension/package.json").write_text(
            '{"version": "1.2.2"}\n', encoding="utf-8"
        )
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("browser-extension", result.stderr)

    def test_missing_browser_extension_fails_closed(self) -> None:
        root = self.make_fixture()
        shutil.rmtree(root / "apps/browser-extension")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("apps/browser-extension/package.json", result.stderr)
        self.assertNotIn("SKIP", result.stdout)

    def test_missing_ios_marketing_version_fails_closed(self) -> None:
        root = self.make_fixture()
        (root / "apps/mobile-ios/Project.yml").write_text("name: Akort\nsettings: {}\n", encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("marketing version", result.stderr)

    def test_prerelease_suffix_compares_ios_without_suffix(self) -> None:
        root = self.make_fixture()
        for rel in (
            "Cargo.toml",
            "apps/mobile-android/app/build.gradle.kts",
            "apps/browser-extension/package.json",
            "apps/coordination-portal/package.json",
            "apps/landing/package.json",
            "apps/coordination-server/Cargo.toml",
        ):
            p = root / rel
            p.write_text(p.read_text(encoding="utf-8").replace("1.2.3", "0.1.0-rc.1"), encoding="utf-8")
        ios = root / "apps/mobile-ios/Project.yml"
        ios.write_text('settings:\n  base:\n    MARKETING_VERSION: "0.1.0"\n', encoding="utf-8")
        result = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        ios.write_text('settings:\n  base:\n    MARKETING_VERSION: "0.1.0-rc.1"\n', encoding="utf-8")
        bad_suffix = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(bad_suffix.returncode, 0)
        self.assertIn("Project.yml", bad_suffix.stderr)
        ios.write_text('settings:\n  base:\n    MARKETING_VERSION: "0.2.0"\n', encoding="utf-8")
        bad_ver = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertNotEqual(bad_ver.returncode, 0)
        self.assertIn("Project.yml", bad_ver.stderr)

    def test_require_release_key_validates_embedded_key(self) -> None:
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        root = self.make_fixture()
        # Without --require-release-key, missing manifest.rs still passes.
        ok_default = run(["bash", str(CHECK_VERSIONS), "--root", str(root)])
        self.assertEqual(ok_default.returncode, 0, ok_default.stderr + ok_default.stdout)
        # With --require-release-key, missing manifest.rs fails.
        missing = run(["bash", str(CHECK_VERSIONS), "--root", str(root), "--require-release-key"])
        self.assertNotEqual(missing.returncode, 0)
        manifest_rs = root / "daemon/updater/src/updater/manifest.rs"
        manifest_rs.parent.mkdir(parents=True)
        for label, value in (
            ("empty", ""),
            ("short", "AAAA"),
            ("standard_b64", "A" * 41 + "+/"),
            ("zeros", m.b64url_encode(b"\x00" * 32)),
        ):
            with self.subTest(case=label):
                manifest_rs.write_text(
                    f'pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "{value}";\n',
                    encoding="utf-8",
                )
                bad = run(["bash", str(CHECK_VERSIONS), "--root", str(root), "--require-release-key"])
                self.assertNotEqual(bad.returncode, 0)
        pub_raw = Ed25519PrivateKey.generate().public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        manifest_rs.write_text(
            f'pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "{m.b64url_encode(pub_raw)}";\n',
            encoding="utf-8",
        )
        good = run(["bash", str(CHECK_VERSIONS), "--root", str(root), "--require-release-key"])
        self.assertEqual(good.returncode, 0, good.stderr + good.stdout)

    def test_schema_version_reads_highest_migration(self) -> None:
        result = run(["bash", str(SCHEMA_VERSION)])
        self.assertEqual(result.returncode, 0, result.stderr)
        latest = sorted((REPO_ROOT / "daemon/kernel/migrations").glob("[0-9]*_*.sql"))[-1]
        self.assertEqual(int(result.stdout.strip()), int(latest.name[:4]))


class ManifestCryptoTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        cls.key = Ed25519PrivateKey.generate()
        cls.pub_raw = cls.key.public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        cls.pub_b64 = m.b64url_encode(cls.pub_raw)
        cls.other_key = Ed25519PrivateKey.generate()
        cls.seed_raw = cls.key.private_bytes(
            serialization.Encoding.Raw,
            serialization.PrivateFormat.Raw,
            serialization.NoEncryption(),
        )

    def sample_manifest(self) -> dict:
        return {
            "version": "1.0.0",
            "source_sha": "a" * 40,
            "min_schema_version": 12,
            "targets": {
                target: {
                    "url": f"https://github.com/akort-org/akort/releases/download/v1.0.0/akort-{target}-1.0.0.tar.gz",
                    "sha256": "b" * 64,
                    "size_bytes": 1024,
                }
                for target in m.TARGETS
            },
            "changelog": "release notes \u2014 with unicode",
        }

    def test_sign_and_verify_roundtrip_is_raw_dalek_compatible(self) -> None:
        signed = m.sign_manifest(self.sample_manifest(), self.key)
        sig = m.b64url_decode_strict(signed["ed25519_sig"])
        self.assertEqual(len(sig), 64)
        self.assertNotIn("=", signed["ed25519_sig"])
        # Verify with cryptography directly over canonical UTF-8 bytes of the unsigned object.
        payload = m.unsigned_payload(signed)
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

        Ed25519PublicKey.from_public_bytes(self.pub_raw).verify(sig, payload)
        m.verify_manifest(signed, self.pub_raw)

    def test_canonical_json_is_sorted_compact_utf8(self) -> None:
        manifest = self.sample_manifest()
        raw = m.canonical_bytes(manifest)
        self.assertEqual(raw, json.dumps(manifest, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode("utf-8"))
        self.assertIn("\u2014".encode("utf-8"), raw)
        self.assertEqual(list(json.loads(raw).keys())[0], "changelog")

    def test_tamper_detection_each_field(self) -> None:
        signed = m.sign_manifest(self.sample_manifest(), self.key)
        mutations = {
            "version": lambda d: d.__setitem__("version", "1.0.1"),
            "source_sha": lambda d: d.__setitem__("source_sha", "c" * 40),
            "min_schema_version": lambda d: d.__setitem__("min_schema_version", 11),
            "changelog": lambda d: d.__setitem__("changelog", "changed"),
            "url": lambda d: d["targets"]["linux-x86_64"].__setitem__(
                "url", "https://evil.example/akort-linux-x86_64-1.0.0.tar.gz"
            ),
            "sha256": lambda d: d["targets"]["macos-arm64"].__setitem__("sha256", "d" * 64),
            "size_bytes": lambda d: d["targets"]["macos-x86_64"].__setitem__("size_bytes", 1025),
            "sig": lambda d: d.__setitem__("ed25519_sig", ("A" if d["ed25519_sig"][0] != "A" else "B") + d["ed25519_sig"][1:]),
        }
        for name, mutate in mutations.items():
            with self.subTest(field=name):
                tampered = json.loads(json.dumps(signed))
                mutate(tampered)
                with self.assertRaises(m.ManifestError):
                    m.verify_manifest(tampered, self.pub_raw)

    def test_wrong_key_rejected(self) -> None:
        signed = m.sign_manifest(self.sample_manifest(), self.key)
        from cryptography.hazmat.primitives import serialization

        wrong_pub = self.other_key.public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        with self.assertRaises(m.ManifestError):
            m.verify_manifest(signed, wrong_pub)

    def test_missing_signature_and_extra_keys_rejected(self) -> None:
        unsigned = self.sample_manifest()
        with self.assertRaises(m.ManifestError):
            m.verify_manifest(unsigned, self.pub_raw)
        signed = m.sign_manifest(unsigned, self.key)
        signed["extra"] = True
        with self.assertRaises(m.ManifestError):
            m.verify_manifest(signed, self.pub_raw)

    def test_validation_rejects_bad_inputs(self) -> None:
        cases = [
            ("version", lambda d: d.__setitem__("version", "v1")),
            ("source_sha", lambda d: d.__setitem__("source_sha", "xyz")),
            ("missing_target", lambda d: d["targets"].pop("macos-x86_64")),
            ("http_url", lambda d: d["targets"]["linux-x86_64"].__setitem__("url", "http://example.com/a")),
            ("bad_sha", lambda d: d["targets"]["linux-x86_64"].__setitem__("sha256", "ABC")),
            ("negative_size", lambda d: d["targets"]["linux-x86_64"].__setitem__("size_bytes", -1)),
            ("min_schema", lambda d: d.__setitem__("min_schema_version", 0)),
        ]
        for name, mutate in cases:
            with self.subTest(case=name):
                manifest = self.sample_manifest()
                mutate(manifest)
                with self.assertRaises(m.ManifestError):
                    m.validate_unsigned_manifest(manifest)

    def test_manifest_still_listing_windows_is_refused(self) -> None:
        manifest = self.sample_manifest()
        manifest["targets"]["windows-x86_64"] = dict(manifest["targets"]["linux-x86_64"])
        with self.assertRaisesRegex(m.ManifestError, "targets must be exactly"):
            m.validate_unsigned_manifest(manifest)
        # Signed by hand, because sign_manifest already refuses it.
        signature = self.key.sign(m.canonical_bytes(manifest))
        signed = {**manifest, "ed25519_sig": m.b64url_encode(signature)}
        with self.assertRaisesRegex(m.ManifestError, "targets must be exactly"):
            m.verify_manifest(signed, self.pub_raw)

    def test_rust_pubkey_extraction(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "manifest.rs"
            path.write_text(
                f'pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "{self.pub_b64}";\n',
                encoding="utf-8",
            )
            self.assertEqual(m.load_public_key_from_rust(path), self.pub_raw)
            path.write_text("// empty\n", encoding="utf-8")
            with self.assertRaises(m.ManifestError):
                m.load_public_key_from_rust(path)
            path.write_text(
                'pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "REPLACE_WITH_KEY";\n',
                encoding="utf-8",
            )
            with self.assertRaises(m.ManifestError):
                m.load_public_key_from_rust(path)
            zeros = m.b64url_encode(b"\x00" * 32)
            path.write_text(
                f'pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "{zeros}";\n',
                encoding="utf-8",
            )
            with self.assertRaises(m.ManifestError):
                m.load_public_key_from_rust(path)
            with self.assertRaises(m.ManifestError):
                m.load_public_key_from_rust(Path(tmp) / "missing.rs")

    def test_decode_key_accepts_hex_and_rejects_garbage(self) -> None:
        self.assertEqual(m.parse_public_key(self.pub_raw.hex()), self.pub_raw)
        self.assertEqual(m.parse_public_key(self.pub_b64), self.pub_raw)
        with self.assertRaises(m.ManifestError):
            m.parse_public_key("not*a*key")
        with self.assertRaises(m.ManifestError):
            m.parse_public_key("AAAA")


class ManifestCliTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="akort-manifest-cli-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        self.key = Ed25519PrivateKey.generate()
        self.seed_b64 = m.b64url_encode(
            self.key.private_bytes(
                serialization.Encoding.Raw,
                serialization.PrivateFormat.Raw,
                serialization.NoEncryption(),
            )
        )
        self.pub_b64 = m.b64url_encode(
            self.key.public_key().public_bytes(
                serialization.Encoding.Raw, serialization.PublicFormat.Raw
            )
        )
        self.artifacts = self.tmp / "artifacts"
        self.artifacts.mkdir()
        self.targets = {}
        for target in m.TARGETS:
            name = f"akort-1.0.0-{target}.tar.gz"
            (self.artifacts / name).write_bytes(f"artifact-{target}".encode())
            self.targets[target] = {
                "path": str(self.artifacts / name),
                "url": f"https://github.com/akort-org/akort/releases/download/v1.0.0/{name}",
            }
        self.config = self.tmp / "targets.json"
        self.config.write_text(json.dumps(self.targets), encoding="utf-8")
        self.rust_file = self.tmp / "manifest.rs"
        self.rust_file.write_text(
            f'pub const RELEASE_SIGNING_PUBLIC_KEY_B64URL: &str = "{self.pub_b64}";\n',
            encoding="utf-8",
        )

    def cli(self, *args: str, env: dict | None = None) -> subprocess.CompletedProcess:
        return run([sys.executable, str(MANIFEST_PY), *args], env=env)

    def build_and_sign(self) -> Path:
        unsigned = self.tmp / "unsigned.json"
        built = self.cli(
            "build",
            "--version", "1.0.0",
            "--source-sha", "e" * 40,
            "--min-schema-version", "12",
            "--changelog", "notes",
            "--targets-config", str(self.config),
            "--output", str(unsigned),
        )
        self.assertEqual(built.returncode, 0, built.stderr)
        signed = self.tmp / "release-manifest.json"
        env = dict(os.environ, AKORT_RELEASE_SIGNING_KEY=self.seed_b64)
        result = self.cli(
            "sign",
            "--manifest", str(unsigned),
            "--pubkey-from-rust", str(self.rust_file),
            "--output", str(signed),
            env=env,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return signed

    def test_build_sign_verify_and_artifact_check(self) -> None:
        signed_path = self.build_and_sign()
        verified = self.cli(
            "verify",
            "--manifest", str(signed_path),
            "--pubkey-from-rust", str(self.rust_file),
            "--verify-files", str(self.artifacts),
            "--expect-version", "1.0.0",
            "--expect-source-sha", "e" * 40,
            "--min-schema-version", "12",
        )
        self.assertEqual(verified.returncode, 0, verified.stderr)
        self.assertIn("manifest verified", verified.stdout)

    def test_verify_fails_closed_on_tampered_manifest_file(self) -> None:
        signed_path = self.build_and_sign()
        data = json.loads(signed_path.read_text(encoding="utf-8"))
        data["targets"]["linux-x86_64"]["size_bytes"] += 1
        signed_path.write_text(json.dumps(data), encoding="utf-8")
        result = self.cli("verify", "--manifest", str(signed_path), "--pubkey-from-rust", str(self.rust_file))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("verification failed", result.stderr)

    def test_verify_fails_closed_on_artifact_mismatch(self) -> None:
        signed_path = self.build_and_sign()
        (self.artifacts / "akort-1.0.0-macos-arm64.tar.gz").write_bytes(b"tampered")
        result = self.cli(
            "verify", "--manifest", str(signed_path),
            "--pubkey-from-rust", str(self.rust_file),
            "--verify-files", str(self.artifacts),
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("sha256 mismatch", result.stderr)

    def test_verify_requires_explicit_pubkey(self) -> None:
        signed_path = self.build_and_sign()
        result = self.cli("verify", "--manifest", str(signed_path))
        self.assertNotEqual(result.returncode, 0)

    def test_verify_rejects_wrong_embedded_key(self) -> None:
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        signed_path = self.build_and_sign()
        other = Ed25519PrivateKey.generate().public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        result = self.cli("verify", "--manifest", str(signed_path), "--pubkey", m.b64url_encode(other))
        self.assertNotEqual(result.returncode, 0)

    def test_sign_refuses_mismatched_expected_pubkey(self) -> None:
        unsigned = self.tmp / "unsigned.json"
        self.cli(
            "build", "--version", "1.0.0", "--source-sha", "e" * 40,
            "--min-schema-version", "12", "--targets-config", str(self.config),
            "--output", str(unsigned),
        )
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        other = Ed25519PrivateKey.generate().public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        env = dict(os.environ, AKORT_RELEASE_SIGNING_KEY=self.seed_b64)
        result = self.cli(
            "sign", "--manifest", str(unsigned), "--pubkey", m.b64url_encode(other), env=env
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match", result.stderr)

    def test_build_rejects_missing_artifact(self) -> None:
        self.targets["linux-x86_64"]["path"] = str(self.tmp / "missing.tar.gz")
        self.config.write_text(json.dumps(self.targets), encoding="utf-8")
        result = self.cli(
            "build", "--version", "1.0.0", "--source-sha", "e" * 40,
            "--min-schema-version", "12", "--targets-config", str(self.config),
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("artifact missing", result.stderr)

    def test_dry_run_cli(self) -> None:
        out = self.tmp / "dry-run-manifest.json"
        result = self.cli("dry-run", "--version", "1.0.0", "--source-sha", "f" * 40, "--output", str(out))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("dry-run ok", result.stdout)
        self.assertTrue(out.is_file())

    def test_keygen_emits_valid_keypair(self) -> None:
        import stat
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        missing_flag = self.cli("keygen")
        self.assertNotEqual(missing_flag.returncode, 0)

        seed_path = self.tmp / "release.seed"
        result = self.cli("keygen", "--output-seed", str(seed_path))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(seed_path.is_file())
        self.assertEqual(stat.S_IMODE(seed_path.stat().st_mode), 0o600)

        seed_b64 = seed_path.read_text(encoding="utf-8").strip()
        seed_raw = m.b64url_decode_strict(seed_b64)
        self.assertEqual(len(seed_raw), 32)
        pub_b64 = result.stdout.strip()
        pub_raw = m.parse_public_key(pub_b64)
        self.assertEqual(len(pub_raw), 32)
        self.assertNotIn(seed_b64, result.stdout)
        derived_pub = Ed25519PrivateKey.from_private_bytes(seed_raw).public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        self.assertEqual(pub_raw, derived_pub)

        existing = self.cli("keygen", "--output-seed", str(seed_path))
        self.assertNotEqual(existing.returncode, 0)
        self.assertIn("already exists", existing.stderr)
        self.assertEqual(seed_path.read_text(encoding="utf-8").strip(), seed_b64)


class NativeHostInstallerTests(unittest.TestCase):
    def test_dry_run_reads_package_manifest(self) -> None:
        tmp = Path(tempfile.mkdtemp(prefix="akort-native-host-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        packages = tmp / "packages"
        for platform_name in ("linux", "macos", "windows"):
            for browser in ("chrome", "firefox"):
                d = packages / "native-hosts" / platform_name / browser
                d.mkdir(parents=True)
                (d / "dev.akort.browser_host.json").write_text("{}", encoding="utf-8")
        artifact = {"path": "dev.akort.browser_host.json", "sha256": "0" * 64, "size_bytes": 2}
        manifest = {
            "version": "1.0.0",
            "native_host_name": "dev.akort.browser_host",
            "artifacts": {
                "native_hosts": {
                    f"{pl}/{br}": artifact
                    for pl in ("linux", "macos", "windows")
                    for br in ("chrome", "firefox")
                }
            },
            "install_locations": {
                "linux": {"chrome": [{"browser": "chrome", "path": str(tmp / "dest/chrome.json")}], "firefox": []},
                "macos": {"chrome": [], "firefox": []},
                "windows": {"chrome": [{"browser": "chrome", "registry_key": "HKCU\\Software\\Test"}], "firefox": []},
            },
        }
        (packages / "package-manifest.json").write_text(json.dumps(manifest), encoding="utf-8")
        host_bin = tmp / "akort-browser-host"
        host_bin.write_text("#!/bin/sh\n", encoding="utf-8")
        result = run(
            [
                sys.executable,
                str(SCRIPTS / "install-browser-host.py"),
                "--packages-dir",
                str(packages),
                "--host-binary",
                str(host_bin),
                "--platform",
                "linux",
            ]
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("dry run", result.stdout)
        self.assertIn("dest/chrome.json", result.stdout)


class WorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        try:
            import yaml
        except ImportError as exc:  # pragma: no cover
            raise unittest.SkipTest("PyYAML required") from exc
        cls.yaml = yaml
        cls.text = WORKFLOW.read_text(encoding="utf-8")
        cls.doc = yaml.safe_load(cls.text)

    def test_workflow_present_and_parses(self) -> None:
        self.assertIsInstance(self.doc, dict)
        self.assertIn("jobs", self.doc)

    def test_all_actions_pinned_by_full_commit_sha(self) -> None:
        uses = re.findall(r"uses:\s*([^\s#]+)", self.text)
        self.assertTrue(uses)
        for ref in uses:
            if ref.startswith("./"):
                continue
            with self.subTest(ref=ref):
                self.assertRegex(ref, r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[^@]+)?@[0-9a-f]{40}$")

    def test_minimal_permissions_and_candidate_only_triggers(self) -> None:
        self.assertIn("permissions:", self.text)
        on = self.doc.get("on") or self.doc.get(True)
        self.assertIn("workflow_dispatch", on)
        self.assertIn("push", on)
        self.assertIn("tags", on["push"])
        # No publish/push-to-main side effects on arbitrary branch pushes.
        self.assertIn("candidate", json.dumps(self.doc).lower())
        self.assertEqual(self.doc.get("permissions"), {"contents": "read"})
        for name, job in self.doc["jobs"].items():
            if "permissions" in job:
                for scope, level in job["permissions"].items():
                    self.assertIn(level, ("read", "write", "none"), f"{name}:{scope}")
                    if level == "write":
                        allowed = ("id-token", "attestations")
                        if name == "publish-candidate":
                            allowed += ("contents",)
                        self.assertIn(scope, allowed, f"{name}:{scope}")

    def test_required_jobs_targets_and_gates(self) -> None:
        serialized = json.dumps(self.doc)
        for needle in (
            "scripts/release/check-versions.sh",
            "akortd",
            "akort-desktop",
            "akort-mcp-bridge",
            "akort-browser-host",
            "linux-x86_64",
            "linux-aarch64",
            "macos-arm64",
            "macos-x86_64",
            "windows-x86_64",
            "coordination-server",
            "coordination-portal",
            "npm run package",
            "release-manifest.json",
            "attest-build-provenance",
            "AKORT_RELEASE_SIGNING_KEY",
            "daemon/updater/src/updater/manifest.rs",
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, serialized)
        jobs = self.doc["jobs"]
        self.assertTrue(any("check-versions" in name for name in jobs))

    def test_no_unpinned_pip_or_curl_pipes(self) -> None:
        self.assertNotRegex(self.text, r"curl[^\n|]*\|\s*(ba)?sh")

    def test_actionlint_if_installed(self) -> None:
        exe = shutil.which("actionlint")
        if not exe and Path("/tmp/opencode/bin/actionlint").is_file():
            exe = "/tmp/opencode/bin/actionlint"
        if not exe:
            self.skipTest("actionlint not on PATH")
        result = run([exe, str(WORKFLOW), str(CI_WORKFLOW)])
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)

    BUILD_SIGN_JOBS = (
        "build-native",
        "sign-macos",
        "build-windows",
        "mobile",
        "build-oci",
        "package-browser-extension",
        "release-manifest",
    )
    SKIP_ON_RELEASE = "github.event_name != 'workflow_dispatch' || inputs.mode != 'release'"

    def publish_step_text(self) -> str:
        steps = self.doc["jobs"]["publish-candidate"]["steps"]
        return "\n".join(step.get("run", "") for step in steps)

    def test_dispatch_inputs_for_certified_promotion(self) -> None:
        on = self.doc.get("on") or self.doc.get(True)
        inputs = on["workflow_dispatch"]["inputs"]
        self.assertEqual(inputs["mode"]["options"], ["candidate", "release"])
        self.assertEqual(inputs["mode"]["default"], "candidate")
        for name in ("candidate_run_id", "certified_source_sha", "certified_artifacts_sha256"):
            with self.subTest(input=name):
                self.assertIn(name, inputs)
                self.assertEqual(inputs[name]["type"], "string")

    def test_build_and_sign_jobs_skip_in_release_mode(self) -> None:
        jobs = self.doc["jobs"]
        for name in self.BUILD_SIGN_JOBS:
            with self.subTest(job=name):
                self.assertEqual(jobs[name].get("if"), self.SKIP_ON_RELEASE)

    def test_publish_candidate_is_no_rebuild_promotion(self) -> None:
        job = self.doc["jobs"]["publish-candidate"]
        needs = job["needs"] if isinstance(job["needs"], list) else [job["needs"]]
        self.assertEqual(needs, ["check-versions", "signing-mode"])
        for name in self.BUILD_SIGN_JOBS:
            self.assertNotIn(name, needs)
        self.assertEqual(
            job["if"],
            "github.event_name == 'workflow_dispatch' && inputs.mode == 'release' && startsWith(github.ref, 'refs/tags/v')",
        )
        self.assertEqual(
            job["permissions"],
            {"contents": "write", "actions": "read"},
        )
        run_text = self.publish_step_text()
        self.assertNotIn("cargo build", run_text)
        self.assertNotIn("docker build", run_text)
        self.assertNotIn("manifest.py sign", run_text)
        self.assertNotIn("manifest.py build", run_text)

    def test_publish_candidate_never_interpolates_inputs_into_shell(self) -> None:
        for step in self.doc["jobs"]["publish-candidate"]["steps"]:
            self.assertNotRegex(step.get("run", ""), r"\$\{\{")
        verify = next(s for s in self.doc["jobs"]["publish-candidate"]["steps"] if "CANDIDATE_RUN_ID" in s.get("env", {}))
        self.assertEqual(verify["env"]["CANDIDATE_RUN_ID"], "${{ inputs.candidate_run_id }}")
        self.assertEqual(verify["env"]["CERTIFIED_SOURCE_SHA"], "${{ inputs.certified_source_sha }}")
        self.assertEqual(verify["env"]["CERTIFIED_ARTIFACTS_SHA256"], "${{ inputs.certified_artifacts_sha256 }}")

    def test_publish_candidate_verifies_certified_candidate_fail_closed(self) -> None:
        # The rules themselves are exercised in test_candidate_promotion.py.
        run_text = self.publish_step_text()
        for needle in (
            "scripts/release/verify_candidate.py",
            '--ref="$GITHUB_REF"',
            '--checkout-sha="$GITHUB_SHA"',
            '--version="$VERSION"',
            '--min-schema-version="$MIN_SCHEMA"',
            '--run-id="$CANDIDATE_RUN_ID"',
            '--source-sha="$CERTIFIED_SOURCE_SHA"',
            '--artifacts-sha256="$CERTIFIED_ARTIFACTS_SHA256"',
            "--pubkey-from-rust daemon/updater/src/updater/manifest.rs",
            "--dir candidate",
        ):
            with self.subTest(needle=needle):
                self.assertIn(needle, run_text)
        names = [step.get("name") for step in self.doc["jobs"]["publish-candidate"]["steps"]]
        self.assertLess(
            names.index("Verify certified candidate without rebuilding"),
            names.index("Publish candidate artifacts to the tag release"),
        )

    def test_windows_protoc_installed_in_build_windows(self) -> None:
        job = self.doc["jobs"]["build-windows"]
        self.assertIs(job["continue-on-error"], True)
        steps = job["steps"]
        step = next(s for s in steps if s.get("name") == "Install Windows build dependencies")
        self.assertIn("choco install protoc", step["run"])
        self.assertIn("protoc --version", step["run"])
        names = [s.get("name") for s in steps]
        self.assertLess(
            names.index(step["name"]), names.index("Refuse test-only features and build release binaries")
        )

    def test_browser_extension_bundles_are_signed_checksummed_and_promoted(self) -> None:
        # Records, digests and the signed changelog are exercised in test_candidate_promotion.py.
        manifest_text = json.dumps(self.doc["jobs"]["release-manifest"])
        self.assertIn("scripts/release/assemble_candidate.py", manifest_text)
        self.assertIn("--changelog-file dist/release-changelog.txt", manifest_text)
        self.assertIn("LC_ALL=C sha256sum -- * > ../dist/artifacts.sha256", manifest_text)

    def test_release_candidate_artifact_uses_clean_layout(self) -> None:
        steps = self.doc["jobs"]["release-manifest"]["steps"]
        upload = next(s for s in steps if s.get("with", {}).get("name") == "release-candidate")
        self.assertEqual(upload["with"]["path"], "release-candidate")
        stage = next(s for s in steps if s.get("name") == "Stage release candidate directory")["run"]
        for needle in ("release-candidate/artifacts", "GITHUB_STEP_SUMMARY", "GITHUB_RUN_ID", "SOURCE_SHA", "VERSION"):
            with self.subTest(needle=needle):
                self.assertIn(needle, stage)


class CiWorkflowTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        try:
            import yaml
        except ImportError as exc:  # pragma: no cover
            raise unittest.SkipTest("PyYAML required") from exc
        cls.text = CI_WORKFLOW.read_text(encoding="utf-8")
        cls.doc = yaml.safe_load(cls.text)

    def test_all_actions_pinned_by_full_commit_sha(self) -> None:
        uses = re.findall(r"uses:\s*([^\s#]+)", self.text)
        self.assertTrue(uses)
        for ref in uses:
            if ref.startswith("./"):
                continue
            with self.subTest(ref=ref):
                self.assertRegex(ref, r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+(?:/[^@]+)?@[0-9a-f]{40}$")

    def test_browser_extension_job_runs_full_pipeline(self) -> None:
        job = self.doc["jobs"]["browser-extension"]
        self.assertEqual(job["defaults"]["run"]["working-directory"], "apps/browser-extension")
        runs = [step["run"] for step in job["steps"] if "run" in step]
        self.assertEqual(
            runs, ["npm ci", "npm run typecheck", "npm run build", "npm test", "npm run package"]
        )
        node = next(s for s in job["steps"] if s.get("uses", "").startswith("actions/setup-node@"))
        self.assertEqual(node["with"]["cache-dependency-path"], "apps/browser-extension/package-lock.json")
        self.assertEqual(node["with"]["node-version"], "22")
        checkout = next(s for s in job["steps"] if s.get("uses", "").startswith("actions/checkout@"))
        self.assertIs(checkout["with"]["persist-credentials"], False)
        jobs = list(self.doc["jobs"])
        self.assertEqual(jobs.index("browser-extension"), jobs.index("landing") + 1)


class LandingSiteTests(unittest.TestCase):
    LANDING = REPO_ROOT / "apps" / "landing"

    def read(self, rel: str) -> str:
        return (self.LANDING / rel).read_text(encoding="utf-8")

    def test_index_html_has_no_third_party_fonts_or_cdn(self) -> None:
        html = self.read("index.html")
        self.assertNotIn("fonts.googleapis.com", html)
        self.assertNotIn("fonts.gstatic.com", html)
        for tag in re.findall(r"<(?:link|script)\b[^>]*>", html, re.I):
            for url in re.findall(r"""(?:href|src)\s*=\s*["']([^"']+)["']""", tag, re.I):
                with self.subTest(url=url):
                    self.assertNotRegex(url, r"^(?:https?:)?//(?!akort\.dev/)")

    def test_tokens_css_is_self_contained_with_local_fonts(self) -> None:
        css = self.read("src/tokens.css")
        self.assertNotRegex(css, r"https?://")
        for family in ("Inter", "JetBrains Mono"):
            with self.subTest(family=family):
                self.assertRegex(
                    css, r"@font-face\s*\{[^}]*font-family:\s*[\"']?" + re.escape(family) + r"[\"']?\s*;"
                )

    def test_brand_imports_shared_mark_without_inline_svg(self) -> None:
        tsx = self.read("src/Brand.tsx")
        self.assertRegex(tsx, r"import\s+[^;]*brand/mark-accent\.svg")
        self.assertNotIn("<svg", tsx)

    def test_install_content_has_no_stale_platform_claims(self) -> None:
        text = self.read("src/content/install.ts").lower()
        self.assertNotIn("linux only for now", text)
        for claim in (
            "https://akort.dev/install.sh",
            "nix run github:akort-org/akort",
            "latest release for x86_64 or aarch64",
            "latest release for apple silicon or intel",
            "signpath foundation",
        ):
            with self.subTest(claim=claim):
                self.assertIn(claim, text)
        script = self.read("public/install.sh")
        for platform in ("linux-x86_64", "linux-aarch64", "macos-arm64", "macos-x86_64"):
            with self.subTest(platform=platform):
                self.assertIn(f'echo "{platform}"', script)


if __name__ == "__main__":
    unittest.main()
