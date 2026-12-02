fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/input.proto");
    println!("cargo:rerun-if-changed=proto/net.proto");
    println!("cargo:rerun-if-changed=proto/ipc.proto");
    prost_build::compile_protos(
        &["proto/input.proto", "proto/net.proto", "proto/ipc.proto"],
        &["proto"],
    )?;
    Ok(())
}
