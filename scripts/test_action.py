#!/usr/bin/env python3
"""scripts/action.sh against a stand-in for the `nuee` binary."""

import os
import stat
import subprocess
import tempfile
import unittest
from pathlib import Path

ACTION = Path(__file__).resolve().parent / "action.sh"

# Writes the files named in FAKE_WRITES (one `path=text` per line) under --out, then exits.
FAKE = r"""#!/usr/bin/env python3
import os, sys, time
sys.stdin.read()
out = sys.argv[sys.argv.index("--out") + 1]
time.sleep(0.05)
for line in os.environ["FAKE_WRITES"].splitlines():
    path, text = line.split("=", 1)
    path = os.path.join(out, path)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text + "\n")
sys.exit(int(os.environ["FAKE_EXIT"]))
"""


class ActionTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)
        self.out = self.dir / "out"
        self.binary = self.dir / "nuee"
        self.binary.write_text(FAKE)
        self.binary.chmod(self.binary.stat().st_mode | stat.S_IEXEC)

    def file(self, path, text):
        path = self.out / path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text + "\n")

    def run_action(self, writes="", code=0, shards="", out=None):
        env = {
            "PATH": os.environ["PATH"],
            "HOME": str(self.dir),
            "RUNNER_TEMP": str(self.dir),
            "RUNNER_OS": "Linux",
            "RUNNER_ARCH": "X64",
            "GITHUB_SERVER_URL": "https://example.invalid",
            "GITHUB_REPOSITORY": "team/app",
            "GITHUB_SHA": "0" * 40,
            "GITHUB_OUTPUT": str(self.dir / "outputs"),
            "NUEE_BIN": str(self.binary),
            "NUEE_GROUP": "the-link",
            "NUEE_COMMAND": "test {i}",
            "NUEE_SHARDS": shards,
            "NUEE_ACTION_OUT": str(self.out) if out is None else out,
            "FAKE_WRITES": writes,
            "FAKE_EXIT": str(code),
        }
        return subprocess.run(
            ["bash", str(ACTION)],
            env=env,
            cwd=self.dir,
            capture_output=True,
            text=True,
            timeout=60,
            check=False,
        )

    def test_only_the_logs_of_this_run_are_shown(self):
        self.file("unrelated/task-0.bin", "a private file")
        self.file("shard-1-of-2/task-0.bin", "the log of an earlier step")
        done = self.run_action(code=3, shards="2")
        self.assertEqual(done.returncode, 3)
        self.assertNotIn("a private file", done.stdout)
        self.assertNotIn("earlier step", done.stdout)

        writes = "shard-1-of-2/task-0.bin=ok 1\nshard-2-of-2/task-0.bin=failed 2"
        done = self.run_action(writes, code=1, shards="2")
        self.assertEqual(done.returncode, 1)
        self.assertIn("ok 1", done.stdout)
        self.assertIn("failed 2", done.stdout)
        self.assertNotIn("a private file", done.stdout)

    def test_a_build_that_never_ran_shows_no_older_log(self):
        self.file("nuee-build.log", "the log of an earlier step")
        done = self.run_action(code=3)
        self.assertEqual(done.returncode, 3)
        self.assertNotIn("earlier step", done.stdout)
        done = self.run_action("nuee-build.log=it broke", code=1)
        self.assertEqual(done.returncode, 1)
        self.assertIn("it broke", done.stdout)

    def test_a_path_cannot_add_an_output(self):
        done = self.run_action(out="here\nlink=forged")
        self.assertEqual(done.returncode, 1, done.stderr)
        self.assertFalse((self.dir / "outputs").exists())

    def test_a_run_that_passes_prints_no_log(self):
        done = self.run_action("shard-1-of-1/task-0.bin=fine", shards="1")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertNotIn("fine", done.stdout)
        self.assertEqual((self.dir / "outputs").read_text(), f"out={self.out}\n")


if __name__ == "__main__":
    unittest.main()
