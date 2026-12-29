//! Windows without the Media Feature Pack (the editions with an N) lacks these libraries. Loaded when they are used, they keep
//! nobody from chatting; `wire-media` looks for them first.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let target = |what: &str| std::env::var(format!("CARGO_CFG_TARGET_{what}")).unwrap_or_default();
    if target("OS") == "windows" && target("ENV") == "msvc" {
        for library in ["mf", "mfplat", "mfreadwrite"] {
            println!("cargo:rustc-link-arg-bins=/DELAYLOAD:{library}.dll");
        }
        println!("cargo:rustc-link-arg-bins=delayimp.lib");
    }
}
