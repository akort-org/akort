#!/usr/bin/env python3
"""Tests for root install.sh: interrupted-update guard, glibc/musl check, and bwrap check."""

from __future__ import annotations

import hashlib
import os
import shutil
import stat
import subprocess
import tarfile
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
INSTALL_SH = REPO_ROOT / "install.sh"
PUBLIC_INSTALL_SH = REPO_ROOT / "apps/landing/public/install.sh"
BINARIES = ("akortd", "akort-desktop", "akort-mcp-bridge", "akort-browser-host", "akort-shim")
VERSION = "0.1.0"
TARGET = "linux-x86_64"


def write_executable(path: Path, content: str) -> Path:
    path.write_text(content, encoding="utf-8")
    path.chmod(0o755)
    return path


class PublicCopyTests(unittest.TestCase):
    def test_the_installer_akort_dev_serves_is_the_root_installer(self) -> None:
        self.assertTrue(
            PUBLIC_INSTALL_SH.read_bytes() == INSTALL_SH.read_bytes(),
            "apps/landing/public/install.sh is stale; run: cp install.sh apps/landing/public/install.sh",
        )


class InstallShTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="akort-install-sh-"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.fake_bin = self.tmp / "fake-bin"
        self.fake_bin.mkdir()
        self.install_dir = self.tmp / "install-bin"
        self.install_dir.mkdir()
        self.download_dir = self.tmp / "downloads"
        self.download_dir.mkdir()
        self.curl_log = self.tmp / "curl.log"

        self._build_fake_release()
        self._install_default_fakes()

    def _build_fake_release(self) -> None:
        archive_name = f"akort-{VERSION}-{TARGET}.tar.gz"
        archive_path = self.download_dir / archive_name
        stage = self.tmp / f"akort-{VERSION}-{TARGET}"
        stage.mkdir()
        for name in BINARIES:
            write_executable(stage / name, f"#!/bin/sh\necho {name}\n")
        with tarfile.open(archive_path, "w:gz") as tar:
            tar.add(stage, arcname=stage.name)
        digest = hashlib.sha256(archive_path.read_bytes()).hexdigest()
        (self.download_dir / "artifacts.sha256").write_text(
            f"{digest}  {archive_name}\n", encoding="utf-8"
        )

    def _install_default_fakes(self) -> None:
        # Expose real coreutils needed by install.sh without leaking system ldd/getconf/pkgmgr.
        for tool in ("awk", "cat", "chmod", "cp", "gzip", "ln", "mkdir", "mktemp", "mv", "rm", "sha256sum", "tar"):
            real = shutil.which(tool)
            if real:
                os.symlink(real, self.fake_bin / tool)

        write_executable(
            self.fake_bin / "uname",
            "#!/bin/sh\n"
            'case "$1" in\n'
            "  -s) echo Linux ;;\n"
            "  -m) echo x86_64 ;;\n"
            "  *) echo Linux ;;\n"
            "esac\n",
        )
        write_executable(
            self.fake_bin / "curl",
            "#!/bin/sh\n"
            f'echo "$@" >> "{self.curl_log}"\n'
            'out=""\n'
            'url=""\n'
            "while [ $# -gt 0 ]; do\n"
            '  case "$1" in\n'
            '    -o) out="$2"; shift 2 ;;\n'
            '    --proto|--tlsv1.2|-w) shift 2 ;;\n'
            '    -*) shift ;;\n'
            '    *) url="$1"; shift ;;\n'
            "  esac\n"
            "done\n"
            'file="${url##*/}"\n'
            f'cp "{self.download_dir}/$file" "$out"\n',
        )
        write_executable(
            self.fake_bin / "getconf",
            "#!/bin/sh\n"
            'if [ "${1:-}" = "GNU_LIBC_VERSION" ]; then\n'
            '  echo "glibc 2.39"\n'
            "  exit 0\n"
            "fi\n"
            "exit 1\n",
        )
        write_executable(
            self.fake_bin / "ldd",
            "#!/bin/sh\n"
            'echo "ldd (Ubuntu GLIBC 2.39-0ubuntu8) 2.39"\n',
        )

    def run_installer(self, bwrap_bin: Path | str, extra_args: list[str] | None = None) -> subprocess.CompletedProcess:
        env = {
            "PATH": str(self.fake_bin),
            "HOME": str(self.tmp),
            "AKORT_INSTALL_DIR": str(self.install_dir),
            "AKORT_BWRAP_BIN": str(bwrap_bin),
        }
        cmd = ["/bin/sh", str(INSTALL_SH), "--version", f"v{VERSION}", *(extra_args or [])]
        return subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=30)

    def test_header_mentions_sha256_not_signature(self) -> None:
        header = "\n".join(INSTALL_SH.read_text(encoding="utf-8").splitlines()[:10])
        self.assertNotIn("signed release archive", header)
        self.assertIn("SHA-256", header)
        self.assertIn("not a signature", header)

    def test_interrupted_update_refused_before_download(self) -> None:
        (self.install_dir / ".akort-install.json").write_text('{"phase":"Swapping"}\n', encoding="utf-8")
        bwrap = write_executable(self.tmp / "bwrap", "#!/bin/sh\nexit 0\n")
        res = self.run_installer(bwrap)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn(
            "An Akort update was interrupted. Start Akort once, then run this again.",
            res.stderr,
        )
        self.assertFalse(self.curl_log.exists(), "must not download when update was interrupted")

    def test_old_glibc_refused_naming_both_versions(self) -> None:
        write_executable(
            self.fake_bin / "getconf",
            '#!/bin/sh\necho "glibc 2.31"\n',
        )
        write_executable(
            self.fake_bin / "ldd",
            '#!/bin/sh\necho "ldd (Ubuntu GLIBC 2.31-0ubuntu9) 2.31"\n',
        )
        bwrap = write_executable(self.tmp / "bwrap", "#!/bin/sh\nexit 0\n")
        res = self.run_installer(bwrap)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("2.31", res.stderr)
        self.assertIn("2.35", res.stderr)
        self.assertFalse(self.curl_log.exists(), "must not download on old glibc")

    def test_musl_refused_before_download(self) -> None:
        write_executable(self.fake_bin / "getconf", "#!/bin/sh\nexit 1\n")
        write_executable(
            self.fake_bin / "ldd",
            '#!/bin/sh\necho "musl libc (x86_64)" >&2\nexit 1\n',
        )
        bwrap = write_executable(self.tmp / "bwrap", "#!/bin/sh\nexit 0\n")
        res = self.run_installer(bwrap)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("musl", res.stderr.lower())
        self.assertFalse(self.curl_log.exists(), "must not download on musl")

    def test_bwrap_working_installs_and_exits_zero_cleanly(self) -> None:
        bwrap_args_log = self.tmp / "bwrap-args.log"
        bwrap = write_executable(
            self.tmp / "bwrap",
            f'#!/bin/sh\necho "$@" > "{bwrap_args_log}"\nexit 0\n',
        )
        res = self.run_installer(bwrap)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertEqual(res.stderr, "")
        self.assertEqual(
            bwrap_args_log.read_text(encoding="utf-8").strip(),
            "--unshare-user --ro-bind / / /bin/true",
        )
        for name in BINARIES:
            installed = self.install_dir / name
            self.assertTrue(installed.is_file(), f"missing {name}")
            self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)

    def test_the_installer_makes_the_link(self) -> None:
        bwrap = write_executable(self.tmp / "bwrap", "#!/bin/sh\nexit 0\n")
        for attempt in ("first install", "install over an older one"):
            with self.subTest(attempt):
                res = self.run_installer(bwrap)
                self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
                self.assertEqual(os.readlink(self.install_dir / "akort-run"), "akort-mcp-bridge")
                self.assertEqual({p.name for p in self.install_dir.iterdir()}, {*BINARIES, "akort-run"})

    def test_bwrap_missing_warns_with_install_command_and_exits_zero(self) -> None:
        write_executable(self.fake_bin / "apt-get", "#!/bin/sh\nexit 0\n")
        res = self.run_installer(self.tmp / "no-such-bwrap")
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn("apt-get install -y bubblewrap", res.stderr)
        for name in BINARIES:
            self.assertTrue((self.install_dir / name).is_file())

    def test_bwrap_missing_no_pkgmgr_lists_all_four_commands(self) -> None:
        res = self.run_installer(self.tmp / "no-such-bwrap")
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        for needle in ("apt-get", "dnf", "pacman", "zypper"):
            self.assertIn(needle, res.stderr)

    def test_bwrap_failing_prints_error_and_exits_zero(self) -> None:
        bwrap = write_executable(
            self.tmp / "bwrap",
            '#!/bin/sh\necho "bwrap: setting up uid map: Permission denied" >&2\nexit 1\n',
        )
        res = self.run_installer(bwrap)
        self.assertEqual(res.returncode, 0, res.stderr + res.stdout)
        self.assertIn("bwrap: setting up uid map: Permission denied", res.stderr)
        self.assertIn("agents will not start until", res.stderr)
        for name in BINARIES:
            self.assertTrue((self.install_dir / name).is_file())


if __name__ == "__main__":
    unittest.main()
