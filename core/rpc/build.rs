use std::path::PathBuf;

include!("../proto/protos.rs");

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
    println!("cargo:rerun-if-changed=../proto/protos.rs");
    println!("cargo:rerun-if-env-changed=PROTOC");

    tonic_prost_build::configure()
        .build_client(true)
        .build_server(true)
        .extern_path(".akort.v1", "::akort_proto::v1")
        .compile_protos(&inputs, &[include_root])?;
    Ok(())
}
