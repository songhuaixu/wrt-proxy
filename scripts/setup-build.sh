#!/bin/sh
set -eu

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
crate_dir=$(CDPATH= cd -- "$script_dir/.." && pwd)
tool_dir=${WRT_PROXY_BUILD_TOOLS_DIR:-$crate_dir/target/wrt-proxy-toolchain}
case "$tool_dir" in /*) ;; *) tool_dir=$PWD/$tool_dir ;; esac
zig_version=0.17.1
target=armv7-unknown-linux-musleabihf
tool_path=$tool_dir/zig-$zig_version:$tool_dir/bin

fail() {
    printf '%s\n' "$*" >&2
    exit 1
}

check_tools() {
    PATH="$tool_path:$PATH" zig version 2>/dev/null | grep -Fxq "$zig_version"
}

case "${1:-}" in
    --path)
        [ "$#" -eq 1 ] || fail "用法：sh scripts/setup-build.sh --path"
        check_tools || fail "需要 Zig ${zig_version}。请运行 sh scripts/setup-build.sh。"
        printf '%s\n' "$tool_path"
        exit 0
        ;;
    -h|--help)
        printf '%s\n' '用法：sh scripts/setup-build.sh [本地 Zig 压缩包]'
        exit 0
        ;;
esac

[ "$#" -le 1 ] || fail '用法：sh scripts/setup-build.sh [本地 Zig 压缩包]'
command -v rustup >/dev/null 2>&1 && command -v cargo >/dev/null 2>&1 ||
    fail '请先使用 rustup 安装 Rust，再运行 setup-build.sh。'
command -v python3 >/dev/null 2>&1 || fail '发布打包需要 Python 3。'

case "$(uname -s):$(uname -m)" in
    Darwin:arm64)
        platform=aarch64-macos
        checksum=75f1bc7a1e9852f17ec9a0c1895f767c4ec56d46bc8a834920eece1d0359dd8d
        ;;
    Darwin:x86_64)
        platform=x86_64-macos
        checksum=9af07b20319fbd0c92ee46ad23e81d6a782b1aaea2cfb8dcbff35f1d2c7ddbb7
        ;;
    *) fail 'setup-build.sh 支持 Apple Silicon 和 Intel Mac。' ;;
esac

mkdir -p "$tool_dir"
lock=$tool_dir/.setup.lock
mkdir "$lock" 2>/dev/null || fail "构建工具正在初始化：$lock"
stage=
cleanup() {
    [ -z "$stage" ] || rm -rf -- "$stage"
    rmdir "$lock"
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM

zig_dir=$tool_dir/zig-$zig_version
if [ "$#" -eq 1 ] || [ ! -x "$zig_dir/zig" ]; then
    stage=$(mktemp -d "$tool_dir/.zig.XXXXXXXX")
    name=zig-$platform-$zig_version.tar.xz
    if [ "$#" -eq 1 ]; then
        archive=$1
    else
        archive=$stage/$name
        curl -fL --retry 2 --connect-timeout 15 --proto '=https' \
            "https://ziglang.org/download/$zig_version/$name" -o "$archive"
    fi
    actual=$(shasum -a 256 < "$archive")
    [ "${actual%% *}" = "$checksum" ] || fail "Zig $zig_version 压缩包 SHA-256 校验失败。"
    if [ ! -x "$zig_dir/zig" ]; then
        mkdir "$stage/zig"
        tar -xJf "$archive" -C "$stage/zig" --strip-components 1
        [ "$("$stage/zig/zig" version)" = "$zig_version" ] || fail 'Zig 版本校验失败。'
        mv "$stage/zig" "$zig_dir"
    fi
fi

cd "$crate_dir"
if ! rustup target list --installed | grep -Fxq "$target"; then
    rustup target add "$target"
fi
if [ ! -x "$tool_dir/bin/zopfli" ]; then
    cargo install --root "$tool_dir" --locked --version 0.8.3 zopfli
fi
check_tools || fail '构建工具校验失败。'
printf '%s\n' "构建工具已就绪：$tool_dir" '运行 sh scripts/build-release.sh 生成发布包。'
