//! Link the Windows build as a native-subsystem image that imports only
//! ntdll.dll. Host builds exist for tests and link normally.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let variable = |name: &str| std::env::var(name).unwrap_or_default();
    if variable("CARGO_CFG_TARGET_OS") != "windows" {
        return;
    }
    let arguments: &[&str] = if variable("CARGO_CFG_TARGET_ENV") == "msvc" {
        &[
            "/SUBSYSTEM:NATIVE",
            "/ENTRY:NtProcessStartup",
            "/NODEFAULTLIB",
            "ntdll.lib",
        ]
    } else {
        &[
            "-nostdlib",
            "-Wl,--subsystem,native",
            "-Wl,-e,NtProcessStartup",
            "-lntdll",
        ]
    };
    for argument in arguments {
        println!("cargo:rustc-link-arg-bins={argument}");
    }
}
