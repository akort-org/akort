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
from collections import Counter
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
        source = (SCRIPTS / "fake_gh.py").read_text(encoding="utf-8")
        gh.write_text(f"#!{sys.executable} -IS\n{source}", encoding="utf-8")
        gh.chmod(0o755)
        self.env = dict(
            os.environ,
            PATH=f"{self.tmp / 'bin'}{os.pathsep}{os.environ['PATH']}",
            FAKE_GH_ROOT=str(self.gh_root),
            FAKE_GH_REPO=REPOSITORY,
        )
        self.assertEqual(shutil.which("gh", path=self.env["PATH"]), str(gh))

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

    def load_gh_state(self) -> dict:
        path = self.gh_root / "state.json"
        if path.exists():
            return json.loads(path.read_text())
        return {"next_id": 100, "tags": {}, "tag_objects": {}, "releases": [], "latest_id": None, "faults": {}}

    def save_gh_state(self, state: dict) -> None:
        (self.gh_root / "state.json").write_text(json.dumps(state))

    def set_tag(self, version: str = VERSION, sha: str = SHA, annotated: bool = False) -> None:
        state = self.load_gh_state()
        if annotated:
            tag_sha = "c" * 40
            state["tags"][f"v{version}"] = {"type": "tag", "sha": tag_sha}
            state["tag_objects"][tag_sha] = {"object": {"type": "commit", "sha": sha}}
        else:
            state["tags"][f"v{version}"] = {"type": "commit", "sha": sha}
        self.save_gh_state(state)

    def run_publish(
        self, version: str = VERSION, mode: str = "required", sha: str = SHA
    ) -> subprocess.CompletedProcess:
        (self.gh_root / "calls.jsonl").unlink(missing_ok=True)
        return self.run_script(
            "publish-github.sh", str(self.candidate),
            VERSION=version, APPLE_SIGNING=mode, GITHUB_REF=f"refs/tags/v{version}",
            GITHUB_SHA=sha, GITHUB_REPOSITORY=REPOSITORY,
        )

    def make_candidate_for(self, version: str, mode: str = "required") -> None:
        orig_mode = self.MODE
        self.MODE = mode
        downloaded = self.tmp / f"downloaded-{version}-{mode}"
        for file in inventory.release_files(version, mode):
            path = downloaded / file.artifact / file.source
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(f"content of {file.name}\n")
        packages = downloaded / "browser-extension" / inventory.EXTENSION_PACKAGES_DIR
        records = {}
        for key, name in (
            ("chrome_mv3_zip", f"akort-browser-extension-chrome-mv3-{version}.zip"),
            ("firefox_xpi", f"akort-browser-extension-firefox-{version}.xpi"),
        ):
            path = packages / name
            records[key] = {"sha256": digest(path), "size_bytes": path.stat().st_size}
        (packages / "package-manifest.json").write_text(json.dumps({"artifacts": records}))
        (packages / "native-hosts/linux").mkdir(parents=True, exist_ok=True)
        shutil.rmtree(self.tmp / "artifacts", ignore_errors=True)
        res = self.run_script(
            "assemble_candidate.py", "--version", version, "--source-sha", SHA,
            f"--apple-signing={mode}", "--downloaded", str(downloaded),
            "--output", "artifacts", "--targets-config", "targets.json", "--changelog-file", "changelog.txt",
        )
        self.assertEqual(res.returncode, 0, res.stderr)
        shutil.rmtree(self.candidate, ignore_errors=True)
        self.artifacts = self.candidate / "artifacts"
        shutil.copytree(self.tmp / "artifacts", self.artifacts)
        self.sign((self.tmp / "changelog.txt").read_text(), version=version)
        self.write_checksums()
        self.MODE = orig_mode

    def reset_gh_state(self, **faults: object) -> None:
        self.save_gh_state({"next_id": 100, "tags": {}, "tag_objects": {}, "releases": [], "latest_id": None, "faults": faults})

    def write_calls(self) -> list[list[str]]:
        write_flags = ("-X", "--method", "-f", "-F", "--field", "--raw-field", "--input")
        return [
            c for c in self.gh_calls()
            if c[:2] in (["release", "create"], ["release", "edit"], ["release", "upload"], ["release", "delete"], ["release", "delete-asset"])
            or (c[:1] == ["api"] and any(a in write_flags or a.startswith(write_flags) for a in c[1:]))
        ]

    def test_publishing_leaves_out_the_ipa_and_marks_prereleases(self) -> None:
        self.reset_gh_state(patch_empty_response=True)
        self.set_tag(VERSION)
        res = self.run_publish(VERSION, "required")
        self.assertEqual(res.returncode, 0, res.stderr)
        calls = self.gh_calls()
        (create,) = [c for c in calls if c[:2] == ["release", "create"]]
        self.assertIn("--draft", create)
        self.assertIn("--verify-tag", create)
        self.assertIn("--prerelease=true", create)
        uploaded = {Path(arg).name for arg in create if arg.startswith(str(self.candidate))}
        expected = inventory.release_names(VERSION, "off") | {"release-manifest.json", "artifacts.sha256"}
        self.assertEqual((len(expected), uploaded), (14, expected))
        self.assertNotIn(IPA, uploaded)
        (patch,) = [c for c in calls if "-X" in c and "PATCH" in c]
        self.assertIn("draft=false", patch)
        self.assertIn("prerelease=true", patch)
        self.assertEqual(patch[patch.index("make_latest=false") - 1], "-f")
        self.assertNotIn("unsigned", (self.gh_root / "notes.md").read_text())
        self.assertFalse(any("releases/latest" in " ".join(c) for c in calls))

        self.make_candidate_for("0.1.0", "off")
        self.set_tag("0.1.0", annotated=True)
        res = self.run_publish("0.1.0", "off")
        self.assertEqual(res.returncode, 0, res.stderr)
        calls = self.gh_calls()
        (create,) = [c for c in calls if c[:2] == ["release", "create"]]
        self.assertEqual(
            {Path(arg).name for arg in create if arg.startswith(str(self.candidate))},
            inventory.release_names("0.1.0", "off") | {"release-manifest.json", "artifacts.sha256"},
        )
        (patch,) = [c for c in calls if "-X" in c and "PATCH" in c]
        self.assertIn("prerelease=false", patch)
        self.assertEqual(patch[patch.index("make_latest=true") - 1], "-f")
        notes = (self.gh_root / "notes.md").read_text()
        self.assertIn("macOS binaries are unsigned", notes)
        self.assertIn("keeps that agent's folder", notes)
        self.assertTrue(any("releases/latest" in " ".join(c) for c in calls))

        for empty_answer in (False, True):
            with self.subTest("a file differs after the PATCH", empty_answer=empty_answer):
                self.reset_gh_state(patch_corrupt_asset=True, patch_empty_response=empty_answer)
                self.set_tag("0.1.0")
                self.assert_refused(self.run_publish("0.1.0", "off"), "v0.1.0 is published with other files")

    def test_fake_gh_refuses_boolean_make_latest(self) -> None:
        self.save_gh_state({"next_id": 101, "tags": {}, "tag_objects": {}, "releases": [{"id": 100, "tag_name": "v0.1.0", "draft": True, "prerelease": False, "assets": []}], "latest_id": None, "faults": {}})
        bad = subprocess.run(["gh", "api", "-X", "PATCH", f"repos/{REPOSITORY}/releases/100", "-F", "make_latest=true"], env=self.env, capture_output=True, text=True, timeout=30)
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("make_latest must be a string", bad.stderr)

    def test_interrupted_upload_stays_draft_and_next_run_replaces_it_by_id(self) -> None:
        self.set_tag(VERSION)
        state = self.load_gh_state()
        state["faults"]["stop_after_n"] = 5
        self.save_gh_state(state)
        self.assert_refused(self.run_publish(), "upload interrupted after 5 files")
        state = self.load_gh_state()
        self.assertEqual(len(state["releases"]), 1)
        self.assertTrue(state["releases"][0]["draft"])
        old_id = state["releases"][0]["id"]

        res = self.run_publish()
        self.assertEqual(res.returncode, 0, res.stderr)
        calls = self.gh_calls()
        self.assertTrue(any(c == ["api", "-X", "DELETE", f"repos/{REPOSITORY}/releases/{old_id}"] for c in calls))
        state = self.load_gh_state()
        self.assertIn(f"v{VERSION}", state["tags"])
        self.assertEqual(len(state["releases"]), 1)
        self.assertFalse(state["releases"][0]["draft"])
        self.assertNotEqual(state["releases"][0]["id"], old_id)

    def test_deleted_draft_still_present_stops_before_publish(self) -> None:
        for fault, msg in (("keep_deleted_draft", "multiple releases found"), ("keep_deleted_draft_only", "is still present")):
            with self.subTest(fault=fault):
                self.reset_gh_state(stop_after_n=3)
                self.set_tag(VERSION)
                self.assert_refused(self.run_publish(), "upload interrupted")
                state = self.load_gh_state()
                state["faults"][fault] = True
                self.save_gh_state(state)
                self.assert_refused(self.run_publish(), msg)
                self.assertFalse(any("-X" in c and "PATCH" in c for c in self.gh_calls()))
                self.assertTrue(all(r["draft"] for r in self.load_gh_state()["releases"]))

    def test_draft_becomes_public_before_delete_writes_nothing(self) -> None:
        for corrupt, expect_rc, expect_msg in ((False, 0, ""), (True, 1, "is published with other files")):
            with self.subTest(corrupt=corrupt):
                self.reset_gh_state()
                self.set_tag(VERSION)
                self.assertEqual(self.run_publish().returncode, 0)
                state = self.load_gh_state()
                state["releases"][0]["draft"] = True
                state["faults"]["publish_before_delete"] = {"corrupt_asset": corrupt}
                self.save_gh_state(state)
                res = self.run_publish()
                self.assertEqual(res.returncode, expect_rc, res.stderr)
                if expect_msg:
                    self.assertIn(expect_msg, res.stderr)
                self.assertEqual(self.write_calls(), [])

    def test_draft_asset_mismatches_stay_draft_for_archive_and_sidecar(self) -> None:
        cases = []
        for target, extra in ((f"akort-{VERSION}-linux-x86_64.tar.gz", f"akort-{VERSION}-extra.tar.gz"), ("release-manifest.json", "extra-sidecar.json")):
            for kind, name in (("checksum", target), ("size", target), ("extra", extra), ("missing", target), ("half", target), ("duplicate", target)):
                cases.append((kind, name))
                with self.subTest(target=target, kind=kind):
                    self.reset_gh_state(mutate_created_assets={"kind": kind, "target": name})
                    self.set_tag(VERSION)
                    res = self.run_publish()
                    self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
                    self.assertFalse(any("-X" in c and "PATCH" in c for c in self.gh_calls()))
                    self.assertTrue(self.load_gh_state()["releases"][0]["draft"])
        self.assertEqual(len(set(cases)), 12)

    def test_missing_digest_downloads_once_and_verifies(self) -> None:
        self.reset_gh_state(omit_digest=True)
        self.set_tag(VERSION)
        res = self.run_publish()
        self.assertEqual(res.returncode, 0, res.stderr)
        id_to_name = {a["id"]: a["name"] for a in self.load_gh_state()["releases"][0]["assets"]}
        expected_once = {name: 1 for name in id_to_name.values()}
        calls = self.gh_calls()
        patch_idx = next(i for i, c in enumerate(calls) if "-X" in c and "PATCH" in c)
        for phase in (calls[:patch_idx], calls[patch_idx + 1:]):
            got = [id_to_name[int(a.rsplit("/", 1)[1])] for c in phase for a in c if "/releases/assets/" in a]
            self.assertEqual(Counter(got), expected_once)
        prefix, suffix = "release_assets.py: no digest reported for ", "; downloading once to verify sha256"
        logged = [l[len(prefix):-len(suffix)] for l in res.stderr.splitlines() if l.startswith(prefix) and l.endswith(suffix)]
        self.assertEqual(Counter(logged), {name: 2 for name in expected_once})

        self.reset_gh_state(omit_digest=True, mutate_created_assets={"kind": "checksum", "target": "artifacts.sha256"})
        self.set_tag(VERSION)
        res = self.run_publish()
        self.assert_refused(res, "downloaded asset artifacts.sha256 mismatch")
        self.assertEqual(res.stderr.splitlines().count(f"{prefix}artifacts.sha256{suffix}"), 1)
        self.assertTrue(self.load_gh_state()["releases"][0]["draft"])

    def test_list_failures_and_101_files_over_two_pages(self) -> None:
        for fault in ("error", "bad_json", "bad_page", "page2_error"):
            with self.subTest(list="releases", fault=fault):
                self.reset_gh_state(list_releases=fault)
                self.set_tag(VERSION)
                state = self.load_gh_state()
                if fault == "page2_error":
                    state["releases"] = [{"id": i, "tag_name": f"v0.0.{i}", "draft": False, "prerelease": False, "assets": []} for i in range(100)]
                    self.save_gh_state(state)
                self.assertEqual(self.run_publish().returncode, 1)
                self.assertEqual(self.write_calls(), [])

        self.reset_gh_state()
        self.set_tag(VERSION)
        state = self.load_gh_state()
        state["releases"] = [{"id": 7, "draft": False, "prerelease": False, "assets": []}]
        self.save_gh_state(state)
        self.assert_refused(self.run_publish(), "has no tag_name")
        self.assertEqual(self.write_calls(), [])

        self.reset_gh_state(list_assets="page2_error")
        self.set_tag(VERSION)
        res = self.run_publish()
        self.assertEqual(res.returncode, 1)
        self.assertFalse(any("-X" in c and "PATCH" in c for c in self.gh_calls()))
        self.assertTrue(self.load_gh_state()["releases"][0]["draft"])

        self.reset_gh_state()
        self.set_tag(VERSION)
        self.assertEqual(self.run_publish().returncode, 0)
        for fault in ("error", "bad_json", "bad_page", "page2_error"):
            with self.subTest(list="assets", fault=fault):
                state = self.load_gh_state()
                state["faults"] = {"list_assets": fault}
                self.save_gh_state(state)
                self.assertEqual(self.run_publish().returncode, 1)
                self.assertEqual(self.write_calls(), [])

        state = self.load_gh_state()
        while len(state["releases"][0]["assets"]) < 101:
            i = len(state["releases"][0]["assets"])
            state["releases"][0]["assets"].append({"id": 500 + i, "name": f"extra-{i}", "state": "uploaded", "size": 1, "digest": "sha256:" + "0" * 64, "content_b64": "eA=="})
        state["faults"] = {}
        self.save_gh_state(state)
        expected_extras = sorted(f"extra-{i}" for i in range(14, 101))
        self.assert_refused(self.run_publish(), f"missing [], unexpected {expected_extras!r}")
        self.assertEqual(self.write_calls(), [])

    def test_tag_missing_or_moved_before_step3_and_between_step4_and_5(self) -> None:
        self.assert_refused(self.run_publish(), "HTTP 404")
        self.assertEqual(self.write_calls(), [])

        self.set_tag(VERSION, sha="b" * 40)
        self.assert_refused(self.run_publish(), f"expected {SHA}")
        self.assertEqual(self.write_calls(), [])

        for action in ({"op": "delete", "tag": f"v{VERSION}"}, {"op": "move", "tag": f"v{VERSION}", "sha": "b" * 40}):
            with self.subTest(action=action["op"]):
                self.reset_gh_state(tag_after_assets=action)
                self.set_tag(VERSION)
                self.assertEqual(self.run_publish().returncode, 1)
                self.assertFalse(any("-X" in c and "PATCH" in c for c in self.gh_calls()))
                self.assertTrue(self.load_gh_state()["releases"][0]["draft"])

    def test_two_releases_with_tag_stops_and_names_both_ids(self) -> None:
        self.set_tag(VERSION)
        state = self.load_gh_state()
        state["releases"] = [
            {"id": 11, "tag_name": f"v{VERSION}", "draft": True, "prerelease": True, "assets": []},
            {"id": 22, "tag_name": f"v{VERSION}", "draft": False, "prerelease": True, "assets": []},
        ]
        self.save_gh_state(state)
        res = self.run_publish()
        self.assert_refused(res, "11")
        self.assertIn("22", res.stderr)
        self.assertEqual(self.write_calls(), [])

    def test_idempotent_repeat_and_public_conflicts(self) -> None:
        self.make_candidate_for("0.1.0", "required")
        self.set_tag("0.1.0")
        self.assertEqual(self.run_publish("0.1.0").returncode, 0)

        res = self.run_publish("0.1.0")
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertEqual(self.write_calls(), [])

        state = self.load_gh_state()
        state["releases"][0]["prerelease"] = True
        self.save_gh_state(state)
        self.assert_refused(self.run_publish("0.1.0"), "prerelease")
        self.assertEqual(self.write_calls(), [])

        state["releases"][0]["prerelease"] = False
        state["releases"].append({"id": 999, "tag_name": "v0.0.9", "draft": False, "prerelease": False, "assets": []})
        state["latest_id"] = 999
        self.save_gh_state(state)
        self.assert_refused(self.run_publish("0.1.0"), "latest")
        self.assertEqual(self.write_calls(), [])

        state["latest_id"] = state["releases"][0]["id"]
        state["releases"][0]["assets"][0]["digest"] = "sha256:" + ("0" * 64)
        self.save_gh_state(state)
        self.assert_refused(self.run_publish("0.1.0"), "v0.1.0 is published with other files. Publish a new version.")
        self.assertEqual(self.write_calls(), [])

    def test_publish_timeout_after_and_before_effect(self) -> None:
        self.reset_gh_state(patch_timeout_after=True)
        self.set_tag(VERSION)
        res = self.run_publish()
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertFalse(self.load_gh_state()["releases"][0]["draft"])

        self.reset_gh_state(patch_timeout_before=True)
        self.set_tag(VERSION)
        self.assertEqual(self.run_publish().returncode, 1)
        self.assertTrue(self.load_gh_state()["releases"][0]["draft"])

    def test_prerelease_never_latest_and_older_version_does_not_become_latest(self) -> None:
        state = self.load_gh_state()
        state["releases"].append({"id": 8888, "tag_name": "v0.99.0", "draft": True, "prerelease": False, "assets": []})
        self.save_gh_state(state)
        self.make_candidate_for("0.10.0", "off")
        self.set_tag("0.10.0")
        self.assertEqual(self.run_publish("0.10.0", "off").returncode, 0)
        v010_id = self.load_gh_state()["latest_id"]
        self.assertIsNotNone(v010_id)

        self.make_candidate_for("0.9.8", "off")
        self.set_tag("0.9.8")
        self.assertEqual(self.run_publish("0.9.8", "off").returncode, 0)
        self.assertEqual(self.load_gh_state()["latest_id"], v010_id)
        self.assertEqual(self.run_publish("0.9.8", "off").returncode, 0)
        self.assertEqual(self.write_calls(), [])

        self.make_candidate_for("0.11.0-rc.1", "off")
        self.set_tag("0.11.0-rc.1")
        self.assertEqual(self.run_publish("0.11.0-rc.1", "off").returncode, 0)
        self.assertEqual(self.load_gh_state()["latest_id"], v010_id)

        self.make_candidate_for("0.10.1+build-7", "off")
        self.set_tag("0.10.1+build-7")
        self.assertEqual(self.run_publish("0.10.1+build-7", "off").returncode, 0)
        v0101_id = self.load_gh_state()["latest_id"]
        self.assertNotEqual(v0101_id, v010_id)
        # The same version without a build is lower, and publishing it again still agrees with that.
        self.make_candidate_for("0.10.1", "off")
        self.set_tag("0.10.1")
        self.assertEqual(self.run_publish("0.10.1", "off").returncode, 0)
        self.assertEqual(self.load_gh_state()["latest_id"], v0101_id)
        self.assertEqual(self.run_publish("0.10.1", "off").returncode, 0)
        self.assertEqual(self.write_calls(), [])

    def test_a_higher_version_that_appears_meanwhile_stays_latest(self) -> None:
        self.make_candidate_for("0.9.8", "off")
        self.reset_gh_state(release_after_assets="v0.10.0")
        self.set_tag("0.9.8")
        self.assertEqual(self.run_publish("0.9.8", "off").returncode, 0)
        self.assertTrue(any("make_latest=false" in call for call in self.write_calls()))
        self.assertEqual(self.load_gh_state()["latest_id"], 9000)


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
