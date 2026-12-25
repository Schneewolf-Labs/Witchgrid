#!/usr/bin/python3 -I
"""Static check of packaging/ai.flammen.witchgrid-agent.plist with plistlib.

    /usr/bin/python3 -I tests/launchd_plist_test.py -v

Parses the plist (no launchctl, no macOS needed) and asserts the keys the
agent's zero-downtime restart and supervision depend on.
"""

import plistlib
import shlex
import unittest
from pathlib import Path

PLIST = Path(__file__).resolve().parents[1] / "packaging/ai.flammen.witchgrid-agent.plist"


class LaunchdPlist(unittest.TestCase):
    def setUp(self):
        with PLIST.open("rb") as f:
            self.plist = plistlib.load(f, fmt=plistlib.FMT_XML)

    def test_abandon_process_group(self):
        # Without it launchd kills the agent's whole process group on stop,
        # taking every inference service down with an agent restart.
        self.assertIs(self.plist["AbandonProcessGroup"], True)

    def test_label_and_lifecycle(self):
        self.assertEqual(self.plist["Label"], "ai.flammen.witchgrid-agent")
        self.assertIs(self.plist["RunAtLoad"], True)
        self.assertIs(self.plist["KeepAlive"], True)
        self.assertIsInstance(self.plist["ThrottleInterval"], int)
        self.assertEqual(self.plist["SoftResourceLimits"]["NumberOfFiles"], 65536)

    def test_program_execs_the_agent(self):
        argv = self.plist["ProgramArguments"]
        self.assertEqual(argv[:2], ["/bin/sh", "-c"])
        self.assertEqual(len(argv), 3)
        script = argv[2]
        shlex.split(script)  # balanced quoting
        self.assertIn('. "$HOME/.witchgrid/agent.env"', script)
        self.assertIn('exec "$HOME/.local/bin/witchgrid-agent"', script)
        self.assertNotIn("~", script)  # launchd does not expand ~

    def test_only_known_keys(self):
        self.assertLessEqual(
            set(self.plist),
            {"Label", "ProgramArguments", "RunAtLoad", "KeepAlive",
             "ThrottleInterval", "AbandonProcessGroup", "SoftResourceLimits"},
        )


if __name__ == "__main__":
    unittest.main()
