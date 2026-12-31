#!/usr/bin/env python3
"""Tests from candidate assembly to promotion: inventory, CI gate, verification and publishing."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPTS))
import inventory  # noqa: E402
import manifest as m  # noqa: E402

VERSION = "0.1.0-rc.1"
SHA = "a" * 40
RUN_ID = "4242"
REPOSITORY = "akort-org/akort"
APK = f"akort-{VERSION}-android.apk"
IPA = f"akort-{VERSION}-ios.ipa"

FAKE_GH = f"""#!{sys.executable} -IS
import json, os, shutil, sys
from pathlib import Path
root = Path(os.environ["FAKE_GH_ROOT"])
args = sys.argv[1:]
with (root / "calls.jsonl").open("a") as log:
    log.write(json.dumps(args) + "\\n")
if args[0] == "api":
    name = "runs.json" if "/workflows/" in args[1] else "run.json"
    sys.stdout.write((root / name).read_text())
elif args[:2] == ["run", "download"]:
    if args[args.index("--name") + 1] != "release-candidate":
        sys.exit("no such artifact")
    shutil.copytree(root / "candidate", args[args.index("--dir") + 1])
elif args[:2] == ["release", "view"]:
    sys.exit(0 if (root / "release-exists").exists() else 1)
elif args[0] == "release":
    if "--notes-file" in args:
        shutil.copyfile(args[args.index("--notes-file") + 1], root / "notes.md")
else:
    sys.exit("unexpected gh call")
"""


def digest(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


class FakeGhCase(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="akort-promotion-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.gh_root = self.tmp / "gh"
        (self.tmp / "bin").mkdir()
        self.gh_root.mkdir()
        gh = self.tmp / "bin/gh"
        gh.write_text(FAKE_GH, encoding="utf-8")
        gh.chmod(0o755)
        self.env = dict(
            os.environ,
            PATH=f"{self.tmp / 'bin'}{os.pathsep}{os.environ['PATH']}",
            FAKE_GH_ROOT=str(self.gh_root),
        )

    def run_script(self, name: str, *args: str, **env: str) -> subprocess.CompletedProcess:
        command = ["bash"] if name.endswith(".sh") else [sys.executable]
        return subprocess.run(
            [*command, str(SCRIPTS / name), *args],
            cwd=self.tmp,
            env={**self.env, **env},
            capture_output=True,
            text=True,
            timeout=60,
        )

    def gh_calls(self) -> list[list[str]]:
        log = self.gh_root / "calls.jsonl"
        return [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []

    def assert_refused(self, result: subprocess.CompletedProcess, message: str) -> None:
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn(message, result.stderr)


class InventoryTests(unittest.TestCase):
    COMMON = {
        f"akort-{VERSION}-linux-x86_64.tar.gz",
        f"akort-{VERSION}-linux-aarch64.tar.gz",
        f"akort-{VERSION}-macos-arm64.tar.gz",
        f"akort-{VERSION}-macos-x86_64.tar.gz",
        f"akort-browser-extension-chrome-mv3-{VERSION}.zip",
        f"akort-browser-extension-firefox-{VERSION}.xpi",
        f"akort-browser-extension-{VERSION}-package-manifest.json",
        "coordination-server-amd64.oci.tar",
        "coordination-server-arm64.oci.tar",
        "coordination-portal-amd64.oci.tar",
        "coordination-portal-arm64.oci.tar",
        APK,
    }

    def test_exact_files_for_both_signing_modes(self) -> None:
        self.assertEqual(inventory.release_names(VERSION, "off"), self.COMMON)
        self.assertEqual(inventory.release_names(VERSION, "required"), self.COMMON | {IPA})

    def test_only_the_ipa_stays_off_github(self) -> None:
        hidden = {f.name for f in inventory.release_files(VERSION, "required") if not f.on_github}
        self.assertEqual(hidden, {IPA})

    def test_other_modes_and_bad_versions_are_refused(self) -> None:
        for mode in ("", "Required", "true", "required "):
            with self.subTest(mode=mode), self.assertRaises(inventory.InventoryError):
                inventory.release_files(VERSION, mode)
        with self.assertRaises(inventory.InventoryError):
            inventory.release_files("v1", "off")


class CiGateTests(FakeGhCase):
    def ci_run(self, **changes: object) -> dict:
        return {
            "path": ".github/workflows/ci.yml",
            "head_sha": SHA,
            "event": "push",
            "head_branch": "main",
            "status": "completed",
            "conclusion": "success",
            "run_number": 7,
            "html_url": "https://example.test/run",
            **changes,
        }

    def gate(self, *runs: dict) -> subprocess.CompletedProcess:
        (self.gh_root / "runs.json").write_text(json.dumps({"workflow_runs": list(runs)}))
        return self.run_script("ci_gate.py", "--repository", REPOSITORY, "--sha", SHA)

    def test_green_push_run_on_main_passes(self) -> None:
        older_red = self.ci_run(run_number=6, conclusion="failure")
        result = self.gate(older_red, self.ci_run())
        self.assertEqual(result.returncode, 0, result.stderr)

    def test_everything_else_is_refused(self) -> None:
        cases = {
            "red": (self.ci_run(conclusion="failure"),),
            "cancelled": (self.ci_run(conclusion="cancelled"),),
            "still running": (self.ci_run(status="in_progress", conclusion=None),),
            "newest is red": (self.ci_run(), self.ci_run(run_number=8, conclusion="failure")),
        }
        for name, runs in cases.items():
            with self.subTest(case=name):
                self.assert_refused(self.gate(*runs), "not completed/success")
        for name, runs in {
            "pull request": (self.ci_run(event="pull_request"),),
            "other branch": (self.ci_run(head_branch="topic"),),
            "other commit": (self.ci_run(head_sha="b" * 40),),
            "other workflow": (self.ci_run(path=".github/workflows/release.yml"),),
            "no run": (),
        }.items():
            with self.subTest(case=name):
                self.assert_refused(self.gate(*runs), "no CI push run on main")


class CandidateCase(FakeGhCase):
    MODE = "required"

    def setUp(self) -> None:
        super().setUp()
        from cryptography.hazmat.primitives import serialization
        from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey

        self.key = Ed25519PrivateKey.generate()
        public = self.key.public_key().public_bytes(
            serialization.Encoding.Raw, serialization.PublicFormat.Raw
        )
        self.rust_key = self.tmp / "manifest.rs"
        self.rust_key.write_text(
            f'pub const {m.RUST_PUBKEY_CONST}: &str = "{m.b64url_encode(public)}";\n'
        )
        self.downloaded = self.tmp / "downloaded"
        for file in inventory.release_files(VERSION, self.MODE):
            path = self.downloaded / file.artifact / file.source
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"content of {file.name}\n")
        packages = self.downloaded / "browser-extension" / inventory.EXTENSION_PACKAGES_DIR
        self.package_manifest = packages / "package-manifest.json"
        records = {}
        for key, name in (
            ("chrome_mv3_zip", f"akort-browser-extension-chrome-mv3-{VERSION}.zip"),
            ("firefox_xpi", f"akort-browser-extension-firefox-{VERSION}.xpi"),
        ):
            path = packages / name
            records[key] = {"sha256": digest(path), "size_bytes": path.stat().st_size}
        self.package_manifest.write_text(json.dumps({"artifacts": records}))
        (packages / "native-hosts/linux").mkdir(parents=True)

    def assemble(self, mode: str | None = None) -> subprocess.CompletedProcess:
        shutil.rmtree(self.tmp / "artifacts", ignore_errors=True)
        return self.run_script(
            "assemble_candidate.py",
            "--version", VERSION,
            "--source-sha", SHA,
            f"--apple-signing={self.MODE if mode is None else mode}",
            "--downloaded", "downloaded",
            "--output", "artifacts",
            "--targets-config", "targets.json",
            "--changelog-file", "changelog.txt",
        )

    def make_candidate(self) -> None:
        result = self.assemble()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.candidate = self.gh_root / "candidate"
        self.artifacts = self.candidate / "artifacts"
        shutil.copytree(self.tmp / "artifacts", self.artifacts)
        self.sign((self.tmp / "changelog.txt").read_text())
        self.write_checksums()
        self.run_metadata()

    def sign(self, changelog: str, source_sha: str = SHA, version: str = VERSION) -> None:
        targets = {}
        for target, entry in json.loads((self.tmp / "targets.json").read_text()).items():
            path = self.artifacts / Path(entry["path"]).name
            targets[target] = {
                "url": entry["url"], "sha256": digest(path), "size_bytes": path.stat().st_size
            }
        unsigned = {
            "version": version,
            "source_sha": source_sha,
            "min_schema_version": 1,
            "targets": targets,
            "changelog": changelog,
        }
        (self.candidate / "release-manifest.json").write_text(
            json.dumps(m.sign_manifest(unsigned, self.key))
        )

    def write_checksums(self) -> None:
        lines = [f"{digest(path)}  {path.name}\n" for path in sorted(self.artifacts.iterdir())]
        (self.candidate / "artifacts.sha256").write_text("".join(lines))
        self.certified = digest(self.candidate / "artifacts.sha256")

    def run_metadata(self, **changes: object) -> None:
        run = {
            "id": int(RUN_ID),
            "path": ".github/workflows/release.yml@refs/tags/v" + VERSION,
            "head_sha": SHA,
            "status": "completed",
            "conclusion": "success",
            **changes,
        }
        (self.gh_root / "run.json").write_text(json.dumps(run))

    def verify(self, **changes: str) -> subprocess.CompletedProcess:
        shutil.rmtree(self.tmp / "candidate", ignore_errors=True)
        options = {
            "repository": REPOSITORY,
            "ref": f"refs/tags/v{VERSION}",
            "checkout-sha": SHA,
            "version": VERSION,
            "min-schema-version": "1",
            "apple-signing": self.MODE,
            "run-id": RUN_ID,
            "source-sha": SHA,
            "artifacts-sha256": self.certified,
            "pubkey-from-rust": str(self.rust_key),
            "dir": "candidate",
            **{name.replace("_", "-"): value for name, value in changes.items()},
        }
        return self.run_script(
            "verify_candidate.py", *(f"--{name}={value}" for name, value in options.items())
        )

    def assert_accepted(self) -> None:
        result = self.verify()
        self.assertEqual(result.returncode, 0, result.stderr)


class AssemblyTests(CandidateCase):
    def test_missing_unexpected_and_empty_files_are_refused(self) -> None:
        apk = self.downloaded / "mobile-android" / APK
        content = apk.read_text()
        apk.unlink()
        self.assert_refused(self.assemble(), "inventory mismatch")
        apk.write_text("")
        self.assert_refused(self.assemble(), "is empty")
        apk.write_text(content)
        extra = self.downloaded / "mobile-android/extra.apk"
        extra.write_text("x")
        self.assert_refused(self.assemble(), "extra.apk")
        extra.unlink()
        (self.downloaded / "mobile-android-libs").mkdir()
        self.assert_refused(self.assemble(), "mobile-android-libs")

    def test_wrong_signing_mode_is_refused(self) -> None:
        self.assert_refused(self.assemble("off"), "mobile-ios")
        self.assert_refused(self.assemble(""), "must be `required` or `off`")

    def test_extension_that_differs_from_its_package_manifest_is_refused(self) -> None:
        bundle = self.package_manifest.parent / f"akort-browser-extension-firefox-{VERSION}.xpi"
        bundle.write_text("altered")
        self.assert_refused(self.assemble(), "does not match package-manifest.json firefox_xpi")


class PromotionTests(CandidateCase):
    def setUp(self) -> None:
        super().setUp()
        self.make_candidate()

    def test_certified_candidate_is_accepted(self) -> None:
        self.assert_accepted()

    def test_altered_mobile_builds_are_refused(self) -> None:
        for name in (APK, IPA):
            with self.subTest(file=name):
                path = self.artifacts / name
                original = path.read_bytes()
                path.write_bytes(original + b"altered")
                self.assert_refused(self.verify(), f"{name} does not match artifacts.sha256")
                certified = self.certified
                self.write_checksums()
                self.assert_refused(
                    self.verify(artifacts_sha256=certified), "artifacts.sha256 digest mismatch"
                )
                path.write_bytes(original)
                self.write_checksums()
        self.assert_accepted()

    def test_swapped_files_are_refused(self) -> None:
        apk, ipa = self.artifacts / APK, self.artifacts / IPA
        first, second = apk.read_bytes(), ipa.read_bytes()
        apk.write_bytes(second)
        ipa.write_bytes(first)
        self.assert_refused(self.verify(), "does not match artifacts.sha256")

    def test_missing_and_extra_files_are_refused(self) -> None:
        extra = self.artifacts / "extra.bin"
        extra.write_text("x")
        self.assert_refused(self.verify(), "extra.bin")
        self.write_checksums()
        self.assert_refused(self.verify(), "artifacts.sha256: inventory mismatch")
        extra.unlink()
        self.write_checksums()
        (self.artifacts / APK).unlink()
        self.assert_refused(self.verify(), "candidate/artifacts: inventory mismatch")
        self.write_checksums()
        self.assert_refused(self.verify(), "artifacts.sha256: inventory mismatch")

    def test_stray_top_level_file_and_symlink_are_refused(self) -> None:
        (self.candidate / "stray").write_text("x")
        self.assert_refused(self.verify(), "candidate: inventory mismatch")
        (self.candidate / "stray").unlink()
        apk = self.artifacts / APK
        apk.rename(self.tmp / "elsewhere.apk")
        apk.symlink_to(self.tmp / "elsewhere.apk")
        # copytree follows links, so the extracted folder is checked directly.
        with self.assertRaisesRegex(inventory.InventoryError, "not a regular file"):
            inventory.require_exact_files(
                "candidate/artifacts", self.artifacts, inventory.release_names(VERSION, "required")
            )

    def test_other_run_is_refused_before_download(self) -> None:
        for changes in (
            {"id": 1},
            {"path": ".github/workflows/ci.yml"},
            {"head_sha": "b" * 40},
            {"status": "in_progress"},
            {"conclusion": "failure"},
        ):
            with self.subTest(changes=changes):
                self.run_metadata(**changes)
                self.assert_refused(self.verify(), "candidate run metadata mismatch")
        self.assertFalse(any(call[:2] == ["run", "download"] for call in self.gh_calls()))

    def test_other_sha_and_malformed_requests_are_refused(self) -> None:
        other = "b" * 40
        for changes, message in (
            ({"source_sha": other}, "not to the certified commit"),
            ({"checkout_sha": other}, "not to the certified commit"),
            ({"source_sha": other, "checkout_sha": other}, "candidate run metadata mismatch"),
            ({"ref": "refs/heads/main"}, "is not the tag"),
            ({"ref": "refs/tags/v0.1.0"}, "is not the tag"),
            ({"run_id": "42; id"}, "must be numeric"),
            ({"run_id": RUN_ID + "\n"}, "must be numeric"),
            ({"source_sha": SHA.upper()}, "40 lowercase hex"),
            ({"artifacts_sha256": "0" * 63}, "64 lowercase hex"),
            ({"artifacts_sha256": "0" * 64}, "artifacts.sha256 digest mismatch"),
        ):
            with self.subTest(changes=changes):
                self.assert_refused(self.verify(**changes), message)

    def test_wrong_signing_mode_is_an_inventory_mismatch(self) -> None:
        result = self.verify(apple_signing="off")
        self.assert_refused(result, "inventory mismatch")
        self.assertIn(IPA, result.stderr)
        self.assert_refused(self.verify(apple_signing=""), "must be `required` or `off`")

    def test_signed_manifest_must_match(self) -> None:
        changelog = (self.tmp / "changelog.txt").read_text()
        self.sign(changelog, source_sha="b" * 40)
        self.assert_refused(self.verify(), "source_sha")
        self.sign(changelog, version="0.1.0")
        self.assert_refused(self.verify(), "does not match expected")
        self.sign("no records")
        self.assert_refused(self.verify(), "signed changelog does not record")
        self.sign(changelog.replace("sha256=", "sha256=" + "0" * 64 + " was "))
        self.assert_refused(self.verify(), "signed changelog digest mismatch")
        self.sign(changelog)
        self.assert_refused(self.verify(min_schema_version="2"), "min_schema_version")
        path = self.candidate / "release-manifest.json"
        signed = json.loads(path.read_text())
        signed["changelog"] += "altered"
        path.write_text(json.dumps(signed))
        self.assert_refused(self.verify(), "signature verification failed")

    def publish(self, version: str = VERSION, mode: str = "required") -> list[list[str]]:
        (self.gh_root / "calls.jsonl").unlink(missing_ok=True)
        result = self.run_script(
            "publish-github.sh", str(self.candidate),
            VERSION=version, APPLE_SIGNING=mode, GITHUB_REF=f"refs/tags/v{version}", GITHUB_SHA=SHA,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        return [call for call in self.gh_calls() if call[1] != "view"]

    def test_publishing_leaves_out_the_ipa_and_marks_prereleases(self) -> None:
        (create,) = self.publish()
        self.assertEqual(create[:3], ["release", "create", f"v{VERSION}"])
        self.assertIn("--prerelease=true", create)
        uploaded = {Path(arg).name for arg in create if arg.startswith(str(self.candidate))}
        expected = inventory.release_names(VERSION, "off") | {"release-manifest.json", "artifacts.sha256"}
        self.assertEqual(uploaded, expected)
        self.assertNotIn("unsigned", (self.gh_root / "notes.md").read_text())
        (create,) = self.publish("0.1.0", "off")
        self.assertIn("--prerelease=false", create)
        self.assertIn("macOS binaries are unsigned", (self.gh_root / "notes.md").read_text())
        (self.gh_root / "release-exists").touch()
        edit, upload = self.publish()
        self.assertIn("--prerelease=true", edit)
        self.assertEqual(upload[1], "upload")


class UnsignedPromotionTests(CandidateCase):
    MODE = "off"

    def test_candidate_without_ios_is_accepted_only_as_off(self) -> None:
        self.make_candidate()
        self.assert_accepted()
        result = self.verify(apple_signing="required")
        self.assert_refused(result, "inventory mismatch")
        self.assertIn(IPA, result.stderr)


if __name__ == "__main__":
    unittest.main()
