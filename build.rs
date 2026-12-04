use embed_manifest::manifest::DpiAwareness;
use embed_manifest::{embed_manifest, new_manifest};

fn main() {
    // The manifest enables per-monitor DPI awareness and declares Windows 8+
    // compatibility, which is required for layered *child* windows (the widget
    // is embedded as a child of the taskbar).
    if std::env::var_os("CARGO_CFG_WINDOWS").is_some() {
        embed_manifest(new_manifest("Anemon").dpi_awareness(DpiAwareness::PerMonitorV2))
            .expect("unable to embed manifest");
        // Resource ID 1: the app icon (Explorer, taskbar, window title bars).
        // Needs rc.exe (MSVC) or windres (GNU); without one the build still
        // succeeds, just without the icon.
        match embed_resource::compile("assets/anemon.rc", embed_resource::NONE) {
            embed_resource::CompilationResult::NotAttempted(why) => {
                println!("cargo:warning=app icon not embedded: {why}")
            }
            embed_resource::CompilationResult::Failed(why) => {
                panic!("unable to embed resources: {why}")
            }
            _ => {}
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/anemon.rc");
    println!("cargo:rerun-if-changed=assets/anemon.ico");
}
