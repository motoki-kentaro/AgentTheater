//! sherpa-onnx-sys copies its libraries next to the binaries of the profile, but the
//! search path it emits does not reach dependent crates. Tests live one level deeper.
fn main() {
    println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN:$ORIGIN/..");
}
