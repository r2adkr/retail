fn main() {
    println!("cargo:rerun-if-changed=assets/retail.ico");
    let target = |k: &str| std::env::var(k).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") == "windows" && target("CARGO_CFG_TARGET_ENV") == "msvc" {
        // DLLs from System32 only, not the program's folder (as retail-tray)
        println!("cargo:rustc-link-arg-bins=/DEPENDENTLOADFLAG:0x800");
    }
    // gpui takes the window's icon from resource 1
    #[cfg(windows)]
    winresource::WindowsResource::new()
        .set_icon_with_id("assets/retail.ico", "1")
        .compile()
        .expect("adding the icon");
}
