#!/bin/sh
set -eu

script_dir=$(cd "$(dirname "$0")" && pwd)
crate_dir=$(cd "$script_dir/.." && pwd)
target=armv7-unknown-linux-musleabihf

case "$#" in
  0)
    tool_path=$(sh "$script_dir/setup-build.sh" --path)
    export PATH="$tool_path:$PATH"
    target_dir=${CARGO_TARGET_DIR:-$crate_dir/target}
    case "$target_dir" in /*) ;; *) target_dir=$PWD/$target_dir;; esac
    (
      cd "$crate_dir"
      # Zig builds only the Mbed TLS worker (build.rs). The daemon links Rust's
      # bundled musl through rust-lld (.cargo/config.toml): cargo zigbuild would
      # swap in Zig's libc malloc, which never returns cross-thread frees.
      cargo build --locked --release --target "$target" --target-dir "$target_dir"
    )
    binary=$target_dir/$target/release/wrt-proxy
    ;;
  1|2) binary=$1 ;;
  *) printf '用法：%s [ARMv7 二进制 [发布包路径]]\n' "$0" >&2; exit 2;;
esac
output=${2:-$crate_dir/target/wrt-proxy-release.tar.gz}

python3 - "$binary" "$output" <<'PY'
import gzip
import hashlib
import io
from pathlib import Path
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile


def fail(message):
    sys.exit(message)


def read_executable(path):
    with path.open("rb") as executable:
        data = executable.read(2 * 1024 * 1024 + 1)
    if len(data) > 2 * 1024 * 1024:
        fail("终端界面二进制超过 2 MiB。")

    header = struct.Struct("<16sHHIIIIIHHHHHH")
    program_header = struct.Struct("<IIIIIIII")
    if len(data) < header.size:
        fail("需要 Linux 32 位 ARM ELF 可执行文件。")
    ident, kind, machine, _, _, offset, _, flags, _, size, count, *_ = header.unpack_from(data)
    if (ident[:7] != b"\x7fELF\x01\x01\x01" or kind not in (2, 3) or machine != 40
            or flags >> 24 != 5 or count < 1 or size != program_header.size
            or offset < header.size or offset + count * size > len(data)):
        fail("需要 Linux 32 位 ARM EABI5 ELF 可执行文件。")
    segments = [segment[0] for segment in program_header.iter_unpack(data[offset:offset + size * count])]
    if 1 not in segments or 3 in segments:
        fail("需要可静态运行的 ARM ELF，可执行文件不能依赖动态加载器。")
    return data


binary, output = map(Path, sys.argv[1:])
if output.resolve() == binary.resolve():
    fail("发布包路径不能覆盖二进制。")
executable = read_executable(binary)
components = {
    "wrt-proxy": executable,
    "SHA256SUMS": f"{hashlib.sha256(executable).hexdigest()}  wrt-proxy\n".encode(),
}

raw = io.BytesIO()
with tarfile.open(fileobj=raw, mode="w|", format=tarfile.USTAR_FORMAT) as archive:
    for name, data in components.items():
        member = tarfile.TarInfo(name)
        member.size = len(data)
        member.mode = 0o644 if name == "SHA256SUMS" else 0o755
        archive.addfile(member, io.BytesIO(data))

payload = raw.getvalue()
compressed = io.BytesIO()
with gzip.GzipFile(filename="", mode="wb", fileobj=compressed, mtime=0) as output_file:
    output_file.write(payload)
bundle = compressed.getvalue()
if len(bundle) > 1024 * 1024:
    compressor = shutil.which("zopfli")
    if compressor is None:
        fail("常规 gzip 包超过 1 MiB。请安装发布机压缩工具：cargo install zopfli --locked --version 0.8.3")
    with tempfile.TemporaryDirectory(prefix="wrt-proxy-compression-") as work:
        tar = Path(work) / "release.tar"
        tar.write_bytes(payload)
        subprocess.run([compressor, str(tar)], check=True)
        bundle = tar.with_suffix(".tar.gz").read_bytes()
    if gzip.decompress(bundle) != payload:
        fail("压缩包校验失败。")
if len(bundle) > 1024 * 1024:
    fail("发布包超过 1 MiB。")

with tempfile.NamedTemporaryFile(dir=output.parent, prefix=".wrt-proxy-release.", delete=False) as temp:
    stage = Path(temp.name)
    try:
        temp.write(bundle)
        temp.flush()
        stage.replace(output)
    finally:
        stage.unlink(missing_ok=True)

print(f"wrt-proxy 二进制 {len(executable):,} 字节，发布包 {len(bundle):,} 字节")
print(output.resolve())
PY
