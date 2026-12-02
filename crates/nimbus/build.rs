use std::env;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let root = env::var("CARGO_MANIFEST_DIR").ok()?;
    let output = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let value = String::from_utf8(output.stdout).ok()?;
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

fn link_macos_symbols() {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    for sym in [
        "_AudioHardwareCreateProcessTap",
        "_AudioHardwareDestroyProcessTap",
    ] {
        println!("cargo:rustc-link-arg=-Wl,-U,{sym}");
    }
}

fn main() {
    link_macos_symbols();
    let tag = env::var("NIMBUS_RELEASE_TAG")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| git(&["describe", "--tags", "--always", "--dirty"]))
        .unwrap_or_else(|| "dev".into());
    let commit = env::var("NIMBUS_RELEASE_COMMIT")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| git(&["rev-parse", "--short=12", "HEAD"]))
        .unwrap_or_else(|| "unknown".into());
    let commit: String = commit.chars().take(12).collect();
    println!("cargo:rustc-env=NIMBUS_BUILD_TAG={tag}");
    println!("cargo:rustc-env=NIMBUS_BUILD_COMMIT={commit}");
    println!("cargo:rerun-if-env-changed=NIMBUS_RELEASE_TAG");
    println!("cargo:rerun-if-env-changed=NIMBUS_RELEASE_COMMIT");
    println!("cargo:rerun-if-changed=build.rs");
}
