//! 1. Embeds the signed v100bar0.sys into RunV100.exe when V100BAR0_SYS points
//!    at it (build.ps1 sets it). Without it the embedded copy is empty and
//!    RunV100 says it was built without the helper.
//! 2. On MSVC, links a resource file into RunV100.exe with its icon and
//!    manifest (Administrator, common controls v6, DPI aware). The .res is
//!    written here directly, so no resource compiler is needed.
use std::path::{Path, PathBuf};

const RT_ICON: u16 = 3;
const RT_GROUP_ICON: u16 = 14;
const RT_MANIFEST: u16 = 24;

fn main() {
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    println!("cargo:rerun-if-env-changed=V100BAR0_SYS");
    let sys = out_dir.join("v100bar0.sys");
    match std::env::var("V100BAR0_SYS") {
        Ok(path) if !path.is_empty() => {
            println!("cargo:rerun-if-changed={path}");
            std::fs::copy(&path, &sys).expect("copy V100BAR0_SYS");
        }
        _ => std::fs::write(&sys, b"").expect("write empty placeholder"),
    }

    println!("cargo:rerun-if-changed=assets/runv100.ico");
    println!("cargo:rerun-if-changed=assets/runv100.manifest");
    let windows = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows");
    let msvc = std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if windows && msvc {
        let res = out_dir.join("runv100.res");
        std::fs::write(&res, resources(Path::new("assets"))).expect("write runv100.res");
        println!("cargo:rustc-link-arg-bin=RunV100={}", res.display());
    }
}

/// A .res file: an empty header entry, one RT_ICON per image, the
/// RT_GROUP_ICON directory (id 1) and the manifest (id 1).
fn resources(assets: &Path) -> Vec<u8> {
    let ico = std::fs::read(assets.join("runv100.ico")).expect("read runv100.ico");
    let manifest = std::fs::read(assets.join("runv100.manifest")).expect("read runv100.manifest");
    let u16_at = |i: usize| u16::from_le_bytes([ico[i], ico[i + 1]]);
    let u32_at = |i: usize| u32::from_le_bytes([ico[i], ico[i + 1], ico[i + 2], ico[i + 3]]);
    assert!(u16_at(0) == 0 && u16_at(2) == 1, "runv100.ico is not an icon file");
    let count = u16_at(4) as usize;

    let mut res = Vec::new();
    entry(&mut res, 0, 0, 0, &[]);
    let mut group = Vec::new();
    group.extend_from_slice(&[0, 0, 1, 0]);
    group.extend_from_slice(&(count as u16).to_le_bytes());
    for n in 0..count {
        let e = 6 + 16 * n;
        let (len, offset) = (u32_at(e + 8) as usize, u32_at(e + 12) as usize);
        let id = (n + 1) as u16;
        entry(&mut res, RT_ICON, id, 0x1010, &ico[offset..offset + len]);
        group.extend_from_slice(&ico[e..e + 12]);
        group.extend_from_slice(&id.to_le_bytes());
    }
    entry(&mut res, RT_GROUP_ICON, 1, 0x1030, &group);
    entry(&mut res, RT_MANIFEST, 1, 0x0030, &manifest);
    res
}

fn entry(res: &mut Vec<u8>, kind: u16, name: u16, flags: u16, data: &[u8]) {
    let lang: u16 = if kind == 0 { 0 } else { 0x0409 };
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&32u32.to_le_bytes());
    for v in [0xFFFF, kind, 0xFFFF, name] {
        res.extend_from_slice(&u16::to_le_bytes(v));
    }
    res.extend_from_slice(&0u32.to_le_bytes()); // DataVersion
    res.extend_from_slice(&flags.to_le_bytes());
    res.extend_from_slice(&lang.to_le_bytes());
    res.extend_from_slice(&0u32.to_le_bytes()); // Version
    res.extend_from_slice(&0u32.to_le_bytes()); // Characteristics
    res.extend_from_slice(data);
    while !res.len().is_multiple_of(4) {
        res.push(0);
    }
}
