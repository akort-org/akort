#!/usr/bin/env python3
"""Unit tests for scripts/release/check-ipa.sh using fake Apple tools on PATH."""

from __future__ import annotations

import os
import plistlib
import stat
import subprocess
import tempfile
import unittest
import zipfile
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "check-ipa.sh"

FAKE_CODESIGN = """#!/usr/bin/env python3
import os
import plistlib
import sys

args = sys.argv[1:]
if "--verify" in args:
    if os.environ.get("FAKE_CODESIGN_VERIFY_FAIL") == "1":
        sys.stderr.write("a sealed resource is missing or invalid\\n")
        sys.exit(1)
    sys.exit(0)

if "--display" in args and "--entitlements" in args:
    aps = os.environ.get("FAKE_APS_ENV", "production")
    ent = {"aps-environment": aps} if aps else {}
    sys.stdout.buffer.write(plistlib.dumps(ent, fmt=plistlib.FMT_XML))
    sys.exit(0)

if "--display" in args:
    team = os.environ.get("FAKE_TEAM_ID", "TEAM123456")
    sys.stderr.write(f"Executable=Payload/Akort.app/Akort\\nTeamIdentifier={team}\\n")
    sys.exit(0)

sys.stderr.write(f"unexpected codesign args: {args}\\n")
sys.exit(2)
"""

FAKE_SECURITY = """#!/usr/bin/env python3
import os
import plistlib
import sys

args = sys.argv[1:]
if args[:2] == ["cms", "-D"] and "-i" in args:
    idx = args.index("-i")
    with open(args[idx + 1], "rb") as handle:
        data = handle.read()
    # Profile fixture stores raw XML plist bytes directly for Linux testing.
    plistlib.loads(data)
    sys.stdout.buffer.write(data)
    sys.exit(0)

sys.stderr.write(f"unexpected security args: {args}\\n")
sys.exit(2)
"""

FAKE_PLUTIL = """#!/usr/bin/env python3
import plistlib
import sys

args = sys.argv[1:]
if len(args) >= 5 and args[0] == "-extract" and args[2] == "raw" and args[3] == "-o" and args[4] == "-":
    keypath = args[1]
    plist_path = args[5]
    with open(plist_path, "rb") as handle:
        value = plistlib.load(handle)
    for part in keypath.split("."):
        if isinstance(value, list):
            value = value[int(part)]
        elif isinstance(value, dict) and part in value:
            value = value[part]
        else:
            sys.stderr.write(f"key not found: {keypath}\\n")
            sys.exit(1)
    sys.stdout.write(str(value))
    sys.exit(0)

sys.stderr.write(f"unexpected plutil args: {args}\\n")
sys.exit(2)
"""


def _write_executable(path: Path, content: str) -> None:
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


class CheckIpaTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(self._tmp.name)
        self.fake_bin = self.root / "bin"
        self.fake_bin.mkdir()
        _write_executable(self.fake_bin / "codesign", FAKE_CODESIGN)
        _write_executable(self.fake_bin / "security", FAKE_SECURITY)
        _write_executable(self.fake_bin / "plutil", FAKE_PLUTIL)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _make_ipa(
        self,
        *,
        bundle_id: str = "dev.akort.mobile",
        version: str = "0.1.0",
        build_number: str = "10042",
        profile_team: str = "TEAM123456",
        profile_aps: str = "production",
        include_profile: bool = True,
    ) -> Path:
        ipa_path = self.root / "akort.ipa"
        info_plist = plistlib.dumps(
            {
                "CFBundleIdentifier": bundle_id,
                "CFBundleShortVersionString": version,
                "CFBundleVersion": build_number,
            },
            fmt=plistlib.FMT_XML,
        )
        profile_plist = plistlib.dumps(
            {
                "Name": "Akort App Store",
                "UUID": "11111111-2222-3333-4444-555555555555",
                "TeamIdentifier": [profile_team],
                "Entitlements": {
                    "aps-environment": profile_aps,
                    "application-identifier": f"{profile_team}.{bundle_id}",
                },
            },
            fmt=plistlib.FMT_XML,
        )
        with zipfile.ZipFile(ipa_path, "w") as zf:
            zf.writestr("Payload/Akort.app/Akort", b"macho-stub")
            zf.writestr("Payload/Akort.app/Info.plist", info_plist)
            if include_profile:
                zf.writestr("Payload/Akort.app/embedded.mobileprovision", profile_plist)
        return ipa_path

    def _run_check(
        self,
        ipa: Path,
        *,
        team_id: str = "TEAM123456",
        bundle_id: str = "dev.akort.mobile",
        version: str = "0.1.0",
        build_number: str = "10042",
        extra_env: dict[str, str] | None = None,
    ) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env["PATH"] = f"{self.fake_bin}:{env.get('PATH', '')}"
        env["FAKE_TEAM_ID"] = "TEAM123456"
        env["FAKE_APS_ENV"] = "production"
        env["FAKE_CODESIGN_VERIFY_FAIL"] = "0"
        if extra_env:
            env.update(extra_env)
        return subprocess.run(
            [
                "bash",
                str(SCRIPT),
                str(ipa),
                "--team-id",
                team_id,
                "--bundle-id",
                bundle_id,
                "--version",
                version,
                "--build-number",
                build_number,
            ],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_good_ipa_passes(self) -> None:
        ipa = self._make_ipa()
        result = self._run_check(ipa)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("check-ipa: PASS", result.stdout)

    def test_wrong_team_id_fails(self) -> None:
        ipa = self._make_ipa(profile_team="OTHERTEAM1")
        result = self._run_check(ipa, extra_env={"FAKE_TEAM_ID": "OTHERTEAM1"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("team id mismatch", result.stderr)

    def test_development_push_entitlement_fails(self) -> None:
        ipa = self._make_ipa(profile_aps="development")
        result = self._run_check(ipa, extra_env={"FAKE_APS_ENV": "development"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("aps-environment", result.stderr)
        self.assertIn("development", result.stderr)

    def test_wrong_version_fails(self) -> None:
        ipa = self._make_ipa(version="0.2.0")
        result = self._run_check(ipa, version="0.1.0")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("version mismatch", result.stderr)

    def test_wrong_build_number_fails(self) -> None:
        ipa = self._make_ipa(build_number="99999")
        result = self._run_check(ipa, build_number="10042")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("build number mismatch", result.stderr)

    def test_wrong_bundle_id_fails(self) -> None:
        ipa = self._make_ipa(bundle_id="dev.akort.other")
        result = self._run_check(ipa, bundle_id="dev.akort.mobile")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("bundle id mismatch", result.stderr)

    def test_invalid_signature_fails(self) -> None:
        ipa = self._make_ipa()
        result = self._run_check(ipa, extra_env={"FAKE_CODESIGN_VERIFY_FAIL": "1"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("invalid code signature", result.stderr)


if __name__ == "__main__":
    unittest.main()
