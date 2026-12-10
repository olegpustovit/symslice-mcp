//! Root binary build script: macOS SDK linker flag only. The engine crate
//! owns the SYMSLICE_BUILD_* compile-time env vars.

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

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(target_os = "macos")]
    macos_link_sdk();
}
