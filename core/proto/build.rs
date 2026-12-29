use std::path::PathBuf;

const PROTOS: [&str; 17] = [
    "common",
    "project",
    "mission",
    "tree",
    "plan",
    "pr",
    "routing",
    "environment",
    "search",
    "events",
    "mesh",
    "docs",
    "artifact",
    "browser",
    "update",
    "schedule",
    "desktop",
];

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
    println!("cargo:rerun-if-env-changed=PROTOC");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR")?);
    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        // Sorted maps keep re-encoded command bytes, and so idempotency digests, deterministic.
        .btree_map(".")
        // `account_login.rs` writes their `Debug`, which hides the code and the sign-in link.
        .skip_debug([
            "akort.v1.ContinueAccountLoginRequest",
            "akort.v1.ContinueAccountLoginResponse",
        ])
        .file_descriptor_set_path(out_dir.join("akort_v1_descriptor.bin"))
        .compile_protos(&inputs, &[include_root])?;
    Ok(())
}
