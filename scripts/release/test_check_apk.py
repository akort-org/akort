import os
import stat
import subprocess
import tempfile
import unittest
import zipfile
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[2]
CHECK_APK = REPO_ROOT / "scripts" / "release" / "check-apk.sh"
GOOD_CERT = "a" * 64
OTHER_CERT = "b" * 64


def write_fake_apksigner(bin_dir: Path, *, exit_code: int = 0, stdout: str = "", stderr: str = "") -> Path:
    script = bin_dir / "apksigner"
    script.write_text(
        "#!/usr/bin/env bash\n"
        f"cat <<'__OUT__'\n{stdout}__OUT__\n"
        f"cat <<'__ERR__' >&2\n{stderr}__ERR__\n"
        f"exit {exit_code}\n",
        encoding="utf-8",
    )
    script.chmod(script.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    return script


def build_apk(path: Path, entries: dict[str, bytes]) -> Path:
    with zipfile.ZipFile(path, "w") as zf:
        zf.writestr("AndroidManifest.xml", b"manifest")
        for name, data in entries.items():
            zf.writestr(name, data)
    return path


class CheckApkTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.bin_dir = self.tmp / "bin"
        self.bin_dir.mkdir()
        write_fake_apksigner(
            self.bin_dir,
            exit_code=0,
            stdout=f"Signer #1 certificate SHA-256 digest: {GOOD_CERT}\n",
        )

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def run_check(self, apk: Path, *extra_args: str, cert: str = GOOD_CERT) -> subprocess.CompletedProcess[str]:
        env = os.environ.copy()
        env["PATH"] = f"{self.bin_dir}{os.pathsep}{env.get('PATH', '')}"
        env.pop("ANDROID_CERT_SHA256", None)
        cmd = ["bash", str(CHECK_APK), str(apk), "--cert-sha256", cert, *extra_args]
        return subprocess.run(cmd, env=env, text=True, capture_output=True, check=False)

    def test_good_apk_passes(self) -> None:
        apk = build_apk(
            self.tmp / "good.apk",
            {
                "lib/arm64-v8a/libakort_mobile_ffi.so": b"\x7fELFarm64",
                "lib/x86_64/libakort_mobile_ffi.so": b"\x7fELFx86_64",
            },
        )
        res = self.run_check(apk)
        self.assertEqual(res.returncode, 0, res.stderr)
        self.assertIn("check-apk: PASS", res.stdout)

    def test_colon_separated_uppercase_cert_passes(self) -> None:
        apk = build_apk(
            self.tmp / "good-colon.apk",
            {
                "lib/arm64-v8a/libakort_mobile_ffi.so": b"\x7fELFarm64",
                "lib/x86_64/libakort_mobile_ffi.so": b"\x7fELFx86_64",
            },
        )
        colon_cert = ":".join(GOOD_CERT[i : i + 2].upper() for i in range(0, 64, 2))
        res = self.run_check(apk, cert=colon_cert)
        self.assertEqual(res.returncode, 0, res.stderr)

    def test_missing_arm64_fails(self) -> None:
        apk = build_apk(
            self.tmp / "no-arm64.apk",
            {"lib/x86_64/libakort_mobile_ffi.so": b"\x7fELFx86_64"},
        )
        res = self.run_check(apk)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("missing native library lib/arm64-v8a/libakort_mobile_ffi.so", res.stderr)

    def test_missing_x86_64_fails(self) -> None:
        apk = build_apk(
            self.tmp / "no-x86_64.apk",
            {"lib/arm64-v8a/libakort_mobile_ffi.so": b"\x7fELFarm64"},
        )
        res = self.run_check(apk)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("missing native library lib/x86_64/libakort_mobile_ffi.so", res.stderr)

    def test_extra_abi_fails(self) -> None:
        apk = build_apk(
            self.tmp / "extra-abi.apk",
            {
                "lib/arm64-v8a/libakort_mobile_ffi.so": b"\x7fELFarm64",
                "lib/x86_64/libakort_mobile_ffi.so": b"\x7fELFx86_64",
                "lib/armeabi-v7a/libjnidispatch.so": b"\x7fELFarmv7",
            },
        )
        res = self.run_check(apk)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("unexpected ABI folder in APK: lib/armeabi-v7a/", res.stderr)

    def test_wrong_certificate_fails(self) -> None:
        write_fake_apksigner(
            self.bin_dir,
            exit_code=0,
            stdout=f"Signer #1 certificate SHA-256 digest: {OTHER_CERT}\n",
        )
        apk = build_apk(
            self.tmp / "wrong-cert.apk",
            {
                "lib/arm64-v8a/libakort_mobile_ffi.so": b"\x7fELFarm64",
                "lib/x86_64/libakort_mobile_ffi.so": b"\x7fELFx86_64",
            },
        )
        res = self.run_check(apk)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("certificate SHA-256 mismatch", res.stderr)
        self.assertIn(GOOD_CERT, res.stderr)
        self.assertIn(OTHER_CERT, res.stderr)

    def test_empty_library_fails(self) -> None:
        apk = build_apk(
            self.tmp / "empty-lib.apk",
            {
                "lib/arm64-v8a/libakort_mobile_ffi.so": b"",
                "lib/x86_64/libakort_mobile_ffi.so": b"\x7fELFx86_64",
            },
        )
        res = self.run_check(apk)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("empty native library lib/arm64-v8a/libakort_mobile_ffi.so", res.stderr)

    def test_apksigner_verify_failure_fails(self) -> None:
        write_fake_apksigner(
            self.bin_dir,
            exit_code=1,
            stderr="DOES NOT VERIFY: signature tampered\n",
        )
        apk = build_apk(
            self.tmp / "bad-sig.apk",
            {
                "lib/arm64-v8a/libakort_mobile_ffi.so": b"\x7fELFarm64",
                "lib/x86_64/libakort_mobile_ffi.so": b"\x7fELFx86_64",
            },
        )
        res = self.run_check(apk)
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("apksigner verify failed", res.stderr)


if __name__ == "__main__":
    unittest.main()
