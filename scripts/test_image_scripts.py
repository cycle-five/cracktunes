"""wait_for_image.sh and image_retag.sh, against stand-ins for `gh` and `docker`."""

import os
import pathlib
import subprocess
import tempfile
import unittest

HERE = pathlib.Path(__file__).resolve().parent
IMAGE = "ghcr.io/cycle-five/cracktunes"

# Each poll reads the next state; the last one repeats.
GH = """#!/bin/sh
n=$(cat "$D/polls" 2>/dev/null || echo 0); echo $((n + 1)) > "$D/polls"
set -- $STATES; [ "$n" -lt $# ] && shift "$n" || shift $(($# - 1)); echo "$1"
"""
# `inspect` succeeds for an image once PUSHED_AT polls have passed.
DOCKER = """#!/bin/sh
echo "$@" >> "$D/calls"
case "$3" in inspect)
  case "$4" in *-migrate:*) at=$MIGRATE_AT ;; *) at=$BOT_AT ;; esac
  [ "$(cat "$D/polls")" -ge "$at" ] ;; esac
"""
NEVER = "999"


class ImageScripts(unittest.TestCase):
    def setUp(self):
        self.dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.dir.cleanup)
        for name, body in (("gh", GH), ("docker", DOCKER)):
            path = pathlib.Path(self.dir.name, name)
            path.write_text(body)
            path.chmod(0o755)

    def run_script(self, script, *args, **env):
        return subprocess.run(
            [HERE / script, *args],
            env={
                "PATH": f"{self.dir.name}:{os.environ['PATH']}",
                "D": self.dir.name,
                "POLL_SECONDS": "0",
                "GRACE_POLLS": "3",
                **env,
            },
            capture_output=True,
            text=True,
            timeout=20,
        )

    def wait(self, states, bot_at, migrate_at):
        done = self.run_script(
            "wait_for_image.sh", "abc", STATES=states, BOT_AT=bot_at, MIGRATE_AT=migrate_at
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        polls = int(pathlib.Path(self.dir.name, "polls").read_text())
        return done.stdout, polls

    def test_waits_for_both_images(self):
        self.assertEqual(self.wait("in_progress", "4", "2"), ("found=true\n", 4))

    def test_images_pushed_by_a_run_that_has_ended_are_found(self):
        self.assertEqual(self.wait("completed", "1", "1"), ("found=true\n", 1))

    def test_a_run_that_ends_without_the_images_is_not_waited_for(self):
        self.assertEqual(self.wait("in_progress completed", NEVER, "1"), ("found=false\n", 2))

    def test_a_commit_with_no_run_gets_a_grace_period(self):
        self.assertEqual(self.wait("none", NEVER, NEVER), ("found=false\n", 3))
        os.remove(pathlib.Path(self.dir.name, "polls"))
        self.assertEqual(self.wait("none none in_progress", "5", "5"), ("found=true\n", 5))

    def test_retag_names_both_images(self):
        done = self.run_script("image_retag.sh", "abc", "v1.2.3", "latest")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(
            pathlib.Path(self.dir.name, "calls").read_text().splitlines(),
            [
                f"buildx imagetools create --tag {i}:v1.2.3 --tag {i}:latest {i}:sha-abc"
                for i in (IMAGE, f"{IMAGE}-migrate")
            ],
        )

    def test_retag_without_a_name_is_refused(self):
        self.assertEqual(self.run_script("image_retag.sh", "abc").returncode, 2)


if __name__ == "__main__":
    unittest.main()
