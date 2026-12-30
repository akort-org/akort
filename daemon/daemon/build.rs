//! Links the integration tests with packed relative relocations. nextest starts them once per test, and
//! the loader otherwise spends about 10 ms per start on their 700,000 relocations.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    let target = |name: &str| std::env::var(name).unwrap_or_default();
    // glibc reads them since 2.36; other systems keep their default.
    if target("CARGO_CFG_TARGET_OS") == "linux" && target("CARGO_CFG_TARGET_ENV") == "gnu" {
        println!("cargo::rustc-link-arg-tests=-Wl,-z,pack-relative-relocs");
    }
}
