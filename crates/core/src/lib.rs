//! Bounded readers for the flattened block-state formats used by Litematica
//! v5–7 (`.litematic`) and Sponge schematics v1–3 (`.schem`).
mod nbt;
mod sponge;

use anyhow::{ensure, Context, Result};
use fastnbt::borrow::LongArray;
use flate2::bufread::GzDecoder;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocks {
    U8(Vec<u8>),
    U16(Vec<u16>),
}

impl Blocks {
    #[inline]
    pub fn len(&self) -> usize {
        match self {
            Self::U8(v) => v.len(),
            Self::U16(v) => v.len(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline]
    pub fn get(&self, index: usize) -> u32 {
        match self {
            Self::U8(v) => u32::from(v[index]),
            Self::U16(v) => u32::from(v[index]),
        }
    }

    pub fn size_bytes(&self) -> usize {
        match self {
            Self::U8(v) => v.capacity(),
            Self::U16(v) => v.capacity() * 2,
        }
    }
}

#[derive(Debug)]
pub struct Region {
    pub name: String,
    /// Minimum inclusive world coordinate, even for negative region sizes.
    pub min: [i32; 3],
    pub size: [u32; 3],
    /// Global palette indices. X varies first, then Z, then Y.
    pub blocks: Blocks,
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
        Some(
            self.blocks
                .get((y * self.size[2] as usize + z) * self.size[0] as usize + x),
        )
    }
}

#[derive(Clone, Debug)]
pub struct Preview {
    pub width: u32,
    pub height: u32,
    /// Top to bottom, straight-alpha RGBA.
    pub rgba: Vec<u8>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SceneStats {
    pub blocks: u64,
    pub size: [u32; 3],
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

    /// Non-air block count (respecting region overrides) and enclosing X × Y × Z dimensions.
    pub fn stats(&self) -> SceneStats {
        let Some((min, max)) = self.bounds() else {
            return SceneStats::default();
        };
        let size = std::array::from_fn(|i| (i64::from(max[i]) - i64::from(min[i]) + 1) as u32);
        let mut blocks = 0u64;
        for (i, r) in self.regions.iter().enumerate() {
            let later: Vec<&Region> = self.regions[i + 1..]
                .iter()
                .filter(|b| {
                    (0..3).all(|k| {
                        i64::from(r.min[k]) < i64::from(b.min[k]) + i64::from(b.size[k])
                            && i64::from(b.min[k]) < i64::from(r.min[k]) + i64::from(r.size[k])
                    })
                })
                .collect();
            if later.is_empty() {
                blocks += match &r.blocks {
                    Blocks::U8(v) => v.iter().filter(|&&b| b != 0).count() as u64,
                    Blocks::U16(v) => v.iter().filter(|&&b| b != 0).count() as u64,
                };
                continue;
            }
            let [sx, sy, sz] = r.size.map(|n| n as usize);
            for y in 0..sy {
                let wy = r.min[1] + y as i32;
                let yb = y * sz * sx;
                for z in 0..sz {
                    let wz = r.min[2] + z as i32;
                    let zb = yb + z * sx;
                    for x in 0..sx {
                        if r.blocks.get(zb + x) == 0 {
                            continue;
                        }
                        let wx = r.min[0] + x as i32;
                        let covered = later.iter().any(|b| {
                            wx >= b.min[0]
                                && i64::from(wx) < i64::from(b.min[0]) + i64::from(b.size[0])
                                && wy >= b.min[1]
                                && i64::from(wy) < i64::from(b.min[1]) + i64::from(b.size[1])
                                && wz >= b.min[2]
                                && i64::from(wz) < i64::from(b.min[2]) + i64::from(b.size[2])
                        });
                        if !covered {
                            blocks += 1;
                        }
                    }
                }
            }
        }
        SceneStats { blocks, size }
    }

    /// Approximate resident heap size for the scene-cache budget.
    pub fn size_bytes(&self) -> usize {
        self.regions.capacity() * size_of::<Region>()
            + self.palette.capacity() * size_of::<BlockState>()
            + self.preview.as_ref().map_or(0, |p| p.rgba.capacity())
            + self
                .regions
                .iter()
                .map(|r| r.name.capacity() + r.blocks.size_bytes())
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
    let hint = if bytes.len() >= 18 {
        let isize_le = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()) as usize;
        isize_le
            .min(bytes.len().saturating_mul(64))
            .min(MAX_EXPANDED_BYTES)
    } else {
        0
    };
    let mut stream = GzDecoder::new(bytes);
    let cap = if hint > 0 {
        (hint + 1).min(MAX_EXPANDED_BYTES + 1)
    } else {
        32 * 1024
    };
    let mut out = Vec::with_capacity(cap);
    let mut len = 0usize;
    loop {
        check_cancel(cancel)?;
        let target = if len < hint {
            (hint - len).min(64 * 1024)
        } else {
            let step = if len == hint && hint > 0 {
                1
            } else {
                64 * 1024
            };
            (MAX_EXPANDED_BYTES + 1 - len).min(step)
        };
        let end = len + target;
        if out.len() < end {
            out.resize(end, 0);
        }
        let n = stream
            .read(&mut out[len..end])
            .context("invalid gzip stream")?;
        if n == 0 {
            out.truncate(len);
            break;
        }
        len += n;
        ensure!(
            len <= MAX_EXPANDED_BYTES,
            "expanded schematic exceeds 64 MiB"
        );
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

/// Extract the optional saved image without deserializing the voxel grid.
pub fn embedded(bytes: &[u8], cancel: &AtomicBool) -> Result<Option<Preview>> {
    let nbt = inflate(bytes, cancel)?;
    if sponge::is_sponge(&nbt, cancel) {
        return Ok(None);
    }
    let validated = nbt::validate(&nbt, cancel)?;
    check_cancel(cancel)?;
    Ok(validated.preview.and_then(decode_preview))
}

#[derive(Debug)]
pub enum Quick {
    Preview(Preview),
    Scene(Scene),
}

/// Obtain a saved image, or decode the scene for generated previews.
/// The fallback reuses the same admitted, inflated NBT.
pub fn parse_quick(bytes: &[u8], cancel: &AtomicBool) -> Result<Quick> {
    let nbt = inflate(bytes, cancel)?;
    if sponge::is_sponge(&nbt, cancel) {
        return sponge::parse(&nbt, cancel).map(Quick::Scene);
    }
    let validated = nbt::validate(&nbt, cancel)?;
    check_cancel(cancel)?;
    match validated.preview.and_then(decode_preview) {
        Some(image) => Ok(Quick::Preview(image)),
        None => decode_scene(&nbt, None, &validated.region_words, cancel).map(Quick::Scene),
    }
}

pub fn parse(bytes: &[u8], cancel: &AtomicBool) -> Result<Scene> {
    let nbt = inflate(bytes, cancel)?;
    if sponge::is_sponge(&nbt, cancel) {
        return sponge::parse(&nbt, cancel);
    }
    let validated = nbt::validate(&nbt, cancel)?;
    check_cancel(cancel)?;
    let preview = validated.preview.and_then(decode_preview);
    decode_scene(&nbt, preview, &validated.region_words, cancel)
}

fn decode_scene(
    nbt: &[u8],
    preview: Option<Preview>,
    region_words: &BTreeMap<&[u8], &[u8]>,
    cancel: &AtomicBool,
) -> Result<Scene> {
    let raw: Document =
        fastnbt::from_bytes_with_opts(nbt, fastnbt::DeOpts::new().max_seq_len(MAX_EXPANDED_BYTES))
            .context("invalid schematic fields")?;

    let air = BlockState {
        name: "minecraft:air".into(),
        properties: BTreeMap::new(),
    };
    let mut palette = vec![air.clone()];
    let mut state_ids = HashMap::from([(air, 0u32)]);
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
            } else if let Some(&id) = state_ids.get(&state) {
                id
            } else {
                let index = palette.len();
                ensure!(index < MAX_STATES, "too many distinct block states");
                let id = index as u32;
                state_ids.insert(state.clone(), id);
                palette.push(state);
                id
            };
            local.push(id);
        }
        let width = (usize::BITS - (local_len - 1).leading_zeros()).max(2);
        let blocks = match region_words.get(name.as_bytes()) {
            Some(&raw_words) => unpack_bytes(raw_words, volume, width, &local, cancel),
            None => unpack(r.block_states, volume, width, &local, cancel),
        }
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
        palette,
        regions,
        preview,
    })
}

fn unpack_bytes(
    raw_words: &[u8],
    volume: usize,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
) -> Result<Blocks> {
    let expected = (volume * width as usize).div_ceil(64);
    let words = raw_words.as_chunks::<8>().0;
    ensure!(
        raw_words.len().is_multiple_of(8) && words.len() == expected,
        "packed word count does not match dimensions and palette"
    );
    let max_global = local.iter().copied().max().unwrap_or(0);
    if max_global <= u8::MAX as u32 {
        unpack_bytes_u8(words, volume, width, local, cancel).map(Blocks::U8)
    } else {
        unpack_stream(
            words.iter().map(|w| u64::from_be_bytes(*w)),
            volume,
            width,
            local,
            cancel,
            |id| id as u16,
        )
        .map(Blocks::U16)
    }
}

fn unpack_bytes_u8(
    words: &[[u8; 8]],
    volume: usize,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut blocks = vec![0u8; volume];
    let zero_is_air = local[0] == 0;
    match width {
        2 => {
            let mut lut = [0u8; 4];
            for (i, &id) in local.iter().enumerate() {
                lut[i] = id as u8;
            }
            let local_len = local.len();
            let full_words = volume / 32;
            let mut bad = false;
            for (chunk_idx, (w_chunk, dst_chunk)) in words[..full_words]
                .chunks(256)
                .zip(blocks[..full_words * 32].chunks_mut(256 * 32))
                .enumerate()
            {
                if chunk_idx > 0 {
                    check_cancel(cancel)?;
                }
                for (raw_w, out) in w_chunk.iter().zip(dst_chunk.as_chunks_mut::<32>().0) {
                    let mut v = u64::from_be_bytes(*raw_w);
                    if zero_is_air && v == 0 {
                        continue;
                    }
                    for slot in out {
                        let idx = (v & 3) as usize;
                        bad |= idx >= local_len;
                        *slot = lut[idx];
                        v >>= 2;
                    }
                }
            }
            if let Some(raw_w) = words.get(full_words) {
                let mut v = u64::from_be_bytes(*raw_w);
                for slot in &mut blocks[full_words * 32..] {
                    let idx = (v & 3) as usize;
                    bad |= idx >= local_len;
                    *slot = lut[idx];
                    v >>= 2;
                }
            }
            ensure!(!bad, "block palette index out of range");
        }
        4 => {
            let local_len = local.len();
            let identity = local.iter().enumerate().all(|(i, &id)| id == i as u32);
            let bias = (16 - local_len) as u64 * 0x0101_0101_0101_0101;
            let mut invalid = 0u64;
            let full_words = volume / 16;
            if identity {
                for (chunk_idx, (w_chunk, dst_chunk)) in words[..full_words]
                    .chunks(1024)
                    .zip(blocks[..full_words * 16].chunks_mut(1024 * 16))
                    .enumerate()
                {
                    if chunk_idx > 0 {
                        check_cancel(cancel)?;
                    }
                    for (raw_w, out) in w_chunk.iter().zip(dst_chunk.as_chunks_mut::<16>().0) {
                        let v = u64::from_be_bytes(*raw_w);
                        if v == 0 {
                            continue;
                        }
                        let even = v & 0x0F0F_0F0F_0F0F_0F0F;
                        let odd = (v >> 4) & 0x0F0F_0F0F_0F0F_0F0F;
                        invalid |= ((even + bias) | (odd + bias)) & 0x1010_1010_1010_1010;
                        let e = even.to_le_bytes();
                        let o = odd.to_le_bytes();
                        *out = [
                            e[0], o[0], e[1], o[1], e[2], o[2], e[3], o[3], e[4], o[4], e[5], o[5],
                            e[6], o[6], e[7], o[7],
                        ];
                    }
                }
            } else {
                let mut lut = [0u8; 16];
                for (i, &id) in local.iter().enumerate() {
                    lut[i] = id as u8;
                }
                for (chunk_idx, (w_chunk, dst_chunk)) in words[..full_words]
                    .chunks(1024)
                    .zip(blocks[..full_words * 16].chunks_mut(1024 * 16))
                    .enumerate()
                {
                    if chunk_idx > 0 {
                        check_cancel(cancel)?;
                    }
                    for (raw_w, out) in w_chunk.iter().zip(dst_chunk.as_chunks_mut::<16>().0) {
                        let v = u64::from_be_bytes(*raw_w);
                        if zero_is_air && v == 0 {
                            continue;
                        }
                        let even = v & 0x0F0F_0F0F_0F0F_0F0F;
                        let odd = (v >> 4) & 0x0F0F_0F0F_0F0F_0F0F;
                        invalid |= ((even + bias) | (odd + bias)) & 0x1010_1010_1010_1010;
                        let e = even.to_le_bytes();
                        let o = odd.to_le_bytes();
                        *out = [
                            lut[e[0] as usize],
                            lut[o[0] as usize],
                            lut[e[1] as usize],
                            lut[o[1] as usize],
                            lut[e[2] as usize],
                            lut[o[2] as usize],
                            lut[e[3] as usize],
                            lut[o[3] as usize],
                            lut[e[4] as usize],
                            lut[o[4] as usize],
                            lut[e[5] as usize],
                            lut[o[5] as usize],
                            lut[e[6] as usize],
                            lut[o[6] as usize],
                            lut[e[7] as usize],
                            lut[o[7] as usize],
                        ];
                    }
                }
            }
            if let Some(raw_w) = words.get(full_words) {
                let mut v = u64::from_be_bytes(*raw_w);
                for slot in &mut blocks[full_words * 16..] {
                    let idx = (v & 0xF) as usize;
                    ensure!(idx < local_len, "block palette index out of range");
                    *slot = local[idx] as u8;
                    v >>= 4;
                }
            }
            ensure!(invalid == 0, "block palette index out of range");
        }
        8 => {
            let mut lut = [0u8; 256];
            for (i, &id) in local.iter().enumerate() {
                lut[i] = id as u8;
            }
            let local_len = local.len();
            let mut bad = false;
            let full_words = volume / 8;
            for (chunk_idx, (w_chunk, dst_chunk)) in words[..full_words]
                .chunks(1024)
                .zip(blocks[..full_words * 8].chunks_mut(1024 * 8))
                .enumerate()
            {
                if chunk_idx > 0 {
                    check_cancel(cancel)?;
                }
                for (raw_w, out) in w_chunk.iter().zip(dst_chunk.as_chunks_mut::<8>().0) {
                    if zero_is_air && *raw_w == [0; 8] {
                        continue;
                    }
                    for (j, slot) in out.iter_mut().enumerate() {
                        let idx = raw_w[7 - j] as usize;
                        bad |= idx >= local_len;
                        *slot = lut[idx];
                    }
                }
            }
            if let Some(raw_w) = words.get(full_words) {
                for (j, slot) in blocks[full_words * 8..].iter_mut().enumerate() {
                    let idx = raw_w[7 - j] as usize;
                    bad |= idx >= local_len;
                    *slot = lut[idx];
                }
            }
            ensure!(!bad, "block palette index out of range");
        }
        _ => {
            return unpack_stream(
                words.iter().map(|w| u64::from_be_bytes(*w)),
                volume,
                width,
                local,
                cancel,
                |id| id as u8,
            );
        }
    }
    Ok(blocks)
}

fn unpack_stream<T: Copy + Default>(
    mut words: impl Iterator<Item = u64>,
    volume: usize,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
    cast: impl Fn(u32) -> T,
) -> Result<Vec<T>> {
    let mut blocks = vec![T::default(); volume];
    let mask = (1u128 << width) - 1;
    let mut bits = 0u128;
    let mut available = 0u32;
    for (chunk_idx, dst_chunk) in blocks.chunks_mut(8192).enumerate() {
        if chunk_idx > 0 {
            check_cancel(cancel)?;
        }
        for slot in dst_chunk {
            if available < width {
                let w = words.next().context("truncated block states")?;
                bits |= (w as u128) << available;
                available += 64;
            }
            let id = *local
                .get((bits & mask) as usize)
                .context("block palette index out of range")?;
            *slot = cast(id);
            bits >>= width;
            available -= width;
        }
    }
    Ok(blocks)
}

fn unpack(
    words: LongArray<'_>,
    volume: usize,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
) -> Result<Blocks> {
    // Validate the backing length before allocating from claimed dimensions.
    let expected = (volume * width as usize).div_ceil(64);
    ensure!(
        words.iter().count() == expected,
        "packed word count does not match dimensions and palette"
    );
    let max_global = local.iter().copied().max().unwrap_or(0);
    let iter = words.iter().map(|w| w as u64);
    if max_global <= u8::MAX as u32 {
        unpack_stream(iter, volume, width, local, cancel, |id| id as u8).map(Blocks::U8)
    } else {
        unpack_stream(iter, volume, width, local, cancel, |id| id as u16).map(Blocks::U16)
    }
}
