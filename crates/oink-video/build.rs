fn main() {
    println!("cargo:rerun-if-changed=native/capture.m");
    println!("cargo:rerun-if-changed=native/window_tools.inc");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let mut native = cc::Build::new();
    if std::env::var_os("CARGO_FEATURE_TEST_SUPPORT").is_some() {
        println!("cargo:rerun-if-changed=native/shuttle_fixture.m");
        native.file("native/shuttle_fixture.m");
    }
    native
        .file("native/capture.m")
        .flag("-fobjc-arc")
        .flag("-std=c11")
        .flag("-mmacosx-version-min=14.2")
        .warnings(true)
        .compile("oink_video_capture");
    for framework in [
        "Foundation",
        "AppKit",
        "ApplicationServices",
        "ScreenCaptureKit",
        "VideoToolbox",
        "CoreMedia",
        "CoreVideo",
        "CoreGraphics",
        "IOKit",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
