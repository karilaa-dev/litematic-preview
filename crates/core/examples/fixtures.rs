//! Generate redistributable, deterministic test scenes without game assets.
use anyhow::{Context, Result};
use fastnbt::LongArray;
use flate2::{write::GzEncoder, Compression};
use serde::Serialize;
use std::{collections::BTreeMap, fs::File, io::Write, path::PathBuf};

#[derive(Copy, Clone, Serialize)]
struct Vec3 {
    x: i32,
    y: i32,
    z: i32,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct State<'a> {
    name: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    properties: BTreeMap<&'a str, &'a str>,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct Region<'a> {
    position: Vec3,
    size: Vec3,
    block_state_palette: Vec<State<'a>>,
    block_states: LongArray,
}

#[derive(Serialize)]
#[serde(rename_all = "PascalCase")]
struct FileContents<'a> {
    version: i32,
    minecraft_data_version: i32,
    metadata: BTreeMap<&'a str, &'a str>,
    regions: BTreeMap<&'a str, Region<'a>>,
}

// A keep with four roofed towers, crenellated curtain walls, and a front gate.
fn castle(x: i32, y: i32, z: i32, n: i32) -> u32 {
    let cx = x - n / 2;
    let cz = z - n / 2;
    let (dx, dz) = (cx.abs(), cz.abs());
    let outer = n * 3 / 8;
    let radius = (n / 10).max(2);
    let wall = n / 4;
    let tower = wall + radius;
    if y == 0 {
        return if dx <= 1 && cz >= 0 { 2 } else { 1 };
    }
    let radius2 = (dx - outer).pow(2) + (dz - outer).pow(2);
    if radius2 <= radius * radius {
        if y <= tower {
            if y > 3 && y % 5 == 1 && (cx % 3 == 0 || cz % 3 == 0) {
                return 5;
            }
            return if y == tower || y % 7 == 0 { 4 } else { 2 };
        }
        let roof_r = radius - (y - tower - 1) / 2;
        if roof_r >= 0 && radius2 <= roof_r * roof_r {
            return 3;
        }
        return 0;
    }
    if dx <= outer && dz <= outer && dx.max(dz) >= outer - 1 {
        let gate = cz >= outer - 1 && dx <= radius / 2 && y < wall - 1;
        if !gate && (y < wall || (y <= wall + 1 && (x + z) % 4 < 2)) {
            return 2;
        }
    }
    if dx <= n / 6 && dz <= n / 5 {
        if y < wall + 3 {
            return if (x + z) % 4 < 2 && y % 5 == 2 { 5 } else { 4 };
        }
        if dx + y - wall - 3 <= n / 6 + 1 {
            return 6;
        }
    }
    if y == 1 && dx < outer - radius && dz < outer - radius {
        return if dx < 2 {
            7
        } else if (x * 13 + z * 7) % 23 == 0 {
            8
        } else {
            0
        };
    }
    0
}

fn write_castle(dir: &std::path::Path, name: &str, n: i32) -> Result<()> {
    let h = n / 4 + 3 * (n / 10).max(2) + 2;
    let palette = [
        "air",
        "grass_block",
        "stone_bricks",
        "oxidized_copper",
        "oak_planks",
        "glass",
        "red_terracotta",
        "gravel",
        "poppy",
    ];
    let names = palette.map(|name| format!("minecraft:{name}"));
    let states = names
        .iter()
        .map(|name| State {
            name,
            properties: BTreeMap::new(),
        })
        .collect();
    let mut packed = vec![0i64; (n * n * h) as usize / 16 + usize::from((n * n * h) % 16 != 0)];
    let mut occupied = 0;
    for y in 0..h {
        for z in 0..n {
            for x in 0..n {
                let cell = ((y * n + z) * n + x) as usize;
                let value = castle(x, y, z, n);
                if value != 0 {
                    occupied += 1;
                }
                packed[cell / 16] |= (value as i64) << (4 * (cell % 16));
            }
        }
    }
    let region = Region {
        position: Vec3 {
            x: n / 2,
            y: 0,
            z: -(n / 2),
        },
        size: Vec3 { x: -n, y: h, z: n },
        block_state_palette: states,
        block_states: LongArray::new(packed),
    };
    let doc = FileContents {
        version: 7,
        minecraft_data_version: 3955,
        metadata: BTreeMap::from([("Name", name), ("Author", "Litematic Preview")]),
        regions: BTreeMap::from([("Castle", region)]),
    };
    let path = dir.join(format!("{name}.litematic"));
    let mut gz = GzEncoder::new(File::create(&path)?, Compression::default());
    gz.write_all(&fastnbt::to_bytes(&doc)?)?;
    gz.finish()?;
    println!(
        "{} {n}x{h}x{n} ({} cells, {occupied} occupied)",
        path.display(),
        n * n * h
    );
    Ok(())
}

fn main() -> Result<()> {
    let out = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .context("usage: fixtures OUTPUT_DIRECTORY")?,
    );
    std::fs::create_dir_all(&out)?;
    for (name, size) in [("small", 23), ("medium", 63), ("large", 151)] {
        write_castle(&out, name, size)?;
    }
    Ok(())
}
