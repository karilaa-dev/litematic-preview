//! Embed a prepared local pack into both consumers of litematic-render. A source
//! build with no pack stays offline and uses the built-in fallback geometry.
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=LITEMATIC_ASSET_PACK");
    println!("cargo:rustc-check-cfg=cfg(litematic_embedded_assets)");
    let Some(path) = env::var_os("LITEMATIC_ASSET_PACK") else {
        println!("cargo:rustc-env=LITEMATIC_DEFAULT_REVISION=builtin-1");
        return;
    };
    let path = PathBuf::from(path);
    assert!(
        path.is_absolute(),
        "LITEMATIC_ASSET_PACK must be an absolute path"
    );
    println!("cargo:rerun-if-changed={}", path.display());
    let bytes = fs::read(&path).expect("read LITEMATIC_ASSET_PACK");
    assert!(
        bytes.len() >= 44 && (bytes.starts_with(b"LITEMAT1") || bytes.starts_with(b"LITEMAT2")),
        "expected a pack created by prepare-assets"
    );
    let digest = Sha256::digest(&bytes[40..]);
    assert_eq!(
        &digest[..],
        &bytes[8..40],
        "embedded pack checksum mismatch"
    );
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("default.pack"), &bytes).expect("write embedded asset pack");
    println!("cargo:rustc-cfg=litematic_embedded_assets");
    println!("cargo:rustc-env=LITEMATIC_DEFAULT_REVISION={digest:x}");
}
