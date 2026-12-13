use std::{env, path::PathBuf, process::Command};

fn main() {
    let source = "src/core/tls_pipe/mbedtls.c";
    println!("cargo:rerun-if-changed={source}");
    if env::var("TARGET").as_deref() != Ok("armv7-unknown-linux-musleabihf") {
        return;
    }
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo build output"));
    let status = Command::new("zig")
        .args([
            "cc",
            "-target",
            "arm-linux-musleabihf",
            "-mcpu=cortex_a7",
            "-dynamic",
            "-Os",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Wl,-s",
            "-Wl,-dynamic-linker,/lib/ld-musl-armhf.so.1",
            source,
            "-o",
        ])
        .arg(out.join("wrt-tls-mbed"))
        .status()
        .expect("Zig is required to build the ARMv7 release");
    assert!(
        status.success(),
        "failed to build the ARMv7 Mbed TLS worker"
    );
}
