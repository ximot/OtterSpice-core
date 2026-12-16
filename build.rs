//! The Swift app embeds the dylib from scripts/build-xcframework.sh and finds it through its
//! rpath, so its install name must not be the absolute build path rustc would use.
fn main() {
    if std::env::var("CARGO_CFG_TARGET_VENDOR").as_deref() == Ok("apple") {
        println!("cargo:rustc-cdylib-link-arg=-Wl,-install_name,@rpath/libotterspice_core.dylib");
    }
}
