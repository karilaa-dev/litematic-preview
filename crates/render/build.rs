//! Embed a prepared local pack into both consumers of litematic-render. A source
//! build with no pack stays offline and uses the built-in fallback geometry.
use sha2::{Digest, Sha256};
use std::{env, fs, path::PathBuf};

const TILE: usize = 16;
const WIDTH: usize = 1024;
const PER_ROW: usize = WIDTH / TILE;

fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\n' | b'\r' | b'\t') {
        i += 1;
    }
    i
}

/// Scan a JSON string starting at opening `"`. Returns `(start_of_open_quote, end_after_close_quote, has_escape)`.
fn scan_json_str(b: &[u8], start: usize) -> (usize, usize, bool) {
    assert_eq!(b[start], b'"', "expected JSON string");
    let mut i = start + 1;
    let mut has_escape = false;
    while i < b.len() {
        let c = b[i];
        if c == b'"' {
            return (start, i + 1, has_escape);
        }
        if c == b'\\' {
            has_escape = true;
            i += 2;
        } else {
            i += 1;
        }
    }
    panic!("unterminated JSON string in embedded asset pack");
}

fn scan_u16(b: &[u8], start: usize) -> (u16, usize) {
    let mut i = start;
    let mut val = 0u32;
    while i < b.len() && b[i].is_ascii_digit() {
        val = val * 10 + u32::from(b[i] - b'0');
        i += 1;
    }
    assert!(i > start && val <= u16::MAX as u32, "invalid u16 tile id");
    (val as u16, i)
}

fn scan_str_map(b: &[u8], base_off: usize, mut i: usize) -> (Vec<(u32, u32, u32, u32)>, usize) {
    i = skip_ws(b, i);
    assert_eq!(b[i], b'{');
    i = skip_ws(b, i + 1);
    let mut out = Vec::new();
    if b[i] == b'}' {
        return (out, i + 1);
    }
    loop {
        i = skip_ws(b, i);
        let (ks, ke, kesc) = scan_json_str(b, i);
        assert!(!kesc, "escaped key in embedded asset pack");
        i = skip_ws(b, ke);
        assert_eq!(b[i], b':');
        i = skip_ws(b, i + 1);
        let (vs, ve, _) = scan_json_str(b, i);
        out.push((
            (base_off + ks + 1) as u32,
            (ke - ks - 2) as u32,
            (base_off + vs) as u32,
            (ve - vs) as u32,
        ));
        i = skip_ws(b, ve);
        match b[i] {
            b',' => i += 1,
            b'}' => return (out, i + 1),
            other => panic!("unexpected byte {other} in JSON string map"),
        }
    }
}

fn scan_tile_map(b: &[u8], base_off: usize, mut i: usize) -> (Vec<(u32, u32, u16)>, usize) {
    i = skip_ws(b, i);
    assert_eq!(b[i], b'{');
    i = skip_ws(b, i + 1);
    let mut out = Vec::new();
    if b[i] == b'}' {
        return (out, i + 1);
    }
    loop {
        i = skip_ws(b, i);
        let (ks, ke, kesc) = scan_json_str(b, i);
        assert!(!kesc, "escaped key in embedded asset pack");
        i = skip_ws(b, ke);
        assert_eq!(b[i], b':');
        i = skip_ws(b, i + 1);
        let (tile, next) = scan_u16(b, i);
        out.push(((base_off + ks + 1) as u32, (ke - ks - 2) as u32, tile));
        i = skip_ws(b, next);
        match b[i] {
            b',' => i += 1,
            b'}' => return (out, i + 1),
            other => panic!("unexpected byte {other} in JSON tile map"),
        }
    }
}

fn build_index(pack: &[u8]) -> Vec<u8> {
    let json_len = u32::from_le_bytes(pack[40..44].try_into().unwrap()) as usize;
    let json = &pack[44..44 + json_len];
    let pixels = &pack[44 + json_len..];
    assert!(
        !pixels.is_empty() && pixels.len().is_multiple_of(WIDTH * TILE * 4),
        "invalid atlas size"
    );

    let mut i = skip_ws(json, 0);
    assert_eq!(json[i], b'{');
    i = skip_ws(json, i + 1);
    let mut states = Vec::new();
    let mut models = Vec::new();
    let mut tiles = Vec::new();
    while i < json.len() && json[i] != b'}' {
        let (ks, ke, _) = scan_json_str(json, i);
        let key = &json[ks + 1..ke - 1];
        i = skip_ws(json, ke);
        assert_eq!(json[i], b':');
        i = skip_ws(json, i + 1);
        match key {
            b"states" => {
                let (m, next) = scan_str_map(json, 44, i);
                states = m;
                i = next;
            }
            b"models" => {
                let (m, next) = scan_str_map(json, 44, i);
                models = m;
                i = next;
            }
            b"tiles" => {
                let (m, next) = scan_tile_map(json, 44, i);
                tiles = m;
                i = next;
            }
            other => panic!(
                "unexpected top-level key {:?}",
                String::from_utf8_lossy(other)
            ),
        }
        i = skip_ws(json, i);
        if json[i] == b',' {
            i = skip_ws(json, i + 1);
        }
    }

    states.sort_unstable_by(|a, b| {
        pack[a.0 as usize..(a.0 + a.1) as usize].cmp(&pack[b.0 as usize..(b.0 + b.1) as usize])
    });
    models.sort_unstable_by(|a, b| {
        pack[a.0 as usize..(a.0 + a.1) as usize].cmp(&pack[b.0 as usize..(b.0 + b.1) as usize])
    });
    tiles.sort_unstable_by(|a, b| {
        pack[a.0 as usize..(a.0 + a.1) as usize].cmp(&pack[b.0 as usize..(b.0 + b.1) as usize])
    });

    let tile_count = pixels.len() / (TILE * TILE * 4);
    assert!(
        tiles.iter().all(|t| usize::from(t.2) < tile_count),
        "invalid texture reference"
    );
    let mut alpha = vec![0u8; tile_count];
    let tile_rows = tile_count / PER_ROW;
    for tr in 0..tile_rows {
        for y in 0..TILE {
            let row_base = ((tr * TILE + y) * WIDTH) * 4;
            for tc in 0..PER_ROW {
                let a = &mut alpha[tr * PER_ROW + tc];
                if *a == 2 {
                    continue;
                }
                let start = row_base + tc * TILE * 4;
                let slice = &pixels[start..start + TILE * 4];
                for x in 0..TILE {
                    let av = slice[x * 4 + 3];
                    if av != 0 && av != 255 {
                        *a = 2;
                        break;
                    } else if av == 0 {
                        *a = 1;
                    }
                }
            }
        }
    }

    let mut out = Vec::with_capacity(
        16 + states.len() * 16 + models.len() * 16 + tiles.len() * 12 + alpha.len(),
    );
    out.extend_from_slice(&(states.len() as u32).to_le_bytes());
    out.extend_from_slice(&(models.len() as u32).to_le_bytes());
    out.extend_from_slice(&(tiles.len() as u32).to_le_bytes());
    out.extend_from_slice(&(alpha.len() as u32).to_le_bytes());
    for (ko, kl, vo, vl) in states {
        out.extend_from_slice(&ko.to_le_bytes());
        out.extend_from_slice(&kl.to_le_bytes());
        out.extend_from_slice(&vo.to_le_bytes());
        out.extend_from_slice(&vl.to_le_bytes());
    }
    for (ko, kl, vo, vl) in models {
        out.extend_from_slice(&ko.to_le_bytes());
        out.extend_from_slice(&kl.to_le_bytes());
        out.extend_from_slice(&vo.to_le_bytes());
        out.extend_from_slice(&vl.to_le_bytes());
    }
    for (ko, kl, tile) in tiles {
        out.extend_from_slice(&ko.to_le_bytes());
        out.extend_from_slice(&kl.to_le_bytes());
        out.extend_from_slice(&tile.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&alpha);
    out
}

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
        bytes.len() >= 44 && bytes.starts_with(b"LITEMAT1"),
        "expected a pack created by prepare-assets"
    );
    let digest = Sha256::digest(&bytes[40..]);
    assert_eq!(
        &digest[..],
        &bytes[8..40],
        "embedded pack checksum mismatch"
    );
    let idx = build_index(&bytes);
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo output directory"));
    fs::write(out.join("default.pack"), &bytes).expect("write embedded asset pack");
    fs::write(out.join("default.idx"), &idx).expect("write embedded asset index");
    println!("cargo:rustc-cfg=litematic_embedded_assets");
    println!("cargo:rustc-env=LITEMATIC_DEFAULT_REVISION={digest:x}");
}
