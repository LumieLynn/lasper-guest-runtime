use std::{path::Path, process::Command};

fn main() {
    let arguments: Vec<_> = std::env::args().skip(1).collect();
    let Some(binary) = arguments
        .windows(2)
        .find(|pair| pair[0] == "--binary")
        .map(|pair| pair[1].as_str())
    else {
        eprintln!("guest IPv4: --binary PATH is required");
        std::process::exit(64);
    };
    let repository = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let binary = repository.join(binary).canonicalize().unwrap();
    let mut command = if arguments.iter().any(|argument| argument == "--sudo") {
        let mut command = Command::new("sudo");
        command.args(["--", "unshare"]);
        command
    } else {
        let mut command = Command::new("unshare");
        command.args(["--user", "--map-root-user"]);
        command
    };
    let status = command
        .args(["--net", "--mount", "python3"])
        .arg(repository.join("crates/guest-runtime/tests/network/ipv4.py"))
        .arg(binary)
        .status()
        .expect("start isolated guest IPv4 tests");
    std::process::exit(status.code().unwrap_or(1));
}
