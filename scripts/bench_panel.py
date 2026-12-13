#!/usr/bin/env python3
"""Compare wrt-proxy panel binaries on a local fixture router.

Every binary runs against the same fixture root and mock Mihomo controller.
Runs alternate between binaries so drift and warmup favour neither side.
"""

import argparse
from contextlib import contextmanager
import ctypes
import fcntl
import http.server
import json
import os
from pathlib import Path
import re
import select
import statistics
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time


QUERIES = (
    ("dashboard",),
    ("proxy-selection",),
    ("vpn-status",),
    ("nodes",),
    ("node-groups",),
)
ANSI = re.compile(rb"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b[()][0-9A-B]|\x1b[=>]")
SECRET = "bench-secret"
SELECTED = "BenchNodeA"
FIRST_SCREEN_MARKERS = (SELECTED.encode(), "未连接".encode(), b"primary")


class RusageInfo(ctypes.Structure):
    """macOS rusage_info_v4: one process only, readable while it is a zombie."""

    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [(name, ctypes.c_uint64) for name in (
        "user", "system", "idle_wakeups", "interrupt_wakeups", "pageins", "wired", "resident",
        "footprint", "start", "exit", "child_user", "child_system", "child_idle_wakeups",
        "child_interrupt_wakeups", "child_pageins", "child_elapsed", "disk_read", "disk_write",
        "qos_default", "qos_maintenance", "qos_background", "qos_utility", "qos_legacy",
        "qos_user_initiated", "qos_user_interactive", "billed_system", "serviced_system",
        "logical_writes", "lifetime_max_footprint", "instructions", "cycles", "billed_energy",
        "serviced_energy", "interval_max_footprint", "runnable")]


class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


LIBC = ctypes.CDLL(None, use_errno=True)
if sys.platform == "darwin":
    _timebase = Timebase()
    LIBC.mach_timebase_info(ctypes.byref(_timebase))
    TICK_NS = _timebase.numer / _timebase.denom


def usage(pid):
    """CPU ms, wakeups and peak memory KiB of one process, excluding its children."""
    if sys.platform != "darwin":
        stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
        ticks = os.sysconf("SC_CLK_TCK")
        status = Path(f"/proc/{pid}/status").read_text()
        fields = dict(line.split(":", 1) for line in status.splitlines() if ":" in line)
        return {
            "cpu_ms": (int(stat[11]) + int(stat[12])) * 1000 / ticks,
            "wakeups": int(fields.get("voluntary_ctxt_switches", "0")),
            "peak_kib": int(fields.get("VmHWM", "0 kB").split()[0]),
        }
    info = RusageInfo()
    if LIBC.proc_pid_rusage(pid, 4, ctypes.byref(info)) != 0:
        raise OSError(ctypes.get_errno(), f"proc_pid_rusage {pid}")
    return {
        "cpu_ms": (info.user + info.system) * TICK_NS / 1e6,
        "wakeups": info.idle_wakeups + info.interrupt_wakeups,
        "peak_kib": info.lifetime_max_footprint / 1024,
    }


def wait_exited(pid):
    """Block until pid exits but leave it unreaped, so its usage stays readable."""
    if sys.platform != "darwin":
        os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
        return
    siginfo = ctypes.create_string_buffer(128)
    # P_PID is 1, WEXITED 0x4 and WNOWAIT 0x20 on macOS.
    if LIBC.waitid(1, pid, siginfo, 0x4 | 0x20) != 0:
        raise OSError(ctypes.get_errno(), f"waitid {pid}")


class Controller(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, nodes):
        super().__init__(("127.0.0.1", 0), Handler)
        self.lock = threading.Lock()
        self.counts = {"curl": 0, "native": 0, "missing": 0}
        self.missing = set()
        self.delay = 0.0
        names = [SELECTED] + [f"BenchNode{i:04d}" for i in range(1, nodes)]
        provider = [
            {"name": name, "type": "Shadowsocks", "alive": i % 7 != 0,
             "history": [{"time": "2026-12-06T00:00:00Z", "delay": 40 + i % 300}]}
            for i, name in enumerate(names)
        ]
        groups = {
            "PROXY": {"name": "PROXY", "type": "Selector", "now": SELECTED, "all": names},
            "GLOBAL": {"name": "GLOBAL", "type": "Selector", "now": "PROXY", "all": ["PROXY"]},
        }
        groups.update({name: {"name": name, "type": "Shadowsocks"} for name in names})
        self.routes = {
            "/proxies/PROXY": groups["PROXY"],
            "/proxies": {"proxies": groups},
            "/providers/proxies/primary": {"name": "primary", "proxies": provider},
            "/providers/proxies": {"providers": {"primary": {"name": "primary",
                                                              "proxies": provider}}},
            "/group": {"proxies": [groups["PROXY"]]},
            "/connections": {"connections": []},
            "/rules": {"rules": []},
        }

    def snapshot(self):
        with self.lock:
            return dict(self.counts)

    def handle_error(self, request, client_address):
        pass  # curl closing a keep-alive connection is not a benchmark failure


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def do_GET(self):
        server = self.server
        client = "curl" if self.headers.get("User-Agent", "").startswith("curl/") else "native"
        path = self.path.split("?", 1)[0]
        body = server.routes.get(path)
        with server.lock:
            server.counts[client if body is not None else "missing"] += 1
            if body is None:
                server.missing.add(path)
        if server.delay and path == "/proxies/PROXY":
            time.sleep(server.delay)
        payload = json.dumps(body).encode() if body is not None else b"{}"
        self.send_response(200 if body is not None else 404)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, *_):
        pass


def make_root(base, port, rules):
    root = base / "router"
    for path in ("bin", "etc/mihomo/subscriptions", "var/run/wrt-proxy", "proc",
                 "var/run/l2tp-ipsec-client", "tmp"):
        (root / path).mkdir(parents=True, exist_ok=True)
    config = {
        "external-controller": f"127.0.0.1:{port}",
        "secret": SECRET,
        "proxy-providers": {"primary": {"type": "http", "path": "providers/primary.yaml"}},
        "proxy-groups": [{"name": "PROXY", "type": "select", "use": ["primary"]}],
        "rules": [f"DOMAIN-SUFFIX,bench{i}.example,PROXY" for i in range(rules)]
        + ["MATCH,PROXY"],
    }
    (root / "etc/mihomo/config.json").write_text(json.dumps(config))
    (root / "var/run/wrt-proxy/active").write_text("1\n")
    (root / "proc/meminfo").write_text("MemTotal: 125000 kB\nMemAvailable: 41984 kB\n")
    (root / "var/run/l2tp-ipsec-client/status.json").write_text('{"phase":"disconnected"}\n')
    # pidof is a busybox applet on the router: a cheap fork and exec that succeeds.
    (root / "bin/pidof").symlink_to("/usr/bin/true")
    return root


def environment(root):
    return {**os.environ, "PATH": f"{root / 'bin'}:{os.environ.get('PATH', '')}"}


def run_query(binary, root, env, query):
    started = time.perf_counter()
    child = subprocess.Popen(
        [binary, "--router-root", root, "tui-api", "v1", *query],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=env,
    )
    stdout, stderr = child.stdout.read(), child.stderr.read()
    wait_exited(child.pid)
    wall = time.perf_counter() - started
    own = usage(child.pid)
    _, status, tree = os.wait4(child.pid, 0)
    child.returncode = os.waitstatus_to_exitcode(status)
    try:
        json.loads(stdout)
        valid = child.returncode == 0
    except ValueError:
        valid = False
    return {
        "wall_ms": wall * 1000,
        "own_cpu_ms": own["cpu_ms"],
        "own_peak_kib": own["peak_kib"],
        # Whole tree, curl included. macOS reports bytes, Linux KiB.
        "tree_cpu_ms": (tree.ru_utime + tree.ru_stime) * 1000,
        "tree_maxrss_kib": tree.ru_maxrss / (1024 if sys.platform == "darwin" else 1),
        "ok": valid,
        "error": "" if valid else stderr.decode(errors="replace").strip()[:120],
    }


def bench_queries(binaries, root, env, controller, runs):
    results = {}
    for query in QUERIES:
        name = " ".join(query)
        for _, binary in binaries:
            run_query(binary, root, env, query)  # warm the page cache, unreported
        for _ in range(runs):
            for label, binary in binaries:
                before = controller.snapshot()
                sample = run_query(binary, root, env, query)
                after = controller.snapshot()
                sample.update({key: after[key] - before[key] for key in after})
                results.setdefault(name, {}).setdefault(label, []).append(sample)
    return results


def bench_config(binaries, base, port, rule_counts, runs):
    results = {}
    for rules in rule_counts:
        root = make_root(base / f"rules-{rules}", port, rules)
        env = environment(root)
        for _, binary in binaries:
            run_query(binary, root, env, ("proxy-selection",))
        for _ in range(runs):
            for label, binary in binaries:
                sample = run_query(binary, root, env, ("proxy-selection",))
                results.setdefault(str(rules), {}).setdefault(label, []).append(sample)
    return results


@contextmanager
def panel(binary, root, env):
    primary, secondary = os.openpty()
    fcntl.ioctl(secondary, termios.TIOCSWINSZ, struct.pack("HHHH", 24, 80, 0, 0))
    child = subprocess.Popen(
        [binary, "--router-root", root], stdin=secondary, stdout=secondary, stderr=secondary,
        env={**env, "TERM": "xterm-256color"}, start_new_session=True,
    )
    os.close(secondary)
    try:
        yield child, primary
    finally:
        os.write(primary, b"q")
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
        os.close(primary)


def read_until(fd, done, timeout):
    seen = b""
    deadline = time.perf_counter() + timeout
    while not done(seen):
        remaining = deadline - time.perf_counter()
        if remaining <= 0:
            return None
        if select.select([fd], [], [], remaining)[0]:
            try:
                seen += ANSI.sub(b"", os.read(fd, 65536))
            except OSError:
                return None
    return seen


def drain(fd, quiet=0.3):
    while select.select([fd], [], [], quiet)[0]:
        try:
            os.read(fd, 65536)
        except OSError:
            return


def bench_panel(binary, root, env, controller, idle_seconds, inflight_seconds):
    sample = {}
    started = time.perf_counter()
    with panel(binary, root, env) as (child, fd):
        loaded = read_until(fd, lambda text: all(m in text for m in FIRST_SCREEN_MARKERS), 10)
        sample["first_screen_ms"] = (time.perf_counter() - started) * 1000 if loaded else None
        drain(fd)
        sample["key_ms"] = []
        for _ in range(10):
            sent = time.perf_counter()
            os.write(fd, b"?")
            if read_until(fd, lambda text: len(text) > 0, 2) is not None:
                sample["key_ms"].append((time.perf_counter() - sent) * 1000)
            drain(fd, 0.15)
        before, before_requests = usage(child.pid), controller.snapshot()
        time.sleep(idle_seconds)
        after, after_requests = usage(child.pid), controller.snapshot()
        sample["idle_cpu_ms"] = after["cpu_ms"] - before["cpu_ms"]
        sample["idle_wakeups"] = after["wakeups"] - before["wakeups"]
        sample["idle_requests"] = sum(after_requests.values()) - sum(before_requests.values())
        sample["peak_kib"] = after["peak_kib"]
        # Hold the overview's controller read open; panel cost meanwhile is its waiting cost.
        # Stay under the 2 s curl limit of proxy-selection, or the read fails early.
        controller.delay = inflight_seconds
        before, before_requests = usage(child.pid), controller.snapshot()
        os.write(fd, b"r")
        time.sleep(inflight_seconds)
        after = usage(child.pid)
        sample["inflight_cpu_ms_per_s"] = (after["cpu_ms"] - before["cpu_ms"]) / inflight_seconds
        sample["inflight_wakeups_per_s"] = (after["wakeups"] - before["wakeups"]) / inflight_seconds
        sample["inflight_requests"] = (sum(controller.snapshot().values())
                                       - sum(before_requests.values()))
        controller.delay = 0.0
        drain(fd, 1.0)
    return sample


def summary(values):
    ordered = sorted(value for value in values if value is not None)
    if not ordered:
        return "n=0"
    text = (f"median {statistics.median(ordered):.1f}"
            f" range {ordered[0]:.1f}–{ordered[-1]:.1f} n={len(ordered)}")
    if len(ordered) >= 20:
        text += f" p95 {ordered[int(0.95 * (len(ordered) - 1))]:.1f}"
    return text


def report_queries(results):
    for name, by_binary in results.items():
        print(f"\n[query] tui-api v1 {name}")
        for label, samples in by_binary.items():
            failures = [s["error"] for s in samples if not s["ok"]]
            print(f"  {label:>8} wall_ms      {summary(s['wall_ms'] for s in samples)}")
            print(f"  {'':>8} own_cpu_ms   {summary(s['own_cpu_ms'] for s in samples)}")
            print(f"  {'':>8} own_peak_kib {summary(s['own_peak_kib'] for s in samples)}")
            print(f"  {'':>8} tree_cpu_ms  {summary(s['tree_cpu_ms'] for s in samples)}")
            print(f"  {'':>8} per run: curl {statistics.mean(s['curl'] for s in samples):.1f}"
                  f" native {statistics.mean(s['native'] for s in samples):.1f}"
                  f" missing {statistics.mean(s['missing'] for s in samples):.1f}"
                  f" errors {len(failures)}/{len(samples)}"
                  + (f" ({failures[0]})" if failures else ""))


def report_config(results):
    for rules, by_binary in results.items():
        print(f"\n[config] proxy-selection with {rules} rules")
        for label, samples in by_binary.items():
            print(f"  {label:>8} wall_ms      {summary(s['wall_ms'] for s in samples)}")
            print(f"  {'':>8} own_cpu_ms   {summary(s['own_cpu_ms'] for s in samples)}")
            print(f"  {'':>8} own_peak_kib {summary(s['own_peak_kib'] for s in samples)}"
                  f" errors {sum(not s['ok'] for s in samples)}/{len(samples)}")


def report_panel(results):
    for label, samples in results.items():
        print(f"\n[panel] {label}")
        print(f"  first_screen_ms {summary(s['first_screen_ms'] for s in samples)}"
              f" failed {sum(s['first_screen_ms'] is None for s in samples)}/{len(samples)}")
        print(f"  key_ms          {summary(k for s in samples for k in s['key_ms'])}")
        print(f"  idle_cpu_ms     {summary(s['idle_cpu_ms'] for s in samples)}"
              f" idle_requests {sum(s['idle_requests'] for s in samples)}")
        print(f"  idle_wakeups    {summary(s['idle_wakeups'] for s in samples)}")
        print(f"  peak_kib        {summary(s['peak_kib'] for s in samples)}")
        print(f"  inflight_cpu_ms_per_s  {summary(s['inflight_cpu_ms_per_s'] for s in samples)}"
              f" inflight_requests {sum(s['inflight_requests'] for s in samples)}")
        print(f"  inflight_wakeups_per_s {summary(s['inflight_wakeups_per_s'] for s in samples)}")


def parse_binary(text):
    label, _, path = text.partition("=")
    if not label or not Path(path).is_file():
        raise argparse.ArgumentTypeError("use LABEL=PATH to an existing binary")
    return label, str(Path(path).resolve())


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=parse_binary, action="append", required=True,
                        help="LABEL=PATH; repeat to compare, runs alternate between binaries")
    parser.add_argument("--runs", type=int, default=15)
    parser.add_argument("--nodes", type=int, default=300)
    parser.add_argument("--rules", type=lambda t: [int(v) for v in t.split(",")],
                        default=[0, 5000, 20000])
    parser.add_argument("--panel-runs", type=int, default=5)
    parser.add_argument("--idle-seconds", type=float, default=10)
    parser.add_argument("--inflight-seconds", type=float, default=1.5,
                        help="below 2: proxy-selection gives curl a 2 s limit")
    parser.add_argument("--only", choices=("queries", "config", "panel"), action="append")
    parser.add_argument("--json", type=Path, help="write raw samples to this file")
    args = parser.parse_args()
    stages = set(args.only or ("queries", "config", "panel"))

    controller = Controller(args.nodes)
    threading.Thread(target=controller.serve_forever, daemon=True).start()
    port = controller.server_address[1]
    results = {"load_at_start": os.getloadavg()[0]}
    with tempfile.TemporaryDirectory(prefix="wrt-proxy-bench-") as temp:
        root = make_root(Path(temp), port, rules=0)
        env = environment(root)
        if "queries" in stages:
            results["queries"] = bench_queries(args.binary, root, env, controller, args.runs)
            report_queries(results["queries"])
        if "config" in stages:
            results["config"] = bench_config(args.binary, Path(temp), port, args.rules, args.runs)
            report_config(results["config"])
        if "panel" in stages:
            results["panel"] = {}
            for _ in range(args.panel_runs):
                for label, binary in args.binary:
                    results["panel"].setdefault(label, []).append(bench_panel(
                        binary, root, env, controller, args.idle_seconds, args.inflight_seconds))
            report_panel(results["panel"])
    controller.shutdown()
    print(f"\nload average at start {results['load_at_start']:.2f};"
          f" controller paths not mocked: {sorted(controller.missing) or 'none'}")
    if args.json:
        args.json.write_text(json.dumps(results, ensure_ascii=False, indent=1))


if __name__ == "__main__":
    main()
