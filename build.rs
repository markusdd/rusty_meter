fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        let mut res = winres::WindowsResource::new();
        res.set_icon("assets/chart-line-solid.ico");
        #[cfg(target_env = "gnu")]
        res.set_toolkit_path("/usr/bin")
            .set_windres_path("x86_64-w64-mingw32-windres");
        res.compile().expect("Failed to compile Windows resource");
    }
    if target_os == "macos" {
        let manifest_dir = std::env::var("CARGO_MANIFEST_DIR").unwrap();
        let plist = std::path::Path::new(&manifest_dir).join("assets/macos/Info.plist");
        println!("cargo:rerun-if-changed={}", plist.display());
        // CoreBluetooth refuses to scan unless the binary carries this usage string.
        println!(
            "cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,{}",
            plist.display()
        );
    }
}
