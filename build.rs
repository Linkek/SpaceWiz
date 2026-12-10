fn main() {
    println!("cargo:rerun-if-changed=assets/spacewiz.ico");
    #[cfg(feature = "desktop")]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        winresource::WindowsResource::new()
            .set_icon("assets/spacewiz.ico")
            .set("ProductName", "SpaceWiz")
            .set("FileDescription", "SpaceWiz disk explorer")
            .compile_for("spacewiz")
            .expect("compile the SpaceWiz Windows icon resource");
    }
}
