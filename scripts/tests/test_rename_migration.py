"""Tests for the installer's switch between asus-proxy and wrt-proxy."""

import hashlib
import os
import signal
import subprocess
import sys
import unittest
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from install_fixture import (  # noqa: E402
    OLD_CONFIG, OLD_MIHOMO, SHELL, Router, bundle_bytes, release_program, version,
)

N_BUNDLE = bundle_bytes(release_program("wrt-proxy", "N1"))
N = hashlib.sha256(N_BUNDLE).hexdigest()
N2_BUNDLE = bundle_bytes(release_program("wrt-proxy", "N2"))
N2 = hashlib.sha256(N2_BUNDLE).hexdigest()
# A service script without the managed marker, as found on an RT-ACRH17: it
# loads the runtime config of the old name and carries its own edits.
UNMANAGED_MIHOMO = """#!/bin/sh /etc/rc.common
START=96
STOP=10
USE_PROCD=1
start_service() {
 config=/etc/mihomo/config.json
 [ ! -f /var/run/asus-proxy/config.json ] || config=/var/run/asus-proxy/config.json
 procd_open_instance
 procd_set_param command /usr/bin/mihomo -d /etc/mihomo -f "$config"
 procd_set_param env GOMEMLIMIT=32MiB GOGC=50 GOMAXPROCS=2
 procd_set_param respawn 3600 5 3
 procd_set_param stdout 0
 procd_set_param stderr 0
 procd_set_param limits core=0
 procd_close_instance
}
"""
ALL_ON = {"proxy": True, "autostart": True, "wecom": True, "wecom running": True, "monitor": True}
ALL_OFF = dict.fromkeys(ALL_ON, False)
FORWARD_CALLS = [
    "asus-proxy --self-check",
    "wrt-proxy --self-check",
    "wrt-proxy setup",
    "asus-proxy monitor status",
    "asus-proxy monitor stop",
    "asus-proxy wecom disable",
    "asus-proxy stop",
    "asus-proxy autostart disable",
    "wrt-proxy autostart enable",
    "wrt-proxy start",
    "wrt-proxy wecom enable",
    "wrt-proxy monitor start",
]
BACK_CALLS = [
    "asus-proxy --self-check",
    "wrt-proxy monitor status",
    "wrt-proxy monitor stop",
    "wrt-proxy wecom disable",
    "wrt-proxy stop",
    "wrt-proxy autostart disable",
    "asus-proxy autostart enable",
    "asus-proxy start",
    "asus-proxy wecom enable",
    "asus-proxy monitor start",
]


def upload(router, bundle=N_BUNDLE):
    router.bundle.write_bytes(bundle)


def old_router(test, **states):
    router = Router(test)
    router.old_install(**states)
    upload(router)
    return router


def migrated(router):
    router.old_install()
    upload(router)
    result = router.run("install", N)
    assert result.returncode == 0, result.stdout + result.stderr
    router.calls_log.unlink()


def name_in_arguments(router, pid, name):
    """Runs a program from elsewhere whose arguments name layout `name`, as the
    installer's own scan of the process list does."""
    router.run_process(pid, "/bin/busybox", "grep", "-F", f" {router.layout(name)}/")


class MigrationTests(unittest.TestCase):
    def migrate(self, router, **settings):
        result = router.run("install", N, **settings)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def assert_not_migrated(self, router):
        self.assertEqual(router.states("asus-proxy"), ALL_ON)
        self.assertEqual(router.states("wrt-proxy")["proxy"], False)
        self.assertFalse(os.path.lexists(router.path("/usr/sbin/wrt-proxy")))
        self.assertFalse(router.path("/usr/libexec/wrt-proxy/switch").exists())
        self.assertEqual(router.command_output("asus-proxy"), "A")

    def test_migration_moves_services_config_and_links_to_the_new_name(self):
        router = old_router(self)

        self.migrate(router)

        self.assertEqual(router.calls(), FORWARD_CALLS)
        self.assertEqual(router.states("wrt-proxy"), ALL_ON)
        self.assertEqual(router.states("asus-proxy"), ALL_OFF)
        for suffix, (mode, data) in OLD_CONFIG.items():
            old, new = router.path(f"/etc/asus-proxy-{suffix}"), router.path(f"/etc/wrt-proxy-{suffix}")
            self.assertEqual((new.read_bytes(), new.stat().st_mode & 0o777), (data, mode))
            self.assertEqual((old.read_bytes(), old.stat().st_mtime), (data, 1_700_000_000))
        self.assertFalse(router.path("/etc/wrt-proxy-unrelated").exists())
        self.assertEqual(router.command_output("wrt-proxy"), "N1")
        self.assertEqual(os.readlink(router.path("/usr/sbin/asus-proxy")),
                         str(router.path("/usr/sbin/wrt-proxy")))
        self.assertEqual(router.activation_names(), [f"{N}.asus-proxy"])
        self.assertEqual(router.release_names("asus-proxy"), {version("A")})
        self.assertEqual(router.activation_names("asus-proxy"), [version("A")])
        self.assertEqual(subprocess.run([str(router.layout() / "asus-proxy")], capture_output=True,
                                        text=True, env=router.env).stdout.strip(), "A")
        self.assertEqual(router.path("/etc/init.d/mihomo-lite").read_text(),
                         OLD_MIHOMO.replace("asus-proxy", "wrt-proxy"))
        self.assertFalse(router.path("/usr/libexec/wrt-proxy/switch").exists())

    def test_each_service_keeps_its_state_under_the_new_name(self):
        for case in ("proxy", "autostart", "wecom", "monitor"):
            with self.subTest(only=case):
                router = old_router(self, **{key: key == case for key in
                                            ("proxy", "autostart", "wecom", "monitor")})
                before = router.states("asus-proxy")

                self.migrate(router)

                self.assertEqual(router.states("wrt-proxy"), before)
                self.assertEqual(router.states("asus-proxy"), ALL_OFF)

    def test_an_install_that_never_ran_setup_skips_setup_stop_and_autostart(self):
        router = old_router(self, proxy=False, autostart=False, wecom=False, monitor=False,
                            set_up=False)

        self.migrate(router)

        self.assertEqual(router.calls(), [
            "asus-proxy --self-check", "wrt-proxy --self-check", "asus-proxy monitor status",
            "asus-proxy monitor stop", "asus-proxy wecom disable",
        ])
        self.assertEqual(router.command_output("asus-proxy"), "N1")

    def test_reinstalling_the_same_release_leaves_old_programs_and_new_config_alone(self):
        router = old_router(self)
        self.migrate(router)
        router.path("/etc/wrt-proxy-device-name").write_text("书房路由器\n")
        router.calls_log.unlink()

        self.migrate(router)

        self.assertEqual(router.calls("asus-proxy"), [])
        self.assertEqual(router.path("/etc/wrt-proxy-device-name").read_text(), "书房路由器\n")
        self.assertEqual(router.states("wrt-proxy"), ALL_ON)

    def test_a_failed_stop_restores_the_old_services(self):
        failures = {
            "monitor stop": {"FAKE_FAIL": "asus-proxy monitor stop"},
            "wecom disable": {"FAKE_FAIL": "asus-proxy wecom disable"},
            "stop": {"FAKE_FAIL": "asus-proxy stop"},
            "autostart disable": {"FAKE_FAIL": "asus-proxy autostart disable"},
            "nft table left": {"FAKE_KEEP": "table"},
            "policy rule left": {"FAKE_KEEP": "rule"},
        }
        for case, settings in failures.items():
            with self.subTest(case):
                router = old_router(self)

                result = router.run("install", N, **settings)

                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("未迁移", result.stdout)
                self.assert_not_migrated(router)

    def test_a_commit_that_cannot_place_the_new_command_restores_the_old_services(self):
        router = old_router(self)
        sbin = router.path("/usr/sbin")
        # The stage and the old fallback slot succeed; /usr/sbin refuses the link.
        sbin.chmod(0o555)
        self.addCleanup(sbin.chmod, 0o755)

        result = router.run("install", N)

        self.assertEqual(result.returncode, 1, result.stdout)
        self.assert_not_migrated(router)

    def test_a_restore_that_fails_keeps_the_record_so_the_next_run_carries_the_old_states(self):
        router = old_router(self)
        first = router.run("install", N, FAKE_FAIL="asus-proxy stop,asus-proxy wecom enable")
        self.assertEqual(first.returncode, 1)
        self.assertTrue(router.path("/usr/libexec/wrt-proxy/switch").exists())
        self.assertFalse(router.states("asus-proxy")["wecom"])

        # WeCom under the old name still does not come back; the rerun migrates.
        self.migrate(router, FAKE_FAIL="asus-proxy wecom enable")

        self.assertEqual(router.states("wrt-proxy"), ALL_ON)
        self.assertFalse(router.path("/usr/libexec/wrt-proxy/switch").exists())

    def test_a_service_that_fails_to_start_is_listed_without_undoing_the_switch(self):
        router = old_router(self)

        result = router.run("install", N, FAKE_FAIL="wrt-proxy start")

        self.assertEqual(result.returncode, 1)
        self.assertIn("wrt-proxy start", result.stdout)
        self.assertIn("--rollback", result.stdout)
        self.assertEqual(router.states("wrt-proxy"), {**ALL_ON, "proxy": False})
        self.assertEqual(router.command_output("asus-proxy"), "N1")
        self.assertFalse(router.path("/usr/libexec/wrt-proxy/switch").exists())

    def test_refuses_while_a_panel_runs_the_old_release(self):
        router = old_router(self)
        a_bin = router.layout("asus-proxy") / "releases" / version("A") / "asus-proxy"
        router.run_process(301, a_bin, "wecom", "run")
        router.run_process(302, a_bin, "usage", "run")
        router.run_process(303, a_bin)

        refused = router.run("install", N)

        self.assertEqual(refused.returncode, 1)
        self.assertIn("303", refused.stderr)
        self.assertNotIn("301", refused.stderr)
        self.assert_not_migrated(router)

    def test_services_running_the_old_release_do_not_block_the_migration(self):
        router = old_router(self)
        a_bin = router.layout("asus-proxy") / "releases" / version("A") / "asus-proxy"
        router.run_process(301, a_bin, "wecom", "run")
        router.run_process(302, a_bin, "usage", "run")

        self.migrate(router)

        self.assertEqual(router.states("wrt-proxy"), ALL_ON)

    def test_a_process_that_only_names_the_old_directory_does_not_block_the_migration(self):
        router = old_router(self)
        name_in_arguments(router, 304, "asus-proxy")

        self.migrate(router)

        self.assertEqual(router.states("wrt-proxy"), ALL_ON)

    def test_a_dropped_ssh_session_does_not_stop_the_switch(self):
        router = old_router(self)
        env = {**router.env, "FAKE_HOLD": "asus-proxy stop"}
        process = subprocess.Popen(
            [SHELL, "-s", "--", "install", str(router.upload), N], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, env=env,
            start_new_session=True)
        self.addCleanup(process.kill)
        process.stdin.write(router.script())
        process.stdin.close()
        while "正在切换服务" not in process.stdout.readline():
            pass

        # The session goes away while the old proxy is stopping.
        process.stdout.close()
        process.stderr.close()
        os.killpg(process.pid, signal.SIGHUP)
        router.release_flag.touch()
        process.wait(timeout=60)

        self.assertEqual(process.returncode, 0)
        self.assertEqual(router.states("wrt-proxy"), ALL_ON)
        log = router.path("/tmp/wrt-proxy-switch.log").read_text()
        self.assertIn("> wrt-proxy monitor start", log)
        self.assertIn(f"已迁移到 wrt-proxy 版本 {N}", log)

    def test_a_service_script_this_tool_did_not_write_follows_the_runtime_config(self):
        router = old_router(self)
        script = router.path("/etc/init.d/mihomo-lite")
        script.write_text(UNMANAGED_MIHOMO)

        self.migrate(router)
        migrated_script = script.read_text()
        rolled_back = router.run("rollback")

        self.assertEqual(migrated_script, UNMANAGED_MIHOMO.replace(
            "/var/run/asus-proxy/config.json", "/var/run/wrt-proxy/config.json"))
        self.assertEqual(rolled_back.returncode, 0, rolled_back.stdout + rolled_back.stderr)
        self.assertEqual(script.read_text(), UNMANAGED_MIHOMO)


class RollbackTests(unittest.TestCase):
    def setUp(self):
        self.router = Router(self)
        migrated(self.router)

    def run_ok(self, operation, expected="", **settings):
        result = self.router.run(operation, expected, **settings)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return result

    def upgrade(self, bundle, expected):
        upload(self.router, bundle)
        return self.run_ok("install", expected)

    def test_rollback_switches_back_to_the_old_release_and_keeps_the_new_files(self):
        router = self.router
        router.path("/etc/wrt-proxy-device-name").write_text("书房路由器\n")

        self.run_ok("rollback")

        self.assertEqual(router.calls(), BACK_CALLS)
        self.assertEqual(router.states("asus-proxy"), ALL_ON)
        self.assertEqual(router.states("wrt-proxy"), ALL_OFF)
        self.assertEqual(router.command_output("asus-proxy"), "A")
        self.assertEqual(os.readlink(router.path("/usr/sbin/asus-proxy")),
                         str(router.layout("asus-proxy") / "activations" / version("A")))
        self.assertFalse(os.path.lexists(router.path("/usr/sbin/wrt-proxy")))
        self.assertEqual(router.activation_names(), [])
        self.assertEqual(router.release_names(), {N})
        self.assertEqual(router.path("/etc/init.d/mihomo-lite").read_text(), OLD_MIHOMO)
        for suffix, (mode, data) in OLD_CONFIG.items():
            self.assertEqual(router.path(f"/etc/asus-proxy-{suffix}").read_bytes(), data)
        self.assertEqual(router.path("/etc/wrt-proxy-device-name").read_text(), "书房路由器\n")
        self.assertFalse(router.path("/usr/libexec/wrt-proxy/switch").exists())

    def test_rollback_reads_autostart_as_off_while_the_flag_file_exists(self):
        router = self.router
        # wrt-proxy keeps its boot script enabled and marks autostart off with a file.
        router.path("/etc/wrt-proxy-autostart-off").write_text("")

        self.run_ok("rollback")

        self.assertNotIn("asus-proxy autostart enable", router.calls())
        self.assertEqual(router.states("asus-proxy"), {**ALL_ON, "autostart": False})

    def test_a_second_rollback_changes_nothing(self):
        self.run_ok("rollback")
        before = self.router.end_state()
        self.router.calls_log.unlink()

        again = self.run_ok("rollback")

        self.assertIn("没有更早的版本", again.stdout)
        self.assertEqual(self.router.calls(), [])
        self.assertEqual(self.router.end_state(), before)

    def test_rollback_is_refused_on_an_install_that_never_migrated(self):
        router = old_router(self)

        result = router.run("rollback")

        self.assertEqual(result.returncode, 1)
        self.assertIn("改名前的 asus-proxy 安装", result.stderr)
        self.assertEqual(router.states("asus-proxy"), ALL_ON)

    def test_upgrading_after_a_rollback_migrates_again_with_the_old_changes(self):
        router = self.router
        stored = (router.layout() / "releases" / N / "wrt-proxy").stat().st_ino
        self.run_ok("rollback")
        router.path("/etc/asus-proxy-device-name").write_text("阳台路由器\n")

        self.upgrade(N_BUNDLE, N)

        self.assertEqual(router.states("wrt-proxy"), ALL_ON)
        self.assertEqual(router.path("/etc/wrt-proxy-device-name").read_text(), "阳台路由器\n")
        self.assertEqual((router.layout() / "releases" / N / "wrt-proxy").stat().st_ino, stored)
        self.assertEqual(router.activation_names(), [f"{N}.asus-proxy"])

    def test_a_setting_turned_off_after_the_rollback_stays_off_after_the_next_upgrade(self):
        router = self.router
        router.path("/etc/wrt-proxy-wecom-muted-node").write_text("1\n")
        router.path("/etc/wrt-proxy-wecom-history.jsonl").write_text("{}\n")
        self.run_ok("rollback")
        # The old release closes the SOCKS entry by deleting its credentials.
        router.path("/etc/asus-proxy-vpn-socks").unlink()

        self.upgrade(N_BUNDLE, N)

        self.assertFalse(os.path.lexists(router.path("/etc/wrt-proxy-vpn-socks")))
        self.assertFalse(os.path.lexists(router.path("/etc/wrt-proxy-wecom-muted-node")))
        self.assertEqual(router.path("/etc/wrt-proxy-wecom.json").read_bytes(), OLD_CONFIG["wecom.json"][1])
        self.assertEqual(router.path("/etc/wrt-proxy-wecom-history.jsonl").read_text(), "{}\n")
        self.assertEqual(router.path("/etc/wrt-proxy-usage.json").read_bytes(), OLD_CONFIG["usage.json"][1])
        self.assertEqual(router.path("/etc/wrt-proxy-device-name").read_bytes(), OLD_CONFIG["device-name"][1])

    def test_migrate_roll_back_migrate_again_then_upgrade_ends_with_only_the_new_name(self):
        router = self.router

        self.run_ok("rollback")
        self.assertEqual(router.states("asus-proxy"), ALL_ON)
        self.upgrade(N_BUNDLE, N)
        self.assertEqual(router.states("wrt-proxy"), ALL_ON)
        self.upgrade(N2_BUNDLE, N2)

        self.assertEqual(router.states("wrt-proxy"), ALL_ON)
        self.assertEqual(router.states("asus-proxy"), ALL_OFF)
        self.assertEqual(router.command_output(), "N2")
        self.assertEqual(sorted(path.name for path in router.path("/usr/sbin").iterdir()), ["wrt-proxy"])
        self.assertEqual(sorted(path.name for path in router.path("/usr/libexec").iterdir()), ["wrt-proxy"])
        self.assertEqual(sorted(path.name for path in router.path("/etc/init.d").iterdir()),
                         ["mihomo-lite", "wrt-proxy", "wrt-proxy-wecom"])
        self.assertEqual(router.path("/etc/crontabs/root").read_text(),
                         "*/5 * * * * /usr/sbin/wrt-proxy memory-log\n")
        self.assertEqual(sorted(path.name for path in router.path("/etc").glob("*proxy-*")),
                         sorted(f"wrt-proxy-{suffix}" for suffix in OLD_CONFIG))

    def test_the_next_upgrade_deletes_what_the_old_name_left(self):
        router = self.router
        router.path("/etc/.asus-proxy-draft").write_text("left by a crash\n")

        self.upgrade(N2_BUNDLE, N2)

        self.assertEqual(router.activation_names(), [f"{N2}.{N}"])
        self.assertEqual(router.states("wrt-proxy"), ALL_ON)
        for path in ("/usr/sbin/asus-proxy", "/usr/libexec/asus-proxy", "/usr/libexec/wrt-proxy/asus-proxy",
                     "/etc/init.d/asus-proxy", "/etc/init.d/asus-proxy-wecom", "/etc/.asus-proxy-draft",
                     *(f"/etc/asus-proxy-{suffix}" for suffix in OLD_CONFIG)):
            self.assertFalse(os.path.lexists(router.path(path)), path)
        self.assertTrue(router.path("/etc/unrelated").exists())
        self.assertEqual(router.path("/etc/init.d/mihomo-lite").read_text(),
                         OLD_MIHOMO.replace("asus-proxy", "wrt-proxy"))
        self.run_ok("rollback")
        self.assertEqual(router.command_output(), "N1")

    def test_the_cleanup_waits_while_the_old_release_runs_and_keeps_enabled_old_scripts(self):
        router = self.router
        a_bin = router.layout("asus-proxy") / "releases" / version("A") / "asus-proxy"
        panel = router.run_process(401, a_bin)
        os.symlink("../init.d/asus-proxy-wecom", router.path("/etc/rc.d/S99asus-proxy-wecom"))

        deferred = self.upgrade(N2_BUNDLE, N2)
        panel_left = router.layout("asus-proxy").exists()
        (panel / "exe").unlink()
        (panel / "cmdline").unlink()
        panel.rmdir()
        cleaned = self.upgrade(N2_BUNDLE, N2)

        self.assertIn("下次安装时清理", deferred.stdout)
        self.assertTrue(panel_left)
        self.assertIn("已保留", cleaned.stdout)
        self.assertFalse(router.layout("asus-proxy").exists())
        self.assertTrue(router.path("/etc/init.d/asus-proxy-wecom").exists())
        self.assertFalse(router.path("/etc/init.d/asus-proxy").exists())

    def test_a_failed_stop_keeps_the_new_release_running(self):
        for failing in ("wrt-proxy wecom disable", "wrt-proxy stop"):
            with self.subTest(failing):
                router = Router(self)
                migrated(router)

                result = router.run("rollback", FAKE_FAIL=failing)

                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("未回退", result.stdout)
                self.assertEqual(router.states("wrt-proxy"), ALL_ON)
                self.assertEqual(router.states("asus-proxy"), ALL_OFF)
                self.assertEqual(router.command_output("asus-proxy"), "N1")
                self.assertFalse(router.path("/usr/libexec/wrt-proxy/switch").exists())

    def test_an_old_service_that_fails_to_start_is_listed_after_the_rollback(self):
        result = self.router.run("rollback", FAKE_FAIL="asus-proxy start")

        self.assertEqual(result.returncode, 1)
        self.assertIn("asus-proxy start", result.stdout)
        self.assertEqual(self.router.states("asus-proxy"), {**ALL_ON, "proxy": False})
        self.assertEqual(self.router.command_output("asus-proxy"), "A")
        self.assertFalse(self.router.path("/usr/libexec/wrt-proxy/switch").exists())

    def test_refuses_while_a_panel_runs_the_new_release(self):
        self.router.run_process(501, self.router.layout() / "releases" / N / "wrt-proxy")

        result = self.router.run("rollback")

        self.assertEqual(result.returncode, 1)
        self.assertIn("501", result.stderr)
        self.assertEqual(self.router.states("wrt-proxy"), ALL_ON)

    def test_a_process_that_only_names_the_new_directory_does_not_block_the_rollback(self):
        name_in_arguments(self.router, 502, "wrt-proxy")

        self.run_ok("rollback")

        self.assertEqual(self.router.command_output("asus-proxy"), "A")

    def test_a_process_that_only_names_the_old_directory_does_not_hold_back_the_cleanup(self):
        name_in_arguments(self.router, 402, "asus-proxy")

        result = self.upgrade(N2_BUNDLE, N2)

        self.assertNotIn("下次安装时清理", result.stdout)
        self.assertFalse(os.path.lexists(self.router.path("/usr/libexec/asus-proxy")))

    def test_refuses_an_old_release_that_fails_its_check(self):
        a_bin = self.router.layout("asus-proxy") / "releases" / version("A") / "asus-proxy"
        a_bin.unlink()
        a_bin.write_bytes(release_program("asus-proxy", "tampered"))
        a_bin.chmod(0o755)

        result = self.router.run("rollback")

        self.assertEqual(result.returncode, 1)
        self.assertEqual(self.router.calls(), [])
        self.assertEqual(self.router.states("wrt-proxy"), ALL_ON)


class CrashTests(unittest.TestCase):
    """Kills the installer at every external call, with and without a power
    cut after it, and reruns it. The end state must match an uninterrupted run."""

    def sweep(self, prepare, operation, expected=""):
        template = Router(self)
        prepare(template)

        def fresh():
            router = Router(self)
            router.adopt(template)
            return router

        reference = fresh()
        counted = reference.run(operation, expected, crash_at=0)
        self.assertEqual(counted.returncode, 0, counted.stdout + counted.stderr)
        calls = int(reference.counter.read_text())
        want = reference.end_state()

        def interrupted(point, power_cut):
            router = fresh()
            name = f"call {point}{' + power cut' if power_cut else ''}"
            crashed = router.run(operation, expected, crash_at=point)
            if crashed.returncode != -signal.SIGKILL:
                return f"{name}: not killed, exit {crashed.returncode}"
            problems = router.invariant_violations()
            if power_cut:
                bundle = router.bundle.read_bytes() if router.bundle.exists() else N_BUNDLE
                router.power_cycle()
                upload(router, bundle)
                problems += [f"after boot: {problem}" for problem in router.invariant_violations()]
            rerun = router.run(operation, expected)
            if rerun.returncode != 0:
                problems.append(f"rerun exit {rerun.returncode}: {rerun.stdout[-600:]}{rerun.stderr}")
            got = router.end_state()
            if got != want:
                differing = sorted(key for key in set(got) | set(want) if got.get(key) != want.get(key))
                problems.append(f"end state differs at {differing}")
            return f"{name}: {problems}" if problems else None

        points = [(point, cut) for point in range(1, calls + 1) for cut in (False, True)]
        with ThreadPoolExecutor(max_workers=os.cpu_count() or 1) as pool:
            failures = [failure for failure in pool.map(lambda args: interrupted(*args), points)
                        if failure]
        self.assertGreater(calls, 20)
        self.assertEqual(failures[:3], [], f"{len(failures)} of {len(points)} interruptions fail")

    def test_migration_survives_a_crash_or_power_cut_at_any_call(self):
        def prepare(router):
            router.old_install()
            upload(router)

        self.sweep(prepare, "install", N)

    def test_rollback_survives_a_crash_or_power_cut_at_any_call(self):
        self.sweep(migrated, "rollback")

    def test_the_upgrade_that_cleans_old_names_survives_a_crash_or_power_cut_at_any_call(self):
        def prepare(router):
            migrated(router)
            upload(router, N2_BUNDLE)

        self.sweep(prepare, "install", N2)


if __name__ == "__main__":
    unittest.main()
