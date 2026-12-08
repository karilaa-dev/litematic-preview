//! Bounded reader for the flattened block-state format used by Litematica v5–7.
mod nbt;

use anyhow::{ensure, Context, Result};
use fastnbt::borrow::LongArray;
use flate2::bufread::GzDecoder;
use indexmap::IndexSet;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_COMPRESSED_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_EXPANDED_BYTES: usize = 64 * 1024 * 1024;
pub const MAX_CELLS: usize = 16 * 1024 * 1024;
const MAX_REGIONS: usize = 1024;
const MAX_STATES: usize = 65_536;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "PascalCase")]
pub struct BlockState {
    pub name: String,
    #[serde(default)]
    pub properties: BTreeMap<String, String>,
}

#[derive(Debug)]
pub struct Region {
    pub name: String,
    /// Minimum inclusive world coordinate, even for negative region sizes.
    pub min: [i32; 3],
    pub size: [u32; 3],
    /// Global palette indices. X varies first, then Z, then Y.
    pub blocks: Vec<u32>,
}

impl Region {
    pub fn block_at(&self, xyz: [i32; 3]) -> Option<u32> {
        let mut local = [0; 3];
        for i in 0..3 {
            let d = u32::try_from(i64::from(xyz[i]) - i64::from(self.min[i])).ok()?;
            if d >= self.size[i] {
                return None;
            }
            local[i] = d as usize;
        }
        let [x, y, z] = local;
        Some(self.blocks[(y * self.size[2] as usize + z) * self.size[0] as usize + x])
    }
}

#[derive(Clone, Debug)]
pub struct Preview {
    pub width: u32,
    pub height: u32,
    /// Top to bottom, straight-alpha RGBA.
    pub rgba: Vec<u8>,
}

#[derive(Debug)]
pub struct Scene {
    pub version: i32,
    pub data_version: i32,
    pub palette: Vec<BlockState>,
    pub regions: Vec<Region>,
    pub preview: Option<Preview>,
}

impl Scene {
    /// Lexicographically later regions override earlier ones, including air.
    pub fn block_at(&self, xyz: [i32; 3]) -> u32 {
        self.regions
            .iter()
            .rev()
            .find_map(|r| r.block_at(xyz))
            .unwrap_or(0)
    }

    pub fn bounds(&self) -> Option<([i32; 3], [i32; 3])> {
        let mut min = self.regions.first()?.min;
        let mut max = min;
        for r in &self.regions {
            for i in 0..3 {
                min[i] = min[i].min(r.min[i]);
                max[i] = max[i].max(r.min[i] + (r.size[i] - 1) as i32);
            }
        }
        Some((min, max))
    }

    /// Approximate resident heap size for the scene-cache budget.
    pub fn size_bytes(&self) -> usize {
        self.regions.capacity() * size_of::<Region>()
            + self.palette.capacity() * size_of::<BlockState>()
            + self.preview.as_ref().map_or(0, |p| p.rgba.capacity())
            + self
                .regions
                .iter()
                .map(|r| r.name.capacity() + r.blocks.capacity() * 4)
                .sum::<usize>()
            + self
                .palette
                .iter()
                .map(|p| {
                    p.name.capacity()
                        + p.properties
                            .iter()
                            .map(|(k, v)| k.capacity() + v.capacity() + 96)
                            .sum::<usize>()
                })
                .sum::<usize>()
    }
}

#[derive(Deserialize)]
struct Xyz {
    x: i32,
    y: i32,
    z: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct RawRegion<'a> {
    position: Xyz,
    size: Xyz,
    block_state_palette: Vec<BlockState>,
    #[serde(borrow)]
    block_states: LongArray<'a>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Document<'a> {
    version: i32,
    minecraft_data_version: i32,
    #[serde(borrow)]
    regions: BTreeMap<String, RawRegion<'a>>,
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    Ok(())
}

fn inflate(bytes: &[u8], cancel: &AtomicBool) -> Result<Vec<u8>> {
    ensure!(
        bytes.len() <= MAX_COMPRESSED_BYTES,
        "compressed schematic exceeds 32 MiB"
    );
    check_cancel(cancel)?;
    let mut stream = GzDecoder::new(bytes);
    let mut buf = [0u8; 32 * 1024];
    let mut out = Vec::new();
    loop {
        check_cancel(cancel)?;
        let n = stream.read(&mut buf).context("invalid gzip stream")?;
        if n == 0 {
            break;
        }
        ensure!(
            out.len() + n <= MAX_EXPANDED_BYTES,
            "expanded schematic exceeds 64 MiB"
        );
        out.extend_from_slice(&buf[..n]);
    }
    ensure!(stream.into_inner().is_empty(), "trailing gzip data");
    Ok(out)
}

fn decode_preview(bytes: &[u8]) -> Option<Preview> {
    let n = bytes.len() / 4;
    let side = n.isqrt();
    if side == 0 || side > 1024 || side * side != n {
        return None;
    }
    let mut rgba = Vec::with_capacity(bytes.len());
    // Java int[] stores 0xAARRGGBB in NBT big-endian order.
    for pixel in bytes.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[pixel[1], pixel[2], pixel[3], pixel[0]]);
    }
    Some(Preview {
        width: side as u32,
        height: side as u32,
        rgba,
    })
}

fn admitted(bytes: &[u8], cancel: &AtomicBool) -> Result<(Vec<u8>, Option<Preview>)> {
    let nbt = inflate(bytes, cancel)?;
    let preview = nbt::validate(&nbt, cancel)?.and_then(decode_preview);
    check_cancel(cancel)?;
    Ok((nbt, preview))
}

/// Extract the optional saved image without deserializing the voxel grid.
pub fn embedded(bytes: &[u8], cancel: &AtomicBool) -> Result<Option<Preview>> {
    Ok(admitted(bytes, cancel)?.1)
}

#[derive(Debug)]
pub enum Quick {
    Preview(Preview),
    Scene(Scene),
}

/// Obtain a saved image, or decode the scene for generated previews.
/// The fallback reuses the same admitted, inflated NBT.
pub fn parse_quick(bytes: &[u8], cancel: &AtomicBool) -> Result<Quick> {
    let (nbt, preview) = admitted(bytes, cancel)?;
    match preview {
        Some(image) => Ok(Quick::Preview(image)),
        None => decode_scene(&nbt, None, cancel).map(Quick::Scene),
    }
}

pub fn parse(bytes: &[u8], cancel: &AtomicBool) -> Result<Scene> {
    let (nbt, preview) = admitted(bytes, cancel)?;
    decode_scene(&nbt, preview, cancel)
}

fn decode_scene(nbt: &[u8], preview: Option<Preview>, cancel: &AtomicBool) -> Result<Scene> {
    let raw: Document =
        fastnbt::from_bytes_with_opts(nbt, fastnbt::DeOpts::new().max_seq_len(MAX_EXPANDED_BYTES))
            .context("invalid schematic fields")?;

    let air = BlockState {
        name: "minecraft:air".into(),
        properties: BTreeMap::new(),
    };
    let mut states = IndexSet::from([air]);
    let mut regions = Vec::with_capacity(raw.regions.len());
    let mut cells = 0;
    for (name, r) in raw.regions {
        check_cancel(cancel)?;
        let pos = [r.position.x, r.position.y, r.position.z];
        let signed = [r.size.x, r.size.y, r.size.z];
        let size = signed.map(i32::unsigned_abs);
        let mut min = pos;
        let mut volume = 1usize;
        for i in 0..3 {
            ensure!(size[i] > 0, "zero-sized region");
            let other = pos[i]
                .checked_add(signed[i] - signed[i].signum())
                .context("region coordinate overflow")?;
            ensure!(
                pos[i].unsigned_abs().max(other.unsigned_abs()) <= 32_000_000,
                "coordinate outside supported world bounds"
            );
            min[i] = pos[i].min(other);
            volume = volume
                .checked_mul(size[i] as usize)
                .context("region volume overflow")?;
        }
        ensure!(volume <= MAX_CELLS - cells, "scene exceeds voxel budget");
        cells += volume;
        let local_len = r.block_state_palette.len();
        ensure!(
            (1..=MAX_STATES).contains(&local_len),
            "invalid region palette length"
        );
        let mut local = Vec::with_capacity(local_len);
        for (i, mut state) in r.block_state_palette.into_iter().enumerate() {
            if i.is_multiple_of(1024) {
                check_cancel(cancel)?;
            }
            ensure!(!state.name.is_empty(), "empty block identifier");
            if !state.name.contains(':') {
                state.name.insert_str(0, "minecraft:");
            }
            let id = if matches!(
                state.name.as_str(),
                "minecraft:air" | "minecraft:cave_air" | "minecraft:void_air"
            ) {
                0
            } else {
                let (index, _) = states.insert_full(state);
                ensure!(index < MAX_STATES, "too many distinct block states");
                index as u32
            };
            local.push(id);
        }
        let width = (usize::BITS - (local_len - 1).leading_zeros()).max(2);
        let blocks = unpack(r.block_states, volume, width, &local, cancel)
            .with_context(|| format!("region {name}"))?;
        regions.push(Region {
            name,
            min,
            size,
            blocks,
        });
    }
    Ok(Scene {
        version: raw.version,
        data_version: raw.minecraft_data_version,
        palette: states.into_iter().collect(),
        regions,
        preview,
    })
}

fn unpack(
    words: LongArray<'_>,
    volume: usize,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
) -> Result<Vec<u32>> {
    // Validate the backing length before allocating from claimed dimensions.
    let expected = (volume * width as usize).div_ceil(64);
    ensure!(
        words.iter().count() == expected,
        "packed word count does not match dimensions and palette"
    );
    let mut words = words.iter();
    let mask = (1u128 << width) - 1;
    let mut bits = 0u128;
    let mut available = 0;
    let mut blocks = Vec::with_capacity(volume);
    for i in 0..volume {
        if i.is_multiple_of(8192) {
            check_cancel(cancel)?;
        }
        if available < width {
            let word = words.next().context("truncated block states")? as u64;
            bits |= (word as u128) << available;
            available += 64;
        }
        blocks.push(
            *local
                .get((bits & mask) as usize)
                .context("block palette index out of range")?,
        );
        bits >>= width;
        available -= width;
    }
    Ok(blocks)
}
