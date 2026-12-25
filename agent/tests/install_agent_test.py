#!/usr/bin/python3 -I
"""Edge cases of scripts/install-agent.sh, run on mktemp prefixes only.

    /usr/bin/python3 -I tests/install_agent_test.py -v

Needs no oracle, sockets or Rust build: distinct system ELF executables stand
in for agent versions. HOME and PATH are scratch values, so a stray default
cannot reach the real ~/.local or ~/.witchgrid, and `systemctl` is a recorder.
"""

import hashlib
import os
import shutil
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

CRATE = Path(__file__).resolve().parents[1]
SCRIPT = CRATE / "scripts/install-agent.sh"
# Three distinct x86-64 ELF executables (the script checks the ELF header).
ELVES = [Path(p) for p in ("/usr/bin/true", "/usr/bin/false", "/usr/bin/env")]


def digest(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


class InstallAgentScript(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix="witchgrid-install-test-"))
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.home = self.root / "home"
        self.tools = self.root / "tools"
        self.prefix = self.root / "prefix"
        for directory in (self.home, self.tools):
            directory.mkdir()
        self.versions = []
        for index, elf in enumerate(ELVES):
            copy = self.root / f"agent-v{index}"
            shutil.copyfile(elf, copy)
            copy.chmod(0o755)
            self.versions.append(copy)
        self.assertEqual(len({digest(v) for v in self.versions}), 3)
        self.calls = self.root / "systemctl-calls"
        recorder = self.tools / "systemctl"
        recorder.write_text(f'#!/bin/sh\necho "$*" >> "{self.calls}"\n')
        recorder.chmod(0o755)
        self.dest = self.prefix / "bin/witchgrid-agent"

    def run_script(self, *args, fault=None, home=None):
        env = {"HOME": str(home or self.home), "LANG": "C",
               "PATH": f"{self.tools}:/usr/bin:/bin"}
        if fault:
            env["WITCHGRID_INSTALL_FAULT"] = fault
        return subprocess.run(["/bin/bash", str(SCRIPT), *map(str, args)], env=env,
                              capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=30)

    def install(self, version, *extra, ok=True):
        result = self.run_script("--prefix", self.prefix, "--agent", self.versions[version],
                                 "--no-inspect", *extra)
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def listing(self, directory=None):
        directory = directory or self.dest.parent
        return sorted(p.name for p in directory.iterdir()) if directory.exists() else []

    def temporaries(self):
        return [n for n in self.listing() if ".tmp." in n]

    def backups(self):
        return sorted(p for p in self.dest.parent.glob("witchgrid-agent.bak.*"))

    def test_first_install_upgrade_and_rollback(self):
        self.install(0)
        self.assertEqual(digest(self.dest), digest(self.versions[0]))
        self.assertEqual(stat.S_IMODE(self.dest.stat().st_mode), 0o755)
        self.assertEqual(self.listing(), ["witchgrid-agent"])  # nothing to back up yet

        self.install(1)
        self.assertEqual(digest(self.dest), digest(self.versions[1]))
        self.assertEqual(digest(self.dest.with_name("witchgrid-agent.prev")), digest(self.versions[0]))
        self.assertEqual([digest(b) for b in self.backups()], [digest(self.versions[0])])
        self.assertEqual(self.temporaries(), [])

        result = self.run_script("--rollback", "--prefix", self.prefix)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(digest(self.dest), digest(self.versions[0]))
        self.assertFalse(self.dest.with_name("witchgrid-agent.prev").exists())  # consumed
        # Both the original and the rolled-back-from binaries are kept.
        self.assertEqual(sorted(digest(b) for b in self.backups()),
                         sorted([digest(self.versions[0]), digest(self.versions[1])]))
        self.assertEqual(self.temporaries(), [])
        self.assertFalse(self.calls.exists(), "nothing may be restarted without --restart-unit")

    def test_rollback_without_backup_fails_and_changes_nothing(self):
        result = self.run_script("--rollback", "--prefix", self.prefix)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.listing(), [])
        self.assertFalse(self.prefix.exists(), "a failed rollback must not create the prefix")

        self.install(0)
        before = digest(self.dest)
        result = self.run_script("--rollback", "--prefix", self.prefix)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("no backup", result.stderr)
        self.assertEqual(digest(self.dest), before)
        self.assertEqual(self.listing(), ["witchgrid-agent"])

    def test_second_rollback_fails_after_the_backup_is_consumed(self):
        self.install(0)
        self.install(1)
        self.assertEqual(self.run_script("--rollback", "--prefix", self.prefix).returncode, 0)
        listing = self.listing()
        result = self.run_script("--rollback", "--prefix", self.prefix)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(digest(self.dest), digest(self.versions[0]))
        self.assertEqual(self.listing(), listing)

    def test_rejected_sources_leave_no_partial_files(self):
        script = self.root / "not-elf.sh"
        script.write_text("#!/bin/sh\nexit 0\n")
        script.chmod(0o755)
        truncated = self.root / "truncated"
        truncated.write_bytes(self.versions[0].read_bytes()[:10])
        for source in (script, truncated, self.root / "missing", self.root):
            with self.subTest(source=source.name):
                result = self.run_script("--prefix", self.prefix, "--agent", source, "--no-inspect")
                self.assertNotEqual(result.returncode, 0)
                self.assertFalse(self.prefix.exists(), result.stderr)

        self.install(0)
        result = self.run_script("--prefix", self.prefix, "--agent", script, "--no-inspect")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(digest(self.dest), digest(self.versions[0]))
        self.assertEqual(self.listing(), ["witchgrid-agent"])

    def test_unexpected_targets_are_refused(self):
        cases = {
            "relative prefix": ("--prefix", "relative/prefix"),
            "relative dest": ("--dest", "bin/witchgrid-agent"),
            "both prefix and dest": ("--prefix", self.prefix, "--dest", self.root / "x"),
            "state dir": ("--prefix", self.home / ".witchgrid"),
            "state dir via dest": ("--dest", self.home / ".witchgrid/bin/witchgrid-agent"),
            "unknown option": ("--force",),
            "dangling option": ("--prefix",),
            "user without unit": ("--prefix", self.prefix, "--user"),
            "unit with shell characters": ("--prefix", self.prefix, "--restart-unit", "a;b"),
        }
        for name, args in cases.items():
            with self.subTest(case=name):
                result = self.run_script(*args, "--agent", self.versions[0], "--no-inspect")
                self.assertNotEqual(result.returncode, 0, result.stderr)
                self.assertFalse(self.prefix.exists())
                self.assertFalse((self.home / ".witchgrid").exists())
                self.assertFalse(self.calls.exists())

    def test_symlink_and_directory_targets_are_refused(self):
        bindir = self.prefix / "bin"
        bindir.mkdir(parents=True)
        elsewhere = self.root / "elsewhere"
        shutil.copyfile(self.versions[2], elsewhere)
        self.dest.symlink_to(elsewhere)
        result = self.install(0, ok=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.dest.is_symlink())
        self.assertEqual(digest(elsewhere), digest(self.versions[2]))
        self.dest.unlink()
        self.dest.mkdir()
        self.assertNotEqual(self.install(0, ok=False).returncode, 0)
        self.assertTrue(self.dest.is_dir())
        self.assertEqual(self.listing(), ["witchgrid-agent"])

    def test_source_equal_to_target_is_refused(self):
        self.install(0)
        result = self.run_script("--prefix", self.prefix, "--agent", self.dest, "--no-inspect")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(digest(self.dest), digest(self.versions[0]))
        self.assertEqual(self.listing(), ["witchgrid-agent"])

    def test_default_prefix_is_home_local(self):
        result = self.run_script("--agent", self.versions[0], "--no-inspect")
        self.assertEqual(result.returncode, 0, result.stderr)
        installed = self.home / ".local/bin/witchgrid-agent"
        self.assertEqual(digest(installed), digest(self.versions[0]))
        self.assertEqual(sorted(p.name for p in self.home.iterdir()), [".local"])

    def test_dest_and_inspect_install_together(self):
        dest = self.root / "flat/witchgrid-agent"
        inspect = dest.with_name("witchgrid-inspect")
        for agent, insp in ((0, 1), (2, 0)):
            result = self.run_script("--dest", dest, "--agent", self.versions[agent],
                                     "--inspect", self.versions[insp])
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual(digest(dest), digest(self.versions[agent]))
            self.assertEqual(digest(inspect), digest(self.versions[insp]))
        self.assertEqual(digest(inspect.with_name("witchgrid-inspect.prev")), digest(self.versions[1]))
        result = self.run_script("--rollback", "--dest", dest)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(digest(dest), digest(self.versions[0]))
        self.assertEqual(digest(inspect), digest(self.versions[1]))

    def test_restart_only_with_explicit_unit(self):
        self.install(0)
        self.install(1)
        self.assertFalse(self.calls.exists())
        self.install(2, "--restart-unit", "witchgrid-agent.service", "--user")
        self.assertEqual(self.calls.read_text(), "--user restart -- witchgrid-agent.service\n")
        result = self.run_script("--rollback", "--prefix", self.prefix,
                                 "--restart-unit", "witchgrid-agent.service")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.calls.read_text().splitlines()[-1], "restart -- witchgrid-agent.service")

    def test_crash_points_leave_the_old_binary_intact(self):
        for fault in ("after-temp-write", "after-prev", "before-rename"):
            with self.subTest(fault=fault):
                self.install(0)
                result = self.run_script("--prefix", self.prefix, "--agent", self.versions[1],
                                         "--no-inspect", fault=fault)
                self.assertEqual(result.returncode, -9, result.stderr)  # SIGKILLed mid-run
                self.assertEqual(digest(self.dest), digest(self.versions[0]))
                self.assertEqual(len(self.temporaries()), 1, self.listing())
                # The kept target is still a runnable executable.
                self.assertEqual(subprocess.run([self.dest]).returncode, 0)
                # The next run sweeps the stale temporary and completes.
                self.install(1)
                self.assertEqual(digest(self.dest), digest(self.versions[1]))
                self.assertEqual(digest(self.dest.with_name("witchgrid-agent.prev")), digest(self.versions[0]))
                self.assertEqual(self.temporaries(), [])
                shutil.rmtree(self.prefix)

    def test_rollback_crash_before_rename_keeps_current_binary(self):
        self.install(0)
        self.install(1)
        result = self.run_script("--rollback", "--prefix", self.prefix, fault="before-rename")
        self.assertEqual(result.returncode, -9)
        self.assertEqual(digest(self.dest), digest(self.versions[1]))
        self.assertEqual(digest(self.dest.with_name("witchgrid-agent.prev")), digest(self.versions[0]))
        result = self.run_script("--rollback", "--prefix", self.prefix)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(digest(self.dest), digest(self.versions[0]))

    def test_unwritable_directory_fails_without_partial_files(self):
        if os.geteuid() == 0:
            self.skipTest("root ignores directory permissions")
        self.install(0)
        self.dest.parent.chmod(0o555)
        self.addCleanup(self.dest.parent.chmod, 0o755)
        result = self.run_script("--prefix", self.prefix, "--agent", self.versions[1], "--no-inspect")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(digest(self.dest), digest(self.versions[0]))
        self.assertEqual(self.listing(), ["witchgrid-agent"])


if __name__ == "__main__":
    unittest.main()
