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
        // Written here so the linker never depends on an extra file in the repo.
        // CoreBluetooth refuses to scan unless the binary carries this usage string.
        let plist = std::path::PathBuf::from(std::env::var("OUT_DIR").unwrap()).join("Info.plist");
        std::fs::write(&plist, MACOS_INFO_PLIST).expect("write Info.plist");
        println!(
            "cargo:rustc-link-arg=-Wl,-sectcreate,__TEXT,__info_plist,{}",
            plist.display()
        );
    }
}

const MACOS_INFO_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>NSBluetoothAlwaysUsageDescription</key>
	<string>Rusty Meter reads measurements from a UNI-T UT-D07A Bluetooth adapter.</string>
	<key>NSBluetoothPeripheralUsageDescription</key>
	<string>Rusty Meter reads measurements from a UNI-T UT-D07A Bluetooth adapter.</string>
</dict>
</plist>
"#;
