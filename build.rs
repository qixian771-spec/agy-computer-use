fn main() {
    #[cfg(target_os = "macos")]
    {
        println!("cargo:rerun-if-changed=native/macos/macos_pal.m");
        println!("cargo:rerun-if-changed=native/macos/macos_pal.h");

        cc::Build::new()
            .file("native/macos/macos_pal.m")
            .include("native/macos")
            .flag("-fobjc-arc")
            .flag("-O3")
            .flag("-Wno-deprecated-declarations")
            .compile("macos_pal");

        let frameworks = [
            "Cocoa",
            "AppKit",
            "Foundation",
            "QuartzCore",
            "CoreGraphics",
            "CoreMedia",
            "CoreVideo",
            "CoreImage",
            "ImageIO",
            "UniformTypeIdentifiers",
            "ScreenCaptureKit",
            "ApplicationServices",
            "Vision",
        ];

        for fw in frameworks {
            println!("cargo:rustc-link-lib=framework={fw}");
        }
    }
}
