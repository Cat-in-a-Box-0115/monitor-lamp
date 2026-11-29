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
        let sources = ["desktop", "capture", "audio", "tray"];
        let mut build = cc::Build::new();
        build.flag("-fobjc-arc");
        for source in sources {
            let path = format!("src/platform/macos/{source}.m");
            println!("cargo:rerun-if-changed={path}");
            build.file(path);
        }
        build.compile("detent_macos");
        for framework in [
            "AppKit", "CoreGraphics", "UniformTypeIdentifiers", "ScreenCaptureKit", "CoreMedia",
            "CoreVideo", "CoreAudio", "AudioToolbox",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
