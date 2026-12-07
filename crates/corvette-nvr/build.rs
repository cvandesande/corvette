//! Gives the starting line its commit: the environment value, else `git rev-parse`, else unknown.
include!("build_commit.rs");

fn main() {
    println!("cargo:rerun-if-env-changed=CORVETTE_BUILD_COMMIT");
    for candidate in [".git/HEAD", "../.git/HEAD", "../../.git/HEAD"] {
        if std::path::Path::new(candidate).exists() {
            println!("cargo:rerun-if-changed={candidate}");
        }
    }
    let from_env = std::env::var("CORVETTE_BUILD_COMMIT").ok();
    println!(
        "cargo:rustc-env=CORVETTE_BUILD_COMMIT={}",
        choose_build_commit(from_env.as_deref(), git_head().as_deref())
    );
}

fn git_head() -> Option<String> {
    let output = std::process::Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}
