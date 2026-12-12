use lasper_guest_protocol::BUILD_CAPACITIES;
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

const SOURCE: &str = "src/session/shell/executor.c";

pub(super) fn build(output: &Path) {
    println!("cargo:rerun-if-changed=build/shell.rs");
    println!("cargo:rerun-if-changed={SOURCE}");
    println!("cargo:rerun-if-changed=src/session/shell/executor.h");
    println!("cargo:rerun-if-env-changed=ZIG");
    println!("cargo:rerun-if-env-changed=LASPER_PAM_HEADERS");

    let zig = env::var_os("ZIG").unwrap_or_else(|| "zig".into());
    let include =
        PathBuf::from(env::var_os("LASPER_PAM_HEADERS").unwrap_or_else(|| "/usr/include".into()));
    for header in ["pam_appl.h", "_pam_types.h", "_pam_compat.h"] {
        let path = include.join("security").join(header);
        assert!(
            path.is_file(),
            "missing Linux-PAM header {}; set LASPER_PAM_HEADERS to the directory containing security/",
            path.display()
        );
        println!("cargo:rerun-if-changed={}", path.display());
    }

    write_limits(output);
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap();
    let (page_size, glibc_interpreter, musl_interpreter) = match arch.as_str() {
        "x86_64" => (
            "4096",
            "/lib64/ld-linux-x86-64.so.2",
            "/lib/ld-musl-x86_64.so.1",
        ),
        "aarch64" => (
            "65536",
            "/lib/ld-linux-aarch64.so.1",
            "/lib/ld-musl-aarch64.so.1",
        ),
        _ => panic!("unsupported PAM shell executor target: {arch}"),
    };
    for (variant, abi, interpreter, libc) in [
        ("glibc", "gnu.2.17", glibc_interpreter, "libc.so.6"),
        ("musl", "musl", musl_interpreter, "libc.so"),
    ] {
        let executable = output.join(format!("shell-{variant}"));
        let status = Command::new(&zig)
            .args([
                "cc",
                "-target",
                &format!("{arch}-linux-{abi}"),
                "-dynamic",
                "-std=c17",
                "-Os",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-fPIE",
                "-pie",
                "-s",
                "-Wl,-z,relro,-z,now",
                &format!("-Wl,-z,max-page-size={page_size}"),
            ])
            .arg("-I")
            .arg(output)
            .arg("-idirafter")
            .arg(&include)
            .arg(SOURCE)
            .arg("-ldl")
            .arg("-o")
            .arg(&executable)
            .status()
            .expect("start Zig to build the PAM shell executors");
        assert!(
            status.success(),
            "build the {arch} {variant} PAM shell executor: {status}"
        );
        check_dynamic_link(&executable, interpreter, libc);
    }
}

fn write_limits(output: &Path) {
    let limits = BUILD_CAPACITIES;
    let max_request_bytes =
        limits.user_name_bytes + limits.environment_bytes + limits.command_total_bytes + 3;
    fs::write(
        output.join("executor_limits.h"),
        format!(
            "#define MAX_REQUEST_ENVIRONMENT {}\n#define MAX_REQUEST_ARGUMENTS {}\n#define MAX_REQUEST_BYTES {max_request_bytes}\n",
            limits.environment_entries, limits.command_arguments,
        ),
    )
    .expect("write the PAM shell executor's request limits");
}

fn check_dynamic_link(executable: &Path, interpreter: &str, libc: &str) {
    let output = Command::new("readelf")
        .env("LC_ALL", "C")
        .args(["--wide", "--program-headers", "--dynamic"])
        .arg(executable)
        .output()
        .expect("run readelf (binutils) to inspect the PAM shell executor");
    assert!(
        output.status.success(),
        "readelf {}: {}",
        executable.display(),
        String::from_utf8_lossy(&output.stderr)
    );
    let layout = String::from_utf8_lossy(&output.stdout);
    // Zig 0.14 can succeed with a static musl PIE despite -dynamic. Its dlopen cannot load PAM.
    assert!(
        layout.contains(&format!("[Requesting program interpreter: {interpreter}]"))
            && layout.contains(&format!("Shared library: [{libc}]")),
        "{} must use {interpreter} and shared {libc}; use Zig 0.15.2 for a known working toolchain",
        executable.display()
    );
}
