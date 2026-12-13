#!/usr/bin/env python3
"""Compare ARMv7 panel binaries on an OpenWrt router over SSH.

The router is the SSH destination in --target or WRT_PROXY_BENCH_TARGET, for
example root@192.0.2.1 or a Host alias from ~/.ssh/config. SSH runs with
BatchMode, so key authentication or an open ControlMaster connection must be in
place; pass more ssh options with --ssh-option or WRT_PROXY_BENCH_SSH_OPTIONS.

Binaries go to /tmp/wrt-proxy-bench only; the installed wrt-proxy is untouched
and every query is read-only. Runs alternate between binaries.

--mode panel (default) drives the panel against a slow fake backend.
--mode queries runs read-only tui-api queries against the real Mihomo under
busybox `time -v`, whose wait4 rusage includes reaped children such as curl.
"""

import argparse
import fcntl
import json
import os
import re
from pathlib import Path
import shlex
import struct
import subprocess
import termios
import time

from bench_panel import drain, read_until, summary

WORK = "/tmp/wrt-proxy-bench"
# A run stops below this much available memory. Each run also needs room for
# one binary in tmpfs and a panel.
MIN_AVAILABLE_KIB = 18432
RUN_HEADROOM_KIB = 4096
HEADROOM_WAIT_SECONDS = 300
MAX_ABANDONED_RUNS = 10
# Holds proxy-selection open while /tmp/wrt-proxy-bench/hold names a duration.
SLOW_BACKEND = r"""#!/bin/sh
case "$*" in
  'tui-api v1 version') echo '{"version":1}' ;;
  'tui-api v1 dashboard')
    echo '{"active":true,"mihomo":true,"available_kib":41984,"subscription":"benchsub"}' ;;
  'tui-api v1 vpn-status') echo '{"phase":"disconnected"}' ;;
  'tui-api v1 proxy-selection')
    [ -f /tmp/wrt-proxy-bench/hold ] && sleep "$(cat /tmp/wrt-proxy-bench/hold)"
    echo '{"node":"BenchNodeA","mode":"fixed"}' ;;
  *) echo 'unsupported' >&2; exit 2 ;;
esac
"""
# Prints panel CPU ticks, context switches summed over its threads, VmRSS,
# MemAvailable, and how many held backend reads are running.
SAMPLE = r"""
pid=$(pidof {name}); set -- $(cut -d')' -f2 /proc/$pid/stat)
switches=$(cat /proc/$pid/task/*/status | awk '/ctxt_switches/ {{n += $2}} END {{print n}}')
echo "$(( ${{12}} + ${{13}} )) $switches $(awk '/VmRSS/ {{print $2}}' /proc/$pid/status)" \
  "$(awk '/MemAvailable/ {{print $2}}' /proc/meminfo)" "$(ps w | grep -c '[s]low-backend tui-api')"
"""


QUERIES = ("proxy-selection", "nodes", "node-groups")
# busybox `time -v` labels; CPU is user + system over the whole reaped tree.
TIME_FIELDS = {
    # busybox prints "0m 0.21s" (or "1h 2m 3s"); GNU time prints "0:00.21".
    "wall_ms": r"Elapsed \(wall clock\) time.*: (?:(\d+)h )?(\d+)m ([\d.]+)s",
    "user_s": r"User time \(seconds\): ([\d.]+)",
    "system_s": r"System time \(seconds\): ([\d.]+)",
    "max_rss_kib": r"Maximum resident set size \(kbytes\): (\d+)",
}


class LowMemory(Exception):
    pass


class Router:
    def __init__(self, target, ssh_options):
        self.options = ["ssh", "-o", "BatchMode=yes", *ssh_options]
        self.target = target
        if subprocess.run([*self.options, self.target, "true"], stdin=subprocess.DEVNULL,
                          capture_output=True, timeout=30).returncode:
            raise SystemExit(f"无法通过 SSH 连接 {target}。请先配置密钥登录或打开 ControlMaster 连接。")

    def run(self, script, data=None, timeout=30):
        result = subprocess.run([*self.options, self.target, script], input=data,
                                capture_output=True, timeout=timeout)
        if result.returncode:
            raise RuntimeError(f"router command failed: {result.stderr.decode()[-300:]}")
        return result.stdout.decode()

    def available(self):
        return int(self.run("awk '/MemAvailable/ {print $2}' /proc/meminfo"))

    def wait_for_headroom(self):
        deadline = time.monotonic() + HEADROOM_WAIT_SECONDS
        while (available := self.available()) < MIN_AVAILABLE_KIB + RUN_HEADROOM_KIB:
            if time.monotonic() > deadline:
                raise SystemExit(f"路由器可用内存 {available} KiB，{HEADROOM_WAIT_SECONDS} 秒内"
                                 f"未回到 {MIN_AVAILABLE_KIB + RUN_HEADROOM_KIB} KiB，停止。")
            time.sleep(5)
        return available


def start_panel(router, name, argv):
    primary, secondary = os.openpty()
    fcntl.ioctl(secondary, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    child = subprocess.Popen(
        [*router.options, "-tt", router.target,
         f"cd {WORK} && TERM=xterm-256color exec ./{name} {argv}"],
        stdin=secondary, stdout=secondary, stderr=secondary, start_new_session=True,
    )
    os.close(secondary)
    return child, primary


def stop_panel(child, fd):
    os.write(fd, b"q")
    try:
        child.wait(timeout=10)
    except subprocess.TimeoutExpired:
        child.kill()
        child.wait()
    os.close(fd)


def sample(router, name, seconds):
    script = SAMPLE.format(name=name)
    values = [int(v) for v in router.run(f"{script}\nsleep {seconds}\n{script}").split()]
    first, last = values[:5], values[5:]
    if min(first[3], last[3]) < MIN_AVAILABLE_KIB:
        raise LowMemory(min(first[3], last[3]))
    return {
        # USER_HZ is 100 on the router.
        "cpu_ms_per_s": (last[0] - first[0]) * 10 / seconds,
        "switches_per_s": (last[1] - first[1]) / seconds,
        "rss_kib": last[2],
        "held_reads": min(first[4], last[4]),
    }


def panel_run(router, name, inflight, idle):
    result = {}
    router.run(f"rm -f {WORK}/hold")
    started = time.perf_counter()
    child, fd = start_panel(router, name, f"--backend {WORK}/slow-backend")
    try:
        markers = (b"BenchNodeA", "未连接".encode(), b"benchsub")
        loaded = read_until(fd, lambda text: all(m in text for m in markers), 20)
        result["slow_first_screen_ms"] = ((time.perf_counter() - started) * 1000
                                          if loaded else None)
        drain(fd)
        result["idle"] = sample(router, name, idle)
        router.run(f"echo {inflight} > {WORK}/hold")
        os.write(fd, b"r")
        time.sleep(0.5)  # let the panel start the held read
        result["inflight"] = sample(router, name, inflight - 2)  # ends 1.5 s before the read
        if result["inflight"]["held_reads"] < 1:
            raise RuntimeError("the held read was not running for the whole in-flight window")
    finally:
        router.run(f"rm -f {WORK}/hold")
        drain(fd, 2.0)
        stop_panel(child, fd)
    return result


def parse_time(text):
    values = {}
    for key, pattern in TIME_FIELDS.items():
        match = re.search(pattern, text)
        if not match:
            raise RuntimeError(f"time -v output lacks {key}: {text[-300:]}")
        values[key] = match.groups()
    hours, minutes, seconds = values["wall_ms"]
    return {
        "wall_ms": ((int(hours or 0) * 60 + int(minutes)) * 60 + float(seconds)) * 1000,
        "tree_cpu_ms": (float(values["user_s"][0]) + float(values["system_s"][0])) * 1000,
        "max_rss_kib": int(values["max_rss_kib"][0]),
    }


def queries_run(router, name):
    result = {}
    for query in QUERIES:
        if router.available() < MIN_AVAILABLE_KIB:
            raise LowMemory(router.available())
        # stdout is discarded; stderr carries only time -v once the query succeeds.
        text = router.run(f"cd {WORK} && time -v ./{name} tui-api v1 {query} "
                          f">/dev/null 2>{WORK}/time.txt; status=$?; cat {WORK}/time.txt; "
                          f"[ $status = 0 ] || cat {WORK}/time.txt >&2; exit $status", timeout=60)
        result[query] = parse_time(text)
    return result


def report_panel(results):
    for label, samples in results.items():
        print(f"\n[router panel] {label}")
        print(f"  first_screen_ms        {summary(s['slow_first_screen_ms'] for s in samples)}")
        for window in ("idle", "inflight"):
            for key in ("cpu_ms_per_s", "switches_per_s"):
                print(f"  {window}_{key:<17} {summary(s[window][key] for s in samples)}")
        print(f"  idle_rss_kib           {summary(s['idle']['rss_kib'] for s in samples)}")


def report_queries(results):
    for label, samples in results.items():
        print(f"\n[router queries] {label}")
        for query in QUERIES:
            for key in ("wall_ms", "tree_cpu_ms", "max_rss_kib"):
                print(f"  {query:<16} {key:<12} {summary(s[query][key] for s in samples)}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", action="append", required=True,
                        help="LABEL=PATH of an ARMv7 binary; repeat to compare")
    parser.add_argument("--mode", choices=("panel", "queries"), default="panel")
    parser.add_argument("--runs", type=int, default=5)
    # busybox sleep takes whole seconds only; a fraction would not hold the read.
    parser.add_argument("--inflight-seconds", type=int, default=5)
    parser.add_argument("--idle-seconds", type=int, default=5)
    parser.add_argument("--target", default=os.environ.get("WRT_PROXY_BENCH_TARGET"),
                        help="SSH destination of the router; default $WRT_PROXY_BENCH_TARGET")
    parser.add_argument("--ssh-option", action="append",
                        default=shlex.split(os.environ.get("WRT_PROXY_BENCH_SSH_OPTIONS", "")),
                        help="extra ssh argument such as --ssh-option=-oPort=2222, "
                             "repeatable; added to $WRT_PROXY_BENCH_SSH_OPTIONS")
    parser.add_argument("--json", type=Path)
    args = parser.parse_args()
    if not args.target:
        parser.error("需要 --target 或 WRT_PROXY_BENCH_TARGET")
    binaries = [tuple(item.split("=", 1)) for item in args.binary]

    router = Router(args.target, args.ssh_option)
    router.run(f"rm -rf {WORK} && mkdir -p {WORK}")
    results = {label: [] for label, _ in binaries}
    try:
        router.run(f"cat > {WORK}/slow-backend && chmod 700 {WORK}/slow-backend",
                   SLOW_BACKEND.encode())
        abandoned = 0
        for run in range(args.runs):
            for label, path in binaries:
                while True:
                    # One binary at a time: tmpfs is RAM on a router with ~20 MiB to spare.
                    available = router.wait_for_headroom()
                    name = f"panel-{label}"
                    router.run(f"cat > {WORK}/{name} && chmod 700 {WORK}/{name}",
                               Path(path).read_bytes(), timeout=120)
                    try:
                        result = (queries_run(router, name) if args.mode == "queries" else
                                  panel_run(router, name, args.inflight_seconds,
                                            args.idle_seconds))
                        break
                    except LowMemory as low:
                        abandoned += 1
                        print(f"run {run + 1} {label}: abandoned, MemAvailable {low} KiB",
                              flush=True)
                        if abandoned > MAX_ABANDONED_RUNS:
                            raise SystemExit("路由器内存持续偏低，停止。") from low
                    finally:
                        router.run(f"rm -f {WORK}/{name}")
                result["available_before_kib"] = available
                results[label].append(result)
                print(f"run {run + 1} {label}: {result}", flush=True)
        print(f"abandoned runs: {abandoned}")
    finally:
        router.run(f"for p in $(pidof {' '.join(f'panel-{l}' for l, _ in binaries)}); "
                   f"do kill $p; done 2>/dev/null; rm -rf {WORK}")
    print(f"MemAvailable after cleanup {router.available()} KiB")
    (report_queries if args.mode == "queries" else report_panel)(results)
    if args.json:
        args.json.write_text(json.dumps(results, ensure_ascii=False, indent=1))


if __name__ == "__main__":
    main()
