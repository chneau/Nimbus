fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    for sym in [
        "_AudioHardwareCreateProcessTap",
        "_AudioHardwareDestroyProcessTap",
    ] {
        println!("cargo:rustc-link-arg=-Wl,-U,{sym}");
    }
}
