use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=DORAT_BUILD_TAG");
    println!("cargo:rerun-if-changed=../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../.git/logs/HEAD");

    let pkg_ver = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.1.0".to_string());
    let tag = std::env::var("DORAT_BUILD_TAG")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(git_short_rev);

    let full_version = match tag {
        Some(rev) => format!("{pkg_ver}+{rev}"),
        None => pkg_ver,
    };
    println!("cargo:rustc-env=DORAT_BUILD_VERSION={full_version}");
}

fn git_short_rev() -> Option<String> {
    let out = Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let rev = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if rev.is_empty() { None } else { Some(rev) }
}
