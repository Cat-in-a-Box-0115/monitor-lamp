fn main() {
    let config = slint_build::CompilerConfiguration::new().with_style("fluent-dark".into());
    slint_build::compile_with_config("ui/app.slint", config).expect("Slint build failed");

    let target = std::env::var("CARGO_CFG_TARGET_OS").unwrap();
    if target == "windows" {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/icon.ico");
        res.set("ProductName", "Detent");
        res.set("FileDescription", "Detent");
        res.compile().expect("resource compile failed");
    }
    if target == "macos" {
        let mut sources = vec!["desktop", "capture", "audio", "tray", "media"];
        if std::env::var_os("CARGO_FEATURE_EXPERIMENTAL_BLE").is_some() {
            sources.push("knob_ble");
            println!("cargo:rustc-link-lib=framework=CoreBluetooth");
        }
        let mut build = cc::Build::new();
        build.flag("-fobjc-arc");
        for source in sources {
            let path = format!("src/platform/macos/{source}.m");
            println!("cargo:rerun-if-changed={path}");
            build.file(path);
        }
        build.compile("detent_macos");
        let plist = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/macos/Info.plist");
        println!("cargo:rerun-if-changed={}", plist.display());
        println!("cargo:rustc-link-arg-bin=detent=-Wl,-sectcreate,__TEXT,__info_plist,{}", plist.display());
        for framework in [
            "AppKit", "CoreGraphics", "UniformTypeIdentifiers", "ScreenCaptureKit", "CoreMedia",
            "CoreVideo", "CoreAudio", "AudioToolbox", "CoreServices", "ImageIO",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
