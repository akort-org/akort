#!/usr/bin/env python3
"""Tests for building, smoke-testing, signing and uploading, and for the jobs that do it."""

from __future__ import annotations

import io
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent
WORKFLOW = SCRIPTS.parents[1] / ".github/workflows/release.yml"
sys.path.insert(0, str(SCRIPTS))
import smoke_test  # noqa: E402

SHA = "a" * 40
SECRET = "do-not-print-me"


class ScriptCase(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="akort-builds-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.calls = self.tmp / "calls"
        self.calls.touch()
        self.scratch = self.tmp / "scratch"
        self.scratch.mkdir()
        self.env = {
            "PATH": f"{self.bin}{os.pathsep}{os.environ['PATH']}",
            "CALLS": str(self.calls),
            "TMPDIR": str(self.scratch),
        }

    def fake(self, name: str, body: str) -> None:
        path = self.bin / name
        path.write_text(f'#!/usr/bin/env bash\necho "{name} $*" >> "$CALLS"\n{body}\n')
        path.chmod(0o755)

    def run_script(self, name: str, *args: str, **env: str) -> subprocess.CompletedProcess:
        return subprocess.run(
            ["bash", str(SCRIPTS / name), *args],
            env={**self.env, **env}, capture_output=True, text=True, timeout=60,
        )


class BuildNativeTests(ScriptCase):
    def build(self, tree: str, sha: str = SHA) -> subprocess.CompletedProcess:
        self.calls.write_text("")
        self.fake("cargo", f'[ "$1" != tree ] || printf "%s" "{tree}"')
        return self.run_script("build-native.sh", "some-target", AKORT_SOURCE_SHA=sha)

    def test_only_a_clean_feature_tree_is_built(self) -> None:
        self.assertEqual(self.build("akort-daemon v1 [default]").returncode, 0)
        self.assertIn("cargo build --release --locked --target some-target", self.calls.read_text())
        for tree in ("", "a [test-support]", "a [mesh-test-hooks]", "a [dev-insecure-plaintext]"):
            with self.subTest(tree=tree):
                self.assertEqual(self.build(tree).returncode, 1)
                self.assertNotIn("cargo build", self.calls.read_text())

    def test_missing_source_sha_is_refused(self) -> None:
        self.assertEqual(self.build("akort-daemon v1 [default]", sha="").returncode, 1)


class SignMacosTests(ScriptCase):
    def setUp(self) -> None:
        super().setUp()
        self.folder = self.tmp / "binaries"
        self.folder.mkdir()
        for name in smoke_test.BINARIES:
            (self.folder / name).write_text("binary")
        self.fake("security", """
case "$1" in
  create-keychain) touch "${@: -1}" ;;
  delete-keychain) rm "$2" ;;
  list-keychains) [ $# -gt 3 ] || echo '    "/Users/runner/login.keychain-db"' ;;
  find-identity) printf '  1) %040d "Developer ID Application: Akort (TEAM1)"\\n' 0 ;;
esac""")
        self.fake("codesign", """
[ "$1" != --display ] || printf '%s\\n' 'CodeDirectory v=20500 flags=0x10000(runtime) hashes=1' \
  "TeamIdentifier=${FAKE_TEAM:-TEAM1}" 'Timestamp=now' >&2
[ "$1" != --force ] || exit "${FAKE_SIGN_EXIT:-0}" """)
        self.fake("ditto", 'touch "${@: -1}"')
        self.fake("xcrun", """
[ "$2" != submit ] || printf '{"id": "sub-1", "status": "%s"}' "${FAKE_STATUS:-Accepted}" """)
        self.env.update(
            AKORT_APPLE_SIGNING="required",
            APPLE_TEAM_ID="TEAM1",
            APPLE_DEVELOPER_ID_P12="Y2VydA==",
            APPLE_DEVELOPER_ID_P12_PASSWORD=SECRET,
            APPLE_API_KEY_P8=f"-----BEGIN PRIVATE KEY-----\n{SECRET}\n-----END PRIVATE KEY-----",
            APPLE_API_KEY_ID="KEY1",
            APPLE_API_ISSUER_ID="ISSUER1",
        )

    def sign(self, **env: str) -> subprocess.CompletedProcess:
        self.calls.write_text("")
        result = self.run_script("sign-macos.sh", str(self.folder), **env)
        self.assertNotIn(SECRET, result.stdout + result.stderr)
        self.assertEqual(list(self.scratch.iterdir()), [], "temporary files were left behind")
        return result

    def test_all_five_are_signed_and_notarized(self) -> None:
        result = self.sign()
        self.assertEqual(result.returncode, 0, result.stderr)
        calls = self.calls.read_text()
        self.assertEqual(calls.count("codesign --force --options runtime --timestamp"), 5)
        self.assertEqual(calls.count("codesign --verify --strict --check-notarization"), 5)
        self.assertIn("--wait", calls)
        self.assertIn("security delete-keychain", calls)
        restored = [line for line in calls.splitlines() if "list-keychains -d user -s" in line][-1]
        self.assertTrue(restored.endswith("-s /Users/runner/login.keychain-db"), restored)

    def test_failures_stop_and_still_delete_the_keychain(self) -> None:
        for env, message in (
            ({"FAKE_STATUS": "Invalid"}, "notarization ended with 'Invalid sub-1'"),
            ({"FAKE_TEAM": "OTHER"}, "is not signed by team TEAM1"),
            ({"FAKE_SIGN_EXIT": "3"}, ""),
        ):
            with self.subTest(env=env):
                result = self.sign(**env)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(message, result.stderr)
                self.assertIn("security delete-keychain", self.calls.read_text())

    def test_only_required_and_off_are_modes(self) -> None:
        off = self.sign(AKORT_APPLE_SIGNING="off")
        self.assertEqual(off.returncode, 0)
        self.assertIn("macOS binaries are unsigned", off.stderr + off.stdout)
        self.assertEqual(self.calls.read_text(), "")
        for env in ({"AKORT_APPLE_SIGNING": ""}, {"AKORT_APPLE_SIGNING": "yes"}, {"APPLE_TEAM_ID": ""}):
            with self.subTest(env=env):
                self.assertEqual(self.sign(**env).returncode, 1)
                self.assertEqual(self.calls.read_text(), "")

    def test_missing_binary_is_refused(self) -> None:
        (self.folder / "akort-shim").unlink()
        self.assertEqual(self.sign().returncode, 1)

    def test_ios_upload_reads_the_text_of_altool_too(self) -> None:
        ipa = self.tmp / "a.ipa"
        ipa.write_text("ipa")
        for body, code in (("echo ok", 0), ("echo 'ERROR: no'", 1), ("exit 4", 1)):
            with self.subTest(body=body):
                self.fake("xcrun", 'ls "$API_PRIVATE_KEYS_DIR/AuthKey_KEY1.p8" >/dev/null || exit 9\n' + body)
                result = self.run_script("upload-ios.sh", str(ipa))
                self.assertEqual(result.returncode, code, result.stderr)
                self.assertEqual(list(self.scratch.iterdir()), [])


class SmokeTests(ScriptCase):
    def akortd(self, body: str) -> Path:
        path = self.tmp / "akortd"
        path.write_text(f"#!{sys.executable} -IS\nimport signal, sys, time\n{body}\n")
        path.chmod(0o755)
        return path

    def start(self, body: str, limit: float) -> None:
        env = {"PATH": "/usr/bin:/bin"}
        smoke_test.start_and_stop(self.akortd(body), self.tmp, env, limit)

    READY = "print('akortd ready environment=x', flush=True)\n"

    def test_clean_start_and_stop_passes(self) -> None:
        self.start(
            "signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\n" + self.READY + "time.sleep(20)", 10
        )

    def test_bad_starts_and_stops_fail(self) -> None:
        for body, limit, message in (
            ("sys.exit(1)", 10, "ended before it was ready"),
            ("time.sleep(20)", 0.5, "was not ready"),
            (self.READY + "time.sleep(20)", 10, "exited -15"),
            ("signal.signal(signal.SIGTERM, signal.SIG_IGN)\n" + self.READY + "time.sleep(20)", 1,
             "did not stop"),
        ):
            with self.subTest(message=message), self.assertRaisesRegex(smoke_test.SmokeError, message):
                self.start(body, limit)

    def test_image_id_must_name_version_and_commit(self) -> None:
        akortd = self.akortd(f"print('1.0.0 {SHA}')")
        smoke_test.check_image_id(akortd, "1.0.0", SHA, {})
        for version, sha in (("1.0.1", SHA), ("1.0.0", "b" * 40)):
            with self.subTest(version=version, sha=sha), self.assertRaises(smoke_test.SmokeError):
                smoke_test.check_image_id(akortd, version, sha, {})

    def test_archive_and_size_rules(self) -> None:
        def archive(names: tuple[str, ...], mode: int = 0o755) -> Path:
            path = self.tmp / "a.tar.gz"
            with tarfile.open(path, "w:gz") as tar:
                for name in names:
                    info = tarfile.TarInfo(f"top/{name}")
                    info.size, info.mode = 4, mode
                    tar.addfile(info, io.BytesIO(b"data"))
            return path

        binaries = smoke_test.unpack(archive(smoke_test.BINARIES), "top", self.tmp / "out")
        smoke_test.check_sizes(binaries, {"akortd": 4})
        with self.assertRaisesRegex(smoke_test.SmokeError, "over the limit"):
            smoke_test.check_sizes(binaries, {"akortd": 3})
        for path in (
            archive(smoke_test.BINARIES[:-1]),
            archive((*smoke_test.BINARIES, "._akortd")),
            archive(smoke_test.BINARIES, 0o644),
        ):
            with self.assertRaises(smoke_test.SmokeError):
                smoke_test.unpack(path, "top", self.tmp / "refused")


class ReleaseJobTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        import yaml

        cls.jobs = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))["jobs"]

    def needs(self, name: str) -> set[str]:
        needs = self.jobs[name].get("needs", [])
        direct = {needs} if isinstance(needs, str) else set(needs)
        return direct.union(*(self.needs(job) for job in direct))

    def test_every_job_waits_for_the_ci_gate(self) -> None:
        for name in self.jobs:
            if name != "ci-gate":
                with self.subTest(job=name):
                    self.assertIn("ci-gate", self.needs(name))

    def test_windows_never_reaches_the_candidate(self) -> None:
        for name in self.jobs:
            self.assertNotIn("build-windows", self.needs(name))
        upload = self.jobs["build-windows"]["steps"][-1]["with"]
        self.assertEqual(upload["name"], "experimental-windows-x86_64")

    def test_jobs_that_read_the_signing_environment_name_it(self) -> None:
        for name, job in self.jobs.items():
            text = str(job).replace("secrets.GITHUB_TOKEN", "")
            if "secrets." in text or "vars." in text:
                with self.subTest(job=name):
                    self.assertEqual(job.get("environment"), "release-signing")

    def test_builds_embed_the_commit_and_use_the_checked_script(self) -> None:
        for name in ("build-native", "build-windows"):
            with self.subTest(job=name):
                self.assertEqual(self.jobs[name]["env"]["AKORT_SOURCE_SHA"], "${{ github.sha }}")
                self.assertIn("scripts/release/build-native.sh", str(self.jobs[name]["steps"]))

    def test_both_publish_jobs_run_the_same_verification(self) -> None:
        github, ios = (
            next(s for s in self.jobs[job]["steps"] if "verify_candidate.py" in s.get("run", ""))
            for job in ("publish-candidate", "publish-ios")
        )
        self.assertEqual(github, ios)
        self.assertIn("publish-candidate", self.jobs["publish-ios"]["needs"])


if __name__ == "__main__":
    unittest.main()
