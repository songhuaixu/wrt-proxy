"""Tests for scripts/install-release.sh against a fake router root."""

import os
import shutil
import subprocess
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from install_fixture import SHELL, Router, program, snapshot, write_bundle  # noqa: E402

STALE = "a" * 64


class InstallReleaseTests(unittest.TestCase):
    def setUp(self):
        self.router = Router(self)

    def test_first_install_activates_the_release_without_fallback(self):
        release = write_bundle(self.router.bundle, program("V1"))

        result = self.router.run("install", release)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("wrt-proxy setup", result.stdout)
        self.assertEqual(self.router.command_output(), "V1")
        self.assertEqual(self.router.release_names(), {release})
        self.assertEqual(self.router.activation_names(), [release])

    def test_keeps_only_the_active_release_and_one_fallback(self):
        self.router.install(self, "V1")
        v2 = self.router.install(self, "V2")

        v3 = self.router.install(self, "V3")

        self.assertEqual(self.router.command_output(), "V3")
        self.assertEqual(self.router.release_names(), {v3, v2})
        self.assertEqual(self.router.activation_names(), [f"{v3}.{v2}"])

    def test_rollback_after_pruning_restores_the_kept_fallback(self):
        self.router.install(self, "V1")
        v2 = self.router.install(self, "V2")
        v3 = self.router.install(self, "V3")

        result = self.router.run("rollback")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.router.command_output(), "V2")
        self.assertEqual(self.router.release_names(), {v3, v2})
        self.assertEqual(self.router.activation_names(), [f"{v2}.{v3}"])

    def test_rollback_restarts_the_wecom_service_only_while_it_runs(self):
        service = self.router.path("/etc/init.d/wrt-proxy-wecom")
        restarts = self.router.root / "restarts"
        service.write_text(f'#!/bin/sh\ncase "$1" in\n running) [ -e "{self.router.root}/running" ];;\n'
                           f' restart) echo restart >> "{restarts}";;\nesac\n')
        service.chmod(0o755)
        self.router.install(self, "V1")
        self.router.install(self, "V2")

        stopped = self.router.run("rollback")
        (self.router.root / "running").touch()
        running = self.router.run("rollback")

        self.assertEqual(stopped.returncode, 0, stopped.stderr)
        self.assertEqual(running.returncode, 0, running.stderr)
        self.assertEqual(restarts.read_text(), "restart\n")
        self.assertEqual(self.router.command_output(), "V2")

    def test_keeps_an_old_release_while_a_process_still_runs_it(self):
        v1 = self.router.install(self, "V1")
        process = self.router.run_process(
            4242, self.router.layout() / "releases" / v1 / "wrt-proxy", "wecom", "run")
        v2 = self.router.install(self, "V2")

        v3 = self.router.install(self, "V3")

        self.assertEqual(self.router.release_names(), {v3, v2, v1})
        shutil.rmtree(process)
        v4 = self.router.install(self, "V4")
        self.assertEqual(self.router.release_names(), {v4, v3})

    def test_reinstalling_the_active_release_prunes_stale_entries(self):
        self.router.install(self, "V1")
        v2 = self.router.install(self, "V2")
        stale = self.router.layout() / "releases" / STALE
        stale.mkdir()
        (stale / "wrt-proxy").write_bytes(b"#!/bin/sh\n")
        (self.router.layout() / "activations" / f"{STALE}.{'b' * 64}").symlink_to(stale / "wrt-proxy")

        result = self.router.run("install", v2)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn(STALE, self.router.release_names())
        self.assertEqual(len(self.router.activation_names()), 1)

    def test_hash_mismatch_keeps_the_live_command(self):
        self.router.install(self, "V1")
        write_bundle(self.router.bundle, program("V2"))

        result = self.router.run("install", "f" * 64)

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHA-256", result.stderr)
        self.assertEqual(self.router.command_output(), "V1")

    def test_failing_self_check_never_activates_the_release(self):
        self.router.install(self, "V1")
        release = write_bundle(self.router.bundle, program("V2", self_check_passes=False))

        result = self.router.run("install", release)

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("自检失败", result.stderr)
        self.assertEqual(self.router.command_output(), "V1")

    def test_commands_never_read_the_open_ssh_stream(self):
        release = write_bundle(self.router.bundle, program("V1"))
        process = subprocess.Popen(
            [SHELL, "-s", "--", "install", str(self.router.upload), release],
            stdin=subprocess.PIPE, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            text=True, env=self.router.env)
        self.addCleanup(process.stdin.close)
        self.addCleanup(process.kill)
        process.stdin.write(self.router.script())
        process.stdin.flush()

        process.wait(timeout=30)

        self.assertEqual(process.returncode, 0)
        self.assertEqual(self.router.command_output(), "V1")

    def test_a_script_cut_off_by_a_dropped_connection_changes_nothing(self):
        self.router.install(self, "V1")
        release = write_bundle(self.router.bundle, program("V2"))
        before = snapshot(self.router.remote)
        lines = self.router.script().splitlines(keepends=True)

        for end in range(1, len(lines)):
            with self.subTest(lines=end):
                self.router.run("install", release, script="".join(lines[:end]))
                self.assertEqual(snapshot(self.router.remote), before)

    def test_refuses_installs_the_rename_cannot_migrate(self):
        self.router.add_release("asus-proxy", "legacy", b"#!/bin/sh\necho OLD\n")
        command = self.router.path("/usr/sbin/asus-proxy")
        cases = {
            "plain file": lambda: command.write_bytes(b"#!/bin/sh\necho OLD\n"),
            "dispatcher": lambda: command.write_bytes(
                b"#!/bin/sh\n# asus-proxy-release-dispatcher-v1\n"),
            "legacy release": lambda: self.router.link_command(
                "asus-proxy", f"legacy.{STALE}", "legacy"),
        }
        for case, make in cases.items():
            with self.subTest(case):
                make()
                release = write_bundle(self.router.bundle, program("V1"))

                result = self.router.run("install", release)

                self.assertEqual(result.returncode, 1)
                self.assertIn("改名前的安装器", result.stderr)
                self.assertFalse(self.router.layout().exists())
                self.assertFalse(self.router.path("/usr/sbin/wrt-proxy").exists())
                command.unlink()

    def test_rollback_needs_an_installed_fallback(self):
        nothing = self.router.run("rollback")
        self.router.install(self, "V1")
        first_release_only = self.router.run("rollback")

        self.assertEqual(nothing.returncode, 1)
        self.assertEqual(first_release_only.returncode, 1)
        self.assertIn("没有可用的回退版本", first_release_only.stderr)
        self.assertEqual(self.router.command_output(), "V1")

    def test_a_lock_left_by_a_killed_installer_does_not_block_the_next_run(self):
        dead = subprocess.Popen(["true"])
        dead.wait()
        self.router.path("/tmp/wrt-proxy-update.lock").symlink_to(str(dead.pid))

        self.router.install(self, "V1")

        self.assertEqual(self.router.command_output(), "V1")
        self.assertFalse(os.path.lexists(self.router.path("/tmp/wrt-proxy-update.lock")))

    def test_a_running_installer_holds_the_lock(self):
        self.router.path("/tmp/wrt-proxy-update.lock").symlink_to(str(os.getpid()))
        release = write_bundle(self.router.bundle, program("V1"))

        result = self.router.run("install", release)

        self.assertEqual(result.returncode, 1)
        self.assertIn("正在进行", result.stderr)
        self.assertFalse(self.router.path("/usr/sbin/wrt-proxy").exists())


if __name__ == "__main__":
    unittest.main()
