fn main() {
    println!("cargo:rerun-if-changed=native");
    println!("cargo:rerun-if-changed=vendor");
    let release = std::env::var("PROFILE").as_deref() == Ok("release");
    let mut build = cc::Build::new();
    build
        .files([
            "vendor/dtoa.c",
            "vendor/libregexp.c",
            "vendor/libunicode.c",
            "vendor/quickjs.c",
            "native/shim.c",
        ])
        .std("gnu11")
        .define("_GNU_SOURCE", None)
        .define("QUICKJS_NG_BUILD", None)
        .define("SYMSLICE_QUICKJS_UTC", None)
        .opt_level(if release { 2 } else { 1 })
        .debug(false)
        .warnings(false);
    // QuickJS's internal asserts stay on in debug and test builds.
    if release {
        build.define("NDEBUG", None);
    }
    build.compile("symslice_quickjs");
    if std::env::var("CARGO_CFG_TARGET_FAMILY").as_deref() == Ok("unix") {
        println!("cargo:rustc-link-lib=m");
    }
}
