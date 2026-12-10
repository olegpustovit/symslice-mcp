//! Engine build script: emit SYMSLICE_BUILD_SHA and SYMSLICE_BUILD_TIME env
//! vars for `config::defaults` so every response advertises the running
//! binary's build stamp. On macOS, also inject the Xcode SDK path so test
//! binaries link against the correct `libc++` under Nix shells.

fn git(args: &[&str]) -> Option<String> {
    std::process::Command::new("git")
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

fn watch_git_head() {
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={head}");
    }
    if let Some(reference) = git(&["symbolic-ref", "--quiet", "HEAD"])
        && let Some(path) = git(&["rev-parse", "--git-path", &reference])
    {
        let path = std::path::Path::new(&path);
        // A commit on a packed branch creates a loose ref in this directory.
        if !path.exists()
            && let Some(packed) = git(&["rev-parse", "--git-path", "packed-refs"])
            && std::path::Path::new(&packed).exists()
        {
            println!("cargo:rerun-if-changed={packed}");
        }
        if let Some(existing) = path.ancestors().find(|ancestor| ancestor.exists()) {
            println!("cargo:rerun-if-changed={}", existing.display());
        }
    }
}

fn emit_build_stamp() {
    let sha = git(&["rev-parse", "--short=12", "HEAD"]).unwrap_or_else(|| "unknown".to_string());
    println!("cargo:rustc-env=SYMSLICE_BUILD_SHA={sha}");

    let t = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0)
        });
    println!("cargo:rustc-env=SYMSLICE_BUILD_TIME={t}");
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
}

#[cfg(target_os = "macos")]
fn macos_link_sdk() {
    println!("cargo:rerun-if-env-changed=SDKROOT");
    if std::env::var_os("SDKROOT").is_some() {
        return;
    }
    let output = match std::process::Command::new("xcrun")
        .args(["--show-sdk-path"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return,
    };
    let sdk_root = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if sdk_root.is_empty() {
        return;
    }
    println!("cargo:rustc-link-arg=-isysroot");
    println!("cargo:rustc-link-arg={sdk_root}");
}

#[cfg(not(target_os = "macos"))]
fn macos_link_sdk() {}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    watch_git_head();
    emit_build_stamp();
    macos_link_sdk();
}
