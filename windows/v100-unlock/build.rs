//! Embeds the signed v100bar0.sys into RunV100.exe when V100BAR0_SYS points
//! at it (build.ps1 sets it). Without it the embedded copy is empty and
//! RunV100 says it was built without the helper.
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=V100BAR0_SYS");
    let out = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR")).join("v100bar0.sys");
    match std::env::var("V100BAR0_SYS") {
        Ok(path) if !path.is_empty() => {
            println!("cargo:rerun-if-changed={path}");
            std::fs::copy(&path, &out).expect("copy V100BAR0_SYS");
        }
        _ => std::fs::write(&out, b"").expect("write empty placeholder"),
    }
}
