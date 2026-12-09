//! On Windows targets, embed the icon (`assets/ra-engine.ico`, drawn by
//! `tools/make_icon.py`) and the version information shown in the file's
//! Properties. Elsewhere nothing to do.

fn main() {
    println!("cargo:rerun-if-changed=../../assets/ra-engine.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon_with_id("../../assets/ra-engine.ico", "1")
        .set("ProductName", "ra-engine")
        .set("FileDescription", "ra-engine: plays Runaway: A Road Adventure from its original executable and data files")
        .set("CompanyName", "Silureth")
        .set("LegalCopyright", "Copyright (c) 2026 Silureth. MIT or Apache-2.0.");
    res.compile().expect("embedding the Windows icon and version information");
}
