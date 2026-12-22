//! Gives `baud.exe` a larger main-thread stack on Windows.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Windows gives the main thread 1 MB unless the executable asks for more, and opening a
    // second window in a debug build overflows it (anomalyco/rune#11769). 8 MB is the usual
    // size on macOS and Linux. It's only reserved: memory is used as the stack grows.
    let target = |key: &str| std::env::var(key).unwrap_or_default();
    if target("CARGO_CFG_TARGET_OS") == "windows" && target("CARGO_CFG_TARGET_ENV") == "msvc" {
        println!("cargo:rustc-link-arg-bins=/STACK:8388608");
    }
}
