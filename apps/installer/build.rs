use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let config = origiri_build::configure(slint_build::CompilerConfiguration::new());
    slint_build::compile_with_config("ui/main.slint", config).unwrap();

    println!("cargo:rerun-if-env-changed=OMNIPUT_EMBEDDED_MSI");
    println!("cargo:rerun-if-env-changed=OMNIPUT_EMBEDDED_PRODUCT_CODE");
    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR set by cargo"));
    let generated = out_dir.join("embedded_msi.rs");

    let msi_line = match env::var("OMNIPUT_EMBEDDED_MSI") {
        Ok(raw) if !raw.trim().is_empty() => {
            let path = fs::canonicalize(&raw).unwrap_or_else(|err| {
                panic!("OMNIPUT_EMBEDDED_MSI `{raw}` could not be resolved: {err}")
            });
            println!("cargo:rerun-if-changed={}", path.display());
            format!(
                "pub const EMBEDDED_MSI: &[u8] = include_bytes!(r#\"{}\"#);\n",
                path.display()
            )
        }
        _ => "pub const EMBEDDED_MSI: &[u8] = &[];\n".to_string(),
    };

    let product_code_line = match env::var("OMNIPUT_EMBEDDED_PRODUCT_CODE") {
        Ok(raw) if !raw.trim().is_empty() => {
            format!("pub const EMBEDDED_PRODUCT_CODE: Option<&str> = Some({raw:?});\n")
        }
        _ => "pub const EMBEDDED_PRODUCT_CODE: Option<&str> = None;\n".to_string(),
    };

    fs::write(&generated, format!("{msi_line}{product_code_line}"))
        .expect("write embedded_msi.rs");
}
