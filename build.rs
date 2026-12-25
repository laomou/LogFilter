// Embed the application icon into the Windows executable so Explorer and the
// taskbar show it on the .exe itself. No-op for non-Windows targets (the
// runtime window icon in main.rs and the macOS app bundle cover other platforms).
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.compile()
            .unwrap_or_else(|e| panic!("failed to embed Windows icon: {e}"));
    }
}
