use std::path::PathBuf;

#[path = "src/theme/font_cmap.rs"]
mod font_cmap;

fn prepare_fonts() -> std::io::Result<()> {
    let out_dir = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo output directory"));
    println!("cargo:rerun-if-changed=src/theme/font_cmap.rs");

    for name in [
        "Inter-Regular.ttf",
        "Inter-Medium.ttf",
        "JetBrainsMono-Regular.ttf",
        "JetBrainsMono-Italic.ttf",
    ] {
        let path = format!("assets/fonts/{name}");
        println!("cargo:rerun-if-changed={path}");
        let original = std::fs::read(path)?;
        std::fs::write(out_dir.join(name), font_cmap::strip_private_use(&original))?;
    }

    Ok(())
}

fn main() {
    prepare_fonts().expect("could not prepare bundled fonts");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.set("FileDescription", "DBFinch");
        resource.set("ProductName", "DBFinch");

        if let Err(error) = resource.compile() {
            println!("cargo:warning=could not embed the icon: {error}");
        }
    }
}
