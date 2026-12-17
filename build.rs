fn main() {
    // NAPI link setup is native-only; wasm32 builds are Workers.
    if std::env::var("CARGO_CFG_TARGET_ARCH").as_deref() != Ok("wasm32") {
        napi_build::setup();
    }
}
