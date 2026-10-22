fn main() {
    tauri_build::build();
    // The unit-test executable also links the native dialog plugin. It needs
    // Common Controls v6 just like the desktop binary (TaskDialogIndirect).
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows")
        && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc")
    {
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!(
            r#"cargo:rustc-link-arg=/MANIFESTDEPENDENCY:type='win32' name='Microsoft.Windows.Common-Controls' version='6.0.0.0' processorArchitecture='*' publicKeyToken='6595b64144ccf1df' language='*'"#
        );
        // Tauri's resource.lib already contains the application's manifest.
        // Suppress only the linker-generated manifest for that binary.
        println!("cargo:rustc-link-arg-bin=mongopilot=/MANIFEST:NO");
    }
}
