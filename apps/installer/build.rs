fn main() {
    let config = origiri_build::configure(slint_build::CompilerConfiguration::new());
    slint_build::compile_with_config("ui/main.slint", config).unwrap();
    origiri_build::embed_msi_from_env("OMNIPUT");
}
