fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=proto/clipboard.proto");
    prost_build::compile_protos(&["proto/clipboard.proto"], &["proto"])?;
    Ok(())
}
