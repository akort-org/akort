import json
import os
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "check-apple"
BOUND = 30
PLAIN, DESKTOP, ROUTING = "akort-tray", "akort-desktop", "akort-daemon-routing"


def message(text, level="error", spans=({"file_name": "src/lib.rs", "line_start": 1},)):
    content = {"level": level, "message": text, "spans": list(spans)}
    return json.dumps({"reason": "compiler-message", "target": {"name": "some_library"}, "message": content}) + "\n"


FINISHED = '{"reason":"build-finished","success":false}\n'
MKNODAT = message("cannot find function `mknodat` in module `rustix::fs`")
ABORTING = message("aborting due to 1 previous error", spans=())
# What cargo writes for people; no proof, whatever it says.
TEXT = """\
error[E0425]: cannot find function `mknodat` in module `rustix::fs`
error: could not compile `akort-daemon-routing` (lib test) due to 1 previous error
"""

CARGO = """#!/bin/bash
while [ "$#" -gt 0 ] && [ "$1" != -p ]; do shift; done
if [ "$#" -lt 2 ]; then echo "fake cargo: no crate given with -p" >&2; exit 64; fi
crate=$2
echo "$crate" >> "$FAKE/started"
if [ -e "$FAKE/act-$crate" ]; then . "$FAKE/act-$crate"; fi
if [ -e "$FAKE/json-$crate" ]; then cat "$FAKE/text-$crate" >&2; cat "$FAKE/json-$crate"; exit 101; fi
"""
# Notes the group of the check.
GROUP = """
read -r _ _ _ _ group _ < "/proc/$$/stat"
echo "$group" > "$FAKE/group"
"""
GRANDCHILD = f"""
trap '' TERM
sleep 60 &
trap - TERM
{GROUP}
"""
READY = """
echo ready > "$FAKE/ready"
sleep 60
"""
# Leaves a dead process in the group of the check that its parent, outside the group, never collects.
UNCOLLECTED = f"""
{GROUP}
python3 -c '
import os, sys, time
if os.fork():
    os.setpgid(0, 0)
    open(sys.argv[2] + "/ready", "w").write("ready")
    time.sleep(20)
else:
    os.setpgid(0, int(sys.argv[1]))
    time.sleep(20)
' "$group" "$FAKE" &
read -r _ < "$FAKE/ready"
"""


class CheckCase(unittest.TestCase):
    """A copy of the script under the name ENTRY, with fakes for all its tools."""

    ENTRY, TARGET, OMITTED = "check-apple", "aarch64-apple-darwin", (DESKTOP, ROUTING)

    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name).resolve()
        self.fake = self.root / "fake"
        self.script = self.root / "scripts" / self.ENTRY
        for path in (self.fake, self.script.parent, self.root / "bin"):
            path.mkdir()
        shutil.copy(SCRIPT, self.script)
        for name in ("cargo", "cargo-zigbuild"):
            self.tool(name, CARGO)
        self.tool("rustup", f"#!/bin/sh\necho {self.TARGET}\n")
        self.tool("python3", f'#!/bin/sh\nexec "{sys.executable}" "$@"\n')
        for name in ("zig", "protoc"):
            self.tool(name, "#!/bin/sh\nexit 1\n")
        for name in ("bash", "cat", "sleep"):
            (self.root / "bin" / name).symlink_to(shutil.which(name))
        os.mkfifo(self.fake / "ready")
        for crate in self.OMITTED:
            self.omitted(crate, MKNODAT + ABORTING + FINISHED)

    def tool(self, name, text):
        path = self.root / "bin" / name
        path.write_text(text, encoding="utf-8")
        path.chmod(0o755)

    def omitted(self, crate, output, text=TEXT):
        (self.fake / f"json-{crate}").write_text(output, encoding="utf-8")
        (self.fake / f"text-{crate}").write_text(text, encoding="utf-8")

    def act(self, crate, text):
        (self.fake / f"act-{crate}").write_text(text, encoding="utf-8")

    def edit(self, old, new):
        """Changes only this test's copy: the real script has no switch for its limits and lists."""
        text = self.script.read_text(encoding="utf-8")
        self.assertEqual(text.count(old), 1, old)
        self.script.write_text(text.replace(old, new), encoding="utf-8")

    def run_script(self, *crates, stop=None):
        """Sends `stop` once a fake is ready. The output goes to files, which nothing left behind can block."""
        environment = os.environ | {"PATH": str(self.root / "bin"), "FAKE": str(self.fake)}
        out, err = self.root / "out", self.root / "err"
        ready = os.open(self.fake / "ready", os.O_RDONLY | os.O_NONBLOCK) if stop else None
        with out.open("w") as out_file, err.open("w") as err_file:
            process = subprocess.Popen([self.script, *crates], env=environment, stdout=out_file, stderr=err_file)
        try:
            if stop:
                self.assertTrue(select.select([ready], [], [], BOUND)[0], "no fake was ever ready")
                process.send_signal(stop)
            code = process.wait(timeout=BOUND)
        finally:
            if stop:
                os.close(ready)
            process.kill()
            process.wait(timeout=BOUND)
        lines = out.read_text().splitlines()
        self.assertTrue(lines and lines[-1].startswith("OMITTED"), lines)
        for crate in self.OMITTED:
            self.assertIn(f"{crate}: ", lines[-1])
        return code, err.read_text()

    def started(self):
        path = self.fake / "started"
        return path.read_text().split() if path.exists() else []


class CheckAppleTests(CheckCase):
    def assert_group_is_empty(self):
        """Only looks; the number may be somebody else's by now."""
        group = int((self.fake / "group").read_text())
        left = []
        for name in filter(str.isdigit, os.listdir("/proc")):
            try:
                if os.getpgid(int(name)) == group:
                    left.append(name)
            except ProcessLookupError:
                pass
        self.assertEqual(left, [])

    def test_a_full_run_checks_every_crate_and_confirms_both_omissions(self):
        code, err = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertEqual(err.count("check-apple: checked "), 24)
        sentence = " still does not compile: 1 error(s), first in some_library: cannot find function `mknodat`"
        self.assertEqual(err.count(sentence), 2)
        self.assertEqual(len(set(self.started())), 26)

    def test_nothing_of_a_check_is_left_after_its_normal_end(self):
        self.act(PLAIN, GRANDCHILD)
        code, err = self.run_script(PLAIN)
        self.assertEqual(code, 0, err)
        self.assert_group_is_empty()

    def test_nothing_of_a_check_is_left_after_its_limit(self):
        self.edit("CRATE_LIMIT = 600", "CRATE_LIMIT = 1")
        self.act(PLAIN, GRANDCHILD + "sleep 60")
        code, err = self.run_script(PLAIN, "akort-shim")
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL {PLAIN}: timed out", err)
        self.assertIn("checked akort-shim", err)
        self.assert_group_is_empty()

    def test_nothing_of_a_check_is_left_after_a_stop(self):
        stops = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
        for crate in (PLAIN, DESKTOP):
            for stop in stops:
                with self.subTest(crate=crate, stop=stop.name):
                    self.act(crate, GRANDCHILD + READY)
                    code, err = self.run_script(stop=stop)
                    self.assertEqual(code, 128 + stop, err)
                    self.assert_group_is_empty()
            (self.fake / f"act-{crate}").unlink()

    def test_a_stop_counts_even_if_the_last_check_ends_well(self):
        self.act(PLAIN, "kill -TERM $PPID")
        code, err = self.run_script(PLAIN)
        self.assertEqual(code, 128 + signal.SIGTERM, err)

    def test_checks_get_their_signals_unblocked(self):
        self.act(
            PLAIN,
            'while read -r name mask; do [ "$name" != SigBlk: ] || echo "$mask" > "$FAKE/mask"; done < /proc/$$/status',
        )
        self.run_script(PLAIN)
        mask = int((self.fake / "mask").read_text(), 16)
        self.assertEqual([number for number in (1, 2, 15, 17) if mask >> (number - 1) & 1], [])

    def test_the_leader_is_collected_only_after_its_group_is_killed(self):
        self.edit(
            "import time\n",
            "import time\nkill_group = os.killpg\n"
            "def checked_kill(group, number):\n"
            '    print("leader there:", os.path.exists(f"/proc/{group}"), file=sys.stderr)\n'
            "    kill_group(group, number)\n"
            "os.killpg = checked_kill\n",
        )
        self.act(PLAIN, GRANDCHILD)
        code, err = self.run_script(PLAIN)
        self.assertEqual(code, 0, err)
        self.assertGreaterEqual(err.count("leader there: True"), 2)
        self.assertNotIn("leader there: False", err)
        self.assert_group_is_empty()

    def test_a_kill_that_is_refused_is_an_error(self):
        refuse = "import time\ndef refuse(*_):\n    raise PermissionError('refused')\nos.killpg = refuse\n"
        self.edit("import time\n", refuse)
        code, err = self.run_script(PLAIN)
        self.assertEqual(code, 1, err)
        self.assertIn("refused", err)

    def test_a_group_that_does_not_empty_is_an_error(self):
        self.edit("EMPTY_LIMIT = 10", "EMPTY_LIMIT = 1")
        self.act(PLAIN, UNCOLLECTED)
        code, err = self.run_script()
        self.assertEqual(code, 1, err)
        self.assertIn("still has processes 1s after KILL", err)
        self.assertEqual(self.started(), [PLAIN])

    def test_the_total_limit_also_ends_the_last_check_and_rustup(self):
        self.edit("TOTAL_LIMIT = 1800", "TOTAL_LIMIT = 1")
        self.act(PLAIN, GRANDCHILD + "sleep 60")
        code, err = self.run_script(PLAIN)
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL {PLAIN}: timed out", err)
        self.assert_group_is_empty()
        code, err = self.run_script(PLAIN, "akort-shim")
        self.assertEqual(code, 1, err)
        self.assertIn("total time limit (1s) reached before akort-shim", err)
        self.tool("rustup", "#!/bin/sh\nexec sleep 60\n")
        code, err = self.run_script(PLAIN)
        self.assertEqual(code, 1, err)
        self.assertIn("rustup target list: timed out", err)

    def test_nothing_runs_on_once_the_clock_is_at_the_limit(self):
        self.act(PLAIN, GRANDCHILD + "sleep 60")
        # The clock jumps to exactly the limit at one reading after the other.
        for readings in range(1, 10):
            with self.subTest(readings):
                shutil.copy(SCRIPT, self.script)
                clock = f"reads = iter([0.0] * {readings})\ntime.monotonic = lambda: next(reads, 1800.0)\n"
                self.edit("import time\n", f"import time\n{clock}")
                (self.fake / "started").write_text("")
                self.edit("CRATE_LIMIT = 600", "CRATE_LIMIT = 0.3")
                code, err = self.run_script(PLAIN, "akort-shim")
                self.assertEqual(code, 1, err)
                if readings == 1:
                    self.assertIn("total time limit (1800s) reached before rustup", err)
                    self.assertEqual(self.started(), [])

    def test_an_omitted_crate_with_two_errors_is_still_omitted(self):
        self.omitted(ROUTING, MKNODAT + message("mismatched types") + ABORTING + FINISHED)
        code, err = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertIn(f"{ROUTING} still does not compile: 2 error(s), first in some_library: cannot find", err)

    def test_an_omitted_crate_that_compiles_fails(self):
        self.act(ROUTING, "exit 0")
        code, err = self.run_script()
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL {ROUTING}: omitted crate compiles; move it to the checked list", err)

    def test_an_omitted_crate_without_an_error_of_a_compiler_fails(self):
        killed = "error: could not compile `serde`\n\nCaused by:\n  (signal: 9, SIGKILL: kill)\n"
        cases = {
            "only text": (FINISHED, TEXT, ""),
            "compiler killed": (FINISHED, TEXT + killed, ""),
            "broken lock file or network": ("", "error: failed to get `serde`\n", ""),
            "cargo killed": (MKNODAT[:40], TEXT, 'cat "$FAKE/json-$crate"; kill -KILL $$'),
            "cargo killed after a whole error": (MKNODAT, TEXT, 'cat "$FAKE/json-$crate"; kill -KILL $$'),
            "another exit code after a whole error": (MKNODAT + FINISHED, TEXT, 'cat "$FAKE/json-$crate"; exit 1'),
            "record without a target": (MKNODAT.replace('"target"', '"other"') + FINISHED, TEXT, ""),
            "record without spans": (MKNODAT.replace('"spans"', '"other"') + FINISHED, TEXT, ""),
            "record that is no object": ("[1]\n" + MKNODAT, TEXT, ""),
            "out of memory or disk": (message("failed to write file", spans=()) + FINISHED, TEXT, ""),
            "only a warning": (message("unused import", "warning") + FINISHED, TEXT, ""),
            "time is up": (MKNODAT, TEXT, 'cat "$FAKE/json-$crate"; sleep 60'),
        }
        self.edit("CRATE_LIMIT = 600", "CRATE_LIMIT = 1")
        for name, (output, text, act) in cases.items():
            with self.subTest(name):
                self.omitted(ROUTING, output, text)
                self.act(ROUTING, act)
                code, err = self.run_script()
                self.assertEqual(code, 1, err)
                self.assertIn(f"FAIL {ROUTING}: no answer for {ROUTING} (", err)
        self.assertEqual(len(cases), 12)
        print(f"variants: {len(cases)}")

    def test_a_listed_crate_that_fails_does_not_stop_the_others(self):
        self.act(PLAIN, "exit 101")
        code, err = self.run_script()
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL {PLAIN}: exit 101", err)
        self.assertEqual(len(set(self.started())), 26)

    def test_early_ends_say_why_and_start_no_check(self):
        cases = {
            "unknown crate": (["akort-nothing"], 1, "akort-nothing is not on the lists of checked crates: unknown"),
            "omitted crate": ([DESKTOP], 1, f"{DESKTOP} is not on the lists of checked crates: its window library"),
            "required crate": ([], 1, f"{PLAIN} is not on the lists of checked crates"),
            "rustup fails": ([], 2, "rustup target list: exit 3"),
            "no target": ([], 2, "missing rustup target: aarch64-apple-darwin"),
            "no zig": ([], 2, "missing tool: zig"),
        }
        for name, (crates, expected, reason) in cases.items():
            with self.subTest(name):
                shutil.copy(SCRIPT, self.script)
                if name == "required crate":
                    self.edit('plain="akort-tray ', 'plain="')
                elif name == "rustup fails":
                    self.tool("rustup", "#!/bin/sh\nexit 3\n")
                elif name == "no target":
                    self.tool("rustup", "#!/bin/sh\necho aarch64-apple-darwin-sim\n")
                elif name == "no zig":
                    (self.root / "bin/zig").unlink()
                code, err = self.run_script(*crates)
                self.assertEqual(code, expected, err)
                self.assertIn(reason, err)
                self.assertEqual(self.started(), [])
        self.assertEqual(len(cases), 6)
        print(f"variants: {len(cases)}")


if __name__ == "__main__":
    unittest.main()
