use std::path::PathBuf;

include!("protos.rs");

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR")?);
    let include_root = manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .ok_or("CARGO_MANIFEST_DIR missing workspace root")?
        .join("proto");
    let inputs: Vec<PathBuf> = PROTOS
        .iter()
        .map(|name| include_root.join(format!("akort/v1/{name}.proto")))
        .collect();
    for input in &inputs {
        println!("cargo:rerun-if-changed={}", input.display());
    }
    println!("cargo:rerun-if-changed=protos.rs");
    println!("cargo:rerun-if-env-changed=PROTOC");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    prost_build::Config::new()
        // Without it `clippy -D warnings` checks the generated types.
        .type_attribute(".", "#[allow(clippy::all)]")
        // Sorted maps keep re-encoded command bytes, and so idempotency digests, deterministic.
        .btree_map(["."])
        // `account_login.rs` and `account_secret.rs` write their `Debug` to hide codes, links and keys.
        .skip_debug([
            "akort.v1.ContinueAccountLoginRequest",
            "akort.v1.ContinueAccountLoginResponse",
            "akort.v1.StoreAccountSecretRequest",
        ])
        .file_descriptor_set_path(out_dir.join("akort_v1_descriptor.bin"))
        .compile_protos(&inputs, &[include_root])?;
    Ok(())
}
