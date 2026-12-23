//! Icon and version details of the Windows executable.

fn main() {
    let icon = "../../packaging/windows/sqlvanta.ico";
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed={icon}");
    println!("cargo:rerun-if-env-changed=CARGO_PKG_VERSION");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon(icon)
            .set("ProductName", "SQLvanta")
            .set("FileDescription", "SQLvanta command line")
            .set("CompanyName", "Senthil Nasa")
            .set("LegalCopyright", "Copyright (c) 2026 Senthil Nasa");
        res.compile().expect("embed the Windows resources");
    }
}
