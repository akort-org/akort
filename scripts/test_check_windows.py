import shutil
import unittest

import test_check_apple as common

WINDRES = "x86_64-w64-mingw32-windres"
LEAVING = ("akort-daemon-import", "akort-client-shadow")
CHECKED = 28
DAEMONS = "containment", "kernel", "updater", "workspace", "mesh"
CONTAINMENT = " ".join(f"akort-daemon-{name}" for name in DAEMONS)


class CheckWindowsTests(common.CheckCase):
    ENTRY, TARGET, OMITTED = "check-windows", "x86_64-pc-windows-gnu", (common.DESKTOP, *LEAVING)
    NOT_TRIED = f"{common.DESKTOP} was not tried: {WINDRES} is not installed"

    def test_both_entries_are_one_file(self):
        entry = common.SCRIPT.with_name("check-windows")
        self.assertTrue(entry.is_symlink())
        self.assertTrue(entry.samefile(common.SCRIPT))

    def test_a_full_run_checks_every_crate_for_windows(self):
        self.act("akort-host-fs", 'echo "$all" > "$FAKE/arguments"')
        self.tool("cargo", common.CARGO.replace("#!/bin/bash\n", '#!/bin/bash\nall=$*\n'))
        code, err = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertEqual(err.count("check-windows: checked "), CHECKED)
        self.assertEqual(len(set(self.started())), CHECKED)
        for crate in ("akort-host-fs", "akort-daemon-containment"):
            self.assertIn(f"check-windows: checked {crate}\n", err)
        self.assertIn(f"--target {self.TARGET} ", (self.fake / "arguments").read_text())

    def test_an_omitted_crate_is_not_tried_without_the_tool_it_needs(self):
        code, err = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertIn(f"check-windows: {self.NOT_TRIED}\n", err)
        self.assertNotIn(common.DESKTOP, self.started())

    def test_an_omitted_crate_is_tried_with_the_tool_it_needs(self):
        self.tool(WINDRES, "#!/bin/sh\nexit 1\n")
        code, err = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertNotIn("was not tried", err)
        self.assertIn(f"{common.DESKTOP} still does not compile: 1 error(s)", err)
        self.assertIn(common.DESKTOP, self.started())
        self.omitted(common.DESKTOP, common.FINISHED)
        code, err = self.run_script()
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL {common.DESKTOP}: no answer for {common.DESKTOP} (exit 101)", err)
        self.act(common.DESKTOP, "exit 0")
        code, err = self.run_script()
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL {common.DESKTOP}: omitted crate compiles", err)

    def test_a_checked_crate_is_tried_only_with_the_tool_it_needs(self):
        self.edit('omitted={"akort-desktop": "its window library needs windres"}', "omitted={}")
        self.edit("akort-design-host akort-evals", "akort-design-host akort-desktop akort-evals")
        code, err = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertIn(f"check-windows: {self.NOT_TRIED}\n", err)
        self.assertNotIn(common.DESKTOP, self.started())
        last = (self.root / "out").read_text().splitlines()[-1]
        self.assertIn(f"{common.DESKTOP}: {WINDRES} is not installed", last)
        self.tool(WINDRES, "#!/bin/sh\nexit 1\n")
        self.act(common.DESKTOP, "exit 0")
        self.OMITTED = LEAVING
        code, err = self.run_script()
        self.assertEqual(code, 0, err)
        self.assertIn(f"check-windows: checked {common.DESKTOP}\n", err)
        self.assertNotIn(common.DESKTOP, (self.root / "out").read_text())
        self.act(common.DESKTOP, "exit 101")
        code, err = self.run_script()
        self.assertEqual(code, 1, err)
        self.assertIn(f"FAIL {common.DESKTOP}: exit 101", err)

    def test_a_crate_asked_for_by_name_fails_without_the_tool_it_needs(self):
        self.edit('omitted={"akort-desktop": "its window library needs windres"}', "omitted={}")
        self.edit("akort-design-host akort-evals", "akort-design-host akort-desktop akort-evals")
        code, err = self.run_script("akort-host-fs", common.DESKTOP)
        self.assertEqual(code, 2, err)
        self.assertIn(f"check-windows: {common.DESKTOP} can't be checked: {WINDRES} is not installed\n", err)
        self.assertEqual(self.started(), [])
        self.tool(WINDRES, "#!/bin/sh\nexit 1\n")
        self.act(common.DESKTOP, "exit 0")
        self.OMITTED = LEAVING
        code, err = self.run_script(common.DESKTOP)
        self.assertEqual(code, 0, err)
        self.assertEqual(self.started(), [common.DESKTOP])

    def test_a_crate_that_leaves_the_repo_is_only_named(self):
        self.run_script()
        for crate in LEAVING:
            self.assertNotIn(crate, self.started())
            code, err = self.run_script(crate)
            self.assertEqual(code, 1, err)
            self.assertIn(f"{crate} is not on the lists of checked crates: goes away in stage 3", err)

    def test_a_required_crate_taken_off_its_list_fails(self):
        cases = {"akort-host-fs": 'plain="akort-host-fs akort-tray', "akort-daemon-containment": CONTAINMENT}
        for crate, listed in cases.items():
            with self.subTest(crate):
                shutil.copy(common.SCRIPT, self.script)
                self.edit(listed, listed.replace(crate, "akort-other"))
                code, err = self.run_script()
                self.assertEqual(code, 1, err)
                self.assertIn(f"{crate} is not on the lists of checked crates: unknown", err)
                self.assertEqual(self.started(), [])
        self.assertEqual(len(cases), 2)
        print(f"variants: {len(cases)}")


if __name__ == "__main__":
    unittest.main()
