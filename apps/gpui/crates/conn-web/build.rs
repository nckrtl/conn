//! Compiles the macOS AppKit and early malloc-zone shims the embedded CEF browser needs.

fn main() {
    println!("cargo:rerun-if-changed=native/appkit_hooks.m");
    println!("cargo:rerun-if-changed=native/early_malloc_zone.c");
    let is_macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    if is_macos {
        cc::Build::new()
            .file("native/appkit_hooks.m")
            .flag("-fobjc-arc")
            .compile("conn_web_appkit");
        cc::Build::new()
            .file("native/early_malloc_zone.c")
            .warnings(true)
            .extra_warnings(true)
            .compile("conn_web_early_zone");
        println!("cargo:rustc-link-lib=framework=AppKit");
        println!("cargo:rustc-link-lib=framework=CoreFoundation");
        println!("cargo:rustc-link-lib=framework=Foundation");
    }
}
