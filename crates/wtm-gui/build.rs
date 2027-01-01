//! Build script: says which engine draws the app, and embeds the app icon in
//! `wtm-gui.exe` on Windows, where gpui loads resource id 1 as the window icon.

fn main() {
    // `cfg(coffee)`: Coffee draws the app. It runs only on Apple silicon Macs;
    // GPUI draws everywhere else. Keep this in step with the two dependency
    // tables in Cargo.toml.
    println!("cargo:rustc-check-cfg=cfg(coffee)");
    let target = |key| std::env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") == "macos" && target("CARGO_CFG_TARGET_ARCH") == "aarch64" {
        println!("cargo:rustc-cfg=coffee");
    }

    println!("cargo:rerun-if-changed=resources/windows/wtm-gui.rc");
    println!("cargo:rerun-if-changed=resources/windows/wtm.ico");

    // `embed-resource` is a build dependency only on Windows hosts (see
    // Cargo.toml), so it is called only in that case. The target check covers
    // a cross-compile from Windows to another OS.
    #[cfg(windows)]
    {
        if std::env::var_os("CARGO_CFG_TARGET_OS").is_some_and(|os| os == "windows") {
            embed_resource::compile("resources/windows/wtm-gui.rc", embed_resource::NONE)
                .manifest_optional()
                .expect("could not embed the app icon");
        }
    }
}
