fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/input.proto");
    prost_build::compile_protos(&["proto/input.proto"], &["proto"])?;
    Ok(())
}
