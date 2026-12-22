//! Build script: embeds the app icon in `wtm-gui.exe` on Windows.
//!
//! gpui loads resource id 1 as the window icon. Every other target gets
//! nothing from this script.

fn main() {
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
