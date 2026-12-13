"""A fake router root for scripts/install-release.sh.

Release programs and service scripts are shell stubs. Each one appends its
call to a log and changes the state the installer reads back: the proxy's
active file, nft table and policy rule, autostart and WeCom links in
etc/rc.d, the WeCom running flag and the monitor's crontab line.
"""

import atexit
import hashlib
import io
import os
import re
import shutil
import subprocess
import tarfile
import tempfile
import threading
from pathlib import Path

INSTALLER = Path(__file__).resolve().parents[1] / "install-release.sh"
# Absolute router paths the installer touches, redirected into the fixture.
# /etc/rc.common stays: init scripts name it in their first line.
ROUTER_PATHS = re.compile(
    r"/usr/sbin/|/usr/libexec/(?:wrt|asus)-proxy|/tmp/wrt-proxy-|/etc/(?!rc\.common)|/var/run/|/proc/"
)
# busybox ash on the router is closest to dash.
SHELL = shutil.which("dash") or "sh"
NAMES = ("asus-proxy", "wrt-proxy")
# Commands that change files. A crash before a read-only command is the same
# crash as one right after the change before it.
WRITING_TOOLS = ("chmod", "cp", "ln", "mkdir", "mktemp", "mv", "rm", "rmdir", "sed", "sync", "tar")

# The release before the rename installed this service script.
OLD_MIHOMO = """#!/bin/sh /etc/rc.common
# asus-proxy mihomo-lite managed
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
 procd_set_param limits core=0
 procd_close_instance
 procd_open_instance usage
 procd_set_param command /usr/sbin/asus-proxy usage run
 procd_set_param respawn 3600 5 3
 procd_set_param limits core=0
 procd_close_instance
}
"""
OLD_CONFIG = {
    "wecom.json": (0o600, b'{"webhook":"https://example.invalid/hook"}\n'),
    "vpn-socks": (0o600, b"vpn:secret\n"),
    "usage.json": (0o644, b'{"days":[]}\n'),
    "device-name": (0o644, "客厅路由器\n".encode()),
}

HOOK = r"""
if [ -n "${FAKE_CRASH_AT:-}" ]; then
  count=0
  [ ! -f "$FAKE_COUNTER" ] || read -r count < "$FAKE_COUNTER"
  count=$((count + 1))
  echo "$count" > "$FAKE_COUNTER"
  [ "$count" -ne "$FAKE_CRASH_AT" ] || kill -9 0
fi
if [ "${FAKE_HOLD:-}" = "$FAKE_CALL" ]; then
  while [ ! -e "$FAKE_RELEASE" ]; do sleep 0.05; done
fi
"""

PROGRAM = r"""#!/bin/sh
# Stands in for a @NAME@ release (@LABEL@).
name=@NAME@
umask 077
F=$FAKE_ROOT
FAKE_CALL="$name $*"
. "$FAKE_HOOK"
PATH=$FAKE_PATH
printf '%s\n' "$FAKE_CALL" >> "$FAKE_CALLS"
case ",${FAKE_FAIL:-}," in *",$FAKE_CALL,"*) exit 1;; esac
state=$F/var/run/$name
net=$F/var/run/net
table=${name%-proxy}_proxy
init=$F/etc/init.d/$name
wecom=$F/etc/init.d/$name-wecom
cron=$F/etc/crontabs/root
job="*/5 * * * * /usr/sbin/$name memory-log"
case "$*" in
  '') echo @LABEL@;;
  --self-check) ;;
  setup) [ -e "$init" ] || ln "$FAKE_INIT" "$init";;
  start)
    [ ! -e "$state/active" ] || exit 0
    mkdir -p "$state" "$net"
    : > "$net/table-$table"
    : > "$net/rule-10090"
    : > "$state/active";;
  stop)
    case ",${FAKE_KEEP:-}," in *,table,*) ;; *) rm -f "$net/table-$table";; esac
    case ",${FAKE_KEEP:-}," in *,rule,*) ;; *) rm -f "$net/rule-10090";; esac
    rm -rf "$state";;
  'autostart enable') [ -x "$init" ] && "$init" enable;;
  'autostart disable') [ -x "$init" ] && "$init" disable;;
  'wecom enable')
    [ -e "$wecom" ] || ln "$FAKE_INIT" "$wecom"
    "$wecom" enable && "$wecom" start;;
  'wecom disable') [ ! -e "$wecom" ] || { "$wecom" disable && "$wecom" stop; };;
  'monitor start')
    mkdir -p "${cron%/*}"
    grep -qxF "$job" "$cron" 2>/dev/null || printf '%s\n' "$job" >> "$cron";;
  'monitor stop')
    [ -f "$cron" ] || exit 0
    grep -vxF "$job" "$cron" > "$cron.new" || true
    mv "$cron.new" "$cron";;
  'monitor status')
    if grep -qxF "$job" "$cron" 2>/dev/null; then
      echo MEMORY_MONITOR=enabled
    else
      echo MEMORY_MONITOR=disabled
    fi;;
  *) echo "unknown: $*" >&2; exit 2;;
esac
"""

# One stand-in for /etc/init.d/<name> and /etc/init.d/<name>-wecom.
INIT = r"""#!/bin/sh
svc=${0##*/}
umask 077
F=$FAKE_ROOT
FAKE_CALL="init $svc $1"
. "$FAKE_HOOK"
PATH=$FAKE_PATH
printf '%s\n' "$FAKE_CALL" >> "$FAKE_CALLS"
link=$F/etc/rc.d/S99$svc
flag=$F/var/run/service-$svc
case "$1" in
  enable) mkdir -p "${link%/*}" && ln -sf "../init.d/$svc" "$link";;
  disable) rm -f "$link";;
  enabled) [ -L "$link" ];;
  running) [ -e "$flag" ];;
  start|restart)
    case "$svc" in
      *-wecom) : > "$flag";;
      *) "$F/usr/sbin/$svc" start;;
    esac;;
  stop)
    case "$svc" in
      *-wecom) rm -f "$flag";;
      *) "$F/usr/sbin/$svc" stop;;
    esac;;
esac
"""


_shared_lock = threading.Lock()
_shared = {}


def write_script(path, text):
    path.write_text(text)
    path.chmod(0o755)


def shared(name, text):
    """One copy of each stub for every fixture. Fixtures hard-link it: macOS
    scans each new executable on its first run, which costs about 0.3 s."""
    with _shared_lock:
        if not _shared:
            directory = Path(tempfile.mkdtemp(prefix="install-fixture-")).resolve()
            atexit.register(shutil.rmtree, directory, True)
            _shared[None] = directory
        path = _shared[None] / name
        if name not in _shared:
            path.parent.mkdir(parents=True, exist_ok=True)
            write_script(path, text)
            _shared[name] = path
        return path


def stub_path():
    """Directories of the stubs: router tools, then wrappers that count calls."""
    system_path = os.environ["PATH"]
    if shutil.which("sha256sum") is None:
        shared("bin/sha256sum", '#!/bin/sh\nexec shasum -a 256 "$@"\n')
    shared("bin/nft", '#!/bin/sh\nFAKE_CALL="nft $*"\n. "$FAKE_HOOK"\n'
                      '[ "$1 $2 $3" = "list table inet" ] && '
                      '[ -e "$FAKE_ROOT/var/run/net/table-$4" ]\n')
    shared("bin/ip", '#!/bin/sh\nFAKE_CALL="ip $*"\n. "$FAKE_HOOK"\n'
                     "printf '0:\\tfrom all lookup local\\n'\n"
                     '[ ! -e "$FAKE_ROOT/var/run/net/rule-10090" ] || '
                     "printf '10090:\\tfrom all fwmark 0x1 lookup 100\\n'\n"
                     "printf '32766:\\tfrom all lookup main\\n'\n")
    # Flushing the host's disks proves nothing about a fake root.
    bin_dir = shared("bin/sync", "#!/bin/sh\n").parent
    tools_path = f"{bin_dir}{os.pathsep}{system_path}"
    for tool in WRITING_TOOLS:
        real = shutil.which(tool, path=tools_path)
        shared(f"wrap/{tool}", f'#!/bin/sh\nFAKE_CALL={tool}\n. "$FAKE_HOOK"\nexec {real} "$@"\n')
    return bin_dir, shared(f"wrap/{WRITING_TOOLS[0]}", "").parent, tools_path


def version(label):
    return hashlib.sha256(label.encode()).hexdigest()


def program(label, *, self_check_passes=True):
    status = 0 if self_check_passes else 1
    # The self-check drains stdin: a command that could read the SSH stream
    # would hang the installer.
    return (f'#!/bin/sh\nif [ "$1" = --self-check ]; then cat >/dev/null; exit {status}; fi\n'
            f"echo {label}\n").encode()


def release_program(name, label):
    return PROGRAM.replace("@NAME@", name).replace("@LABEL@", label).encode()


def shared_program(name, label):
    return shared(f"programs/{name}-{label}", release_program(name, label).decode())


def bundle_bytes(executable, *, tampered=False):
    checksum = f"{hashlib.sha256(executable).hexdigest()}  wrt-proxy\n".encode()
    payload = executable + b"# changed\n" if tampered else executable
    buffer = io.BytesIO()
    with tarfile.open(fileobj=buffer, mode="w:gz") as bundle:
        for name, data in (("wrt-proxy", payload), ("SHA256SUMS", checksum)):
            member = tarfile.TarInfo(name)
            member.size = len(data)
            bundle.addfile(member, io.BytesIO(data))
    return buffer.getvalue()


def write_bundle(path, executable, *, tampered=False):
    data = bundle_bytes(executable, tampered=tampered)
    path.write_bytes(data)
    return hashlib.sha256(data).hexdigest()


def snapshot(root, *, skip=()):
    """Every path under root with its link target, or its mode and content.
    Link targets inside root are written relative to it."""
    state = {}
    prefix = str(root)
    for path in sorted(root.rglob("*")):
        key = str(path.relative_to(root))
        if any(key == item or key.startswith(item + "/") for item in skip):
            continue
        if path.is_symlink():
            state[key] = ("link", os.readlink(path).replace(prefix, ""))
        elif path.is_dir():
            state[key] = ("dir",)
        else:
            state[key] = (oct(path.stat().st_mode & 0o7777), path.read_bytes())
    return state


class Router:
    """A fake router root with the installer's paths redirected into it."""

    def __init__(self, test):
        temporary = tempfile.TemporaryDirectory()
        test.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name).resolve()
        self.remote = self.root / "remote"
        for folder in ("tmp", "usr/sbin", "proc", "etc/init.d", "var/run"):
            (self.remote / folder).mkdir(parents=True)
        self.upload = self.remote / "tmp/wrt-proxy-update.fixture"
        self.upload.mkdir()
        self.bundle = self.upload / "wrt-proxy-release.tar.gz"
        self.calls_log = self.root / "calls"
        self.counter = self.root / "counter"
        self.release_flag = self.root / "release"
        _, self.wrappers, tools_path = stub_path()
        self.init_stub = shared("init-stub", INIT)
        self.env = {
            **os.environ,
            "PATH": tools_path,
            "FAKE_PATH": tools_path,
            "FAKE_ROOT": str(self.remote),
            "FAKE_CALLS": str(self.calls_log),
            "FAKE_HOOK": str(shared("hook.sh", HOOK)),
            "FAKE_INIT": str(self.init_stub),
            "FAKE_COUNTER": str(self.counter),
            "FAKE_RELEASE": str(self.release_flag),
        }

    def path(self, router_path):
        return self.remote / router_path.lstrip("/")

    def script(self):
        return ROUTER_PATHS.sub(lambda match: str(self.remote) + match.group(0),
                                INSTALLER.read_text())

    def run(self, operation, expected="", *, script=None, crash_at=None, **settings):
        """Runs the installer. crash_at counts external calls and kills the
        installer with SIGKILL at that one; 0 only counts them."""
        env = {**self.env, **settings}
        if crash_at is not None:
            env["PATH"] = f"{self.wrappers}{os.pathsep}{env['PATH']}"
            env["FAKE_CRASH_AT"] = str(crash_at)
            self.counter.unlink(missing_ok=True)
        return subprocess.run(
            [SHELL, "-s", "--", operation, str(self.upload), expected],
            input=self.script() if script is None else script,
            capture_output=True, text=True, env=env, timeout=120, start_new_session=True,
        )

    def install(self, test, label):
        release = write_bundle(self.bundle, program(label))
        result = self.run("install", release)
        test.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return release

    def command_output(self, name="wrt-proxy"):
        return subprocess.run([str(self.path(f"/usr/sbin/{name}"))], capture_output=True,
                              text=True, timeout=10, env=self.env).stdout.strip()

    def layout(self, name="wrt-proxy"):
        return self.path(f"/usr/libexec/{name}")

    def release_names(self, name="wrt-proxy"):
        return {path.name for path in (self.layout(name) / "releases").iterdir()}

    def activation_names(self, name="wrt-proxy"):
        return sorted(path.name for path in (self.layout(name) / "activations").iterdir())

    def add_release(self, name, version_id, executable):
        """Stores a release the way the installer of that name lays it out.
        executable is the program's bytes or a shared program to link."""
        directory = self.layout(name) / "releases" / version_id
        directory.mkdir(parents=True)
        binary = directory / name
        if isinstance(executable, Path):
            os.link(executable, binary)
            executable = executable.read_bytes()
        else:
            binary.write_bytes(executable)
            binary.chmod(0o755)
        digest = hashlib.sha256(executable).hexdigest()
        (directory / "SHA256SUMS").write_text(f"{digest}  {name}\n")
        return binary

    def link_command(self, name, pair, target_version):
        activations = self.layout(name) / "activations"
        activations.mkdir(parents=True, exist_ok=True)
        link = activations / pair
        link.symlink_to(self.layout(name) / "releases" / target_version / name)
        self.path(f"/usr/sbin/{name}").symlink_to(link)

    def run_process(self, pid, executable, *args):
        process = self.path(f"/proc/{pid}")
        process.mkdir()
        (process / "exe").symlink_to(executable)
        (process / "cmdline").write_bytes(b"\0".join([b"x", *[a.encode() for a in args]]) + b"\0")
        return process

    def call(self, executable, *args):
        subprocess.run([str(executable), *args], env=self.env, check=True,
                       capture_output=True, timeout=30)

    def old_install(self, *, proxy=True, autostart=True, wecom=True, monitor=True, set_up=True):
        """Lays out an asus-proxy install the last installer before the rename
        made: current release A, fallback B and a leftover legacy release.
        Returns the old program."""
        a, b = version("A"), version("B")
        a_bin = self.add_release("asus-proxy", a, shared_program("asus-proxy", "A"))
        self.add_release("asus-proxy", b, shared_program("asus-proxy", "B"))
        legacy = self.layout("asus-proxy") / "releases/legacy"
        legacy.mkdir()
        (legacy / "backend").write_bytes(b"#!/bin/sh\n")
        self.link_command("asus-proxy", f"{a}.{b}", a)
        if set_up:
            os.link(self.init_stub, self.path("/etc/init.d/asus-proxy"))
            self.path("/etc/init.d/mihomo-lite").write_text(OLD_MIHOMO)
            self.path("/etc/init.d/mihomo-lite").chmod(0o755)
        for suffix, (mode, data) in OLD_CONFIG.items():
            file = self.path(f"/etc/asus-proxy-{suffix}")
            file.write_bytes(data)
            file.chmod(mode)
            os.utime(file, (1_700_000_000, 1_700_000_000))
        self.path("/etc/unrelated").write_text("keep\n")
        steps = {"start": proxy, "autostart enable": autostart, "wecom enable": wecom,
                 "monitor start": monitor}
        for step, on in steps.items():
            if on:
                self.call(a_bin, *step.split())
        if not wecom:
            # Configured once, switched off since.
            self.call(a_bin, "wecom", "enable")
            self.call(a_bin, "wecom", "disable")
        self.calls_log.unlink(missing_ok=True)
        return a_bin

    def adopt(self, template):
        """Copies the router files of another fixture. Executables are hard
        links: nothing rewrites them in place."""
        source_root = str(template.remote)
        for directory, folders, files in os.walk(template.remote):
            target = Path(directory.replace(source_root, str(self.remote), 1))
            for name in folders + files:
                source, copy = Path(directory) / name, target / name
                if source.is_symlink():
                    os.symlink(os.readlink(source).replace(source_root, str(self.remote)), copy)
                elif source.is_dir():
                    copy.mkdir(exist_ok=True)
                elif os.access(source, os.X_OK):
                    os.link(source, copy)
                else:
                    shutil.copy2(source, copy)
            folders[:] = [name for name in folders if not (Path(directory) / name).is_symlink()]

    def states(self, name):
        cron = self.path("/etc/crontabs/root")
        job = f"*/5 * * * * /usr/sbin/{name} memory-log"
        return {
            "proxy": self.path(f"/var/run/{name}/active").exists(),
            "autostart": os.path.lexists(self.path(f"/etc/rc.d/S99{name}")),
            "wecom": os.path.lexists(self.path(f"/etc/rc.d/S99{name}-wecom")),
            "wecom running": self.path(f"/var/run/service-{name}-wecom").exists(),
            "monitor": cron.exists() and job in cron.read_text().splitlines(),
        }

    def calls(self, prefix=NAMES):
        if not self.calls_log.exists():
            return []
        return [line for line in self.calls_log.read_text().splitlines() if line.startswith(prefix)]

    def invariant_violations(self):
        """The proxy runs only under a name whose autostart is on, and never
        under both names. Holds wherever the switch stops when autostart was on."""
        active = [name for name in NAMES if self.path(f"/var/run/{name}/active").exists()]
        problems = ["active under both names"] if len(active) > 1 else []
        problems += [f"{name} active without autostart" for name in active
                     if not os.path.lexists(self.path(f"/etc/rc.d/S99{name}"))]
        return problems

    def power_cycle(self):
        """Clears the tmpfs and boots the enabled services, as after a power cut."""
        for folder in ("tmp", "var/run"):
            shutil.rmtree(self.path(folder))
            self.path(folder).mkdir()
        self.upload.mkdir()
        boot = self.path("/etc/rc.d")
        for link in sorted(boot.iterdir()) if boot.exists() else ():
            subprocess.run([str(link.resolve()), "start"], env=self.env, capture_output=True,
                           timeout=30)

    def end_state(self):
        return snapshot(self.remote, skip=("proc", "tmp/wrt-proxy-switch.log",
                                           str(self.upload.relative_to(self.remote))))
