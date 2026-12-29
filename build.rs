//! Puts the commit of the build into `BUILD_COMMIT`, with "-dirty" if files are changed.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| text.trim().to_owned())
}

fn main() {
    for path in [
        "build.rs",
        "Cargo.toml",
        "Cargo.lock",
        "src",
        "packaging",
        ".git/HEAD",
        ".git/index",
        ".git/logs/HEAD",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let commit = git(&["rev-parse", "--short", "HEAD"])
        .filter(|commit| !commit.is_empty())
        .map(|commit| {
            let changed = git(&["status", "--porcelain", "--untracked-files=no"]);
            if changed.is_some_and(|changed| changed.is_empty()) {
                commit
            } else {
                format!("{commit}-dirty")
            }
        })
        .unwrap_or_else(|| "unknown".to_owned());
    println!("cargo:rustc-env=BUILD_COMMIT={commit}");
}
