//! Bounded readers for the flattened block-state formats used by Litematica
//! v5–7 (`.litematic`) and Sponge schematics v1–3 (`.schem`).
mod nbt;
mod sponge;
mod stream;

use anyhow::{ensure, Context, Result};
use fastnbt::borrow::LongArray;
use flate2::bufread::GzDecoder;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_COMPRESSED_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_EXPANDED_BYTES: usize = 512 * 1024 * 1024;
const FAST_INFLATE_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CELLS: usize = 16 * 1024 * 1024;
pub(crate) const MAX_RAW_CELLS: usize = 1_000_000_000;
const DOWNSAMPLED_BYTES_BUDGET: usize = 16 * 1024 * 1024;
pub(crate) const MAX_REGIONS: usize = 1024;
pub(crate) const MAX_STATES: usize = 65_536;

pub(crate) fn normalize_block_name(name: &mut String) {
    if !name.contains(':') {
        name.insert_str(0, "minecraft:");
    }
}

pub(crate) fn choose_scale(raw_sizes: &[[u32; 3]], wide_palette: bool) -> u32 {
    let total_raw: u128 = raw_sizes
        .iter()
        .map(|&[x, y, z]| u128::from(x) * u128::from(y) * u128::from(z))
        .sum();
    if total_raw <= MAX_CELLS as u128 {
        return 1;
    }
    let elem_bytes = if wide_palette { 2u128 } else { 1u128 };
    let max_cells = (DOWNSAMPLED_BYTES_BUDGET as u128) / elem_bytes;
    let mut scale = 2u32;
    loop {
        let cells: u128 = raw_sizes
            .iter()
            .map(|&[x, y, z]| {
                u128::from(x.div_ceil(scale))
                    * u128::from(y.div_ceil(scale))
                    * u128::from(z.div_ceil(scale))
            })
            .sum();
        if cells <= max_cells || scale >= 1 << 20 {
            return scale;
        }
        scale <<= 1;
    }
}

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
    /// Dimensions of the stored `blocks` grid (equals `raw_size` when `scale == 1`).
    pub size: [u32; 3],
    /// Full-resolution world dimensions of this region.
    pub raw_size: [u32; 3],
    /// Power-of-two voxel stride per stored cell (`1` = full resolution).
    pub scale: u32,
    /// Exact full-resolution non-air block count when `scale > 1` (`None` when `scale == 1`).
    pub raw_blocks: Option<u64>,
    /// Global palette indices. X varies first, then Z, then Y.
    pub blocks: Blocks,
}

impl Region {
    pub fn block_at(&self, xyz: [i32; 3]) -> Option<u32> {
        let scale = self.scale.max(1);
        let mut local = [0; 3];
        for i in 0..3 {
            let d = u32::try_from(i64::from(xyz[i]) - i64::from(self.min[i])).ok()?;
            if d >= self.raw_size[i] {
                return None;
            }
            local[i] = (d / scale).min(self.size[i] - 1) as usize;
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
                max[i] = max[i].max(r.min[i] + (r.raw_size[i] - 1) as i32);
            }
        }
        Some((min, max))
    }

    /// Non-air block count (respecting region overrides) and enclosing X × Y × Z dimensions.
    pub fn stats(&self) -> SceneStats {
        self.stats_cancellable(&AtomicBool::new(false))
            .expect("stats without cancellation cannot fail")
    }

    /// [`Scene::stats`] that stops with an error once `cancel` is set.
    pub fn stats_cancellable(&self, cancel: &AtomicBool) -> Result<SceneStats> {
        let Some((min, max)) = self.bounds() else {
            return Ok(SceneStats::default());
        };
        let size = std::array::from_fn(|i| (i64::from(max[i]) - i64::from(min[i]) + 1) as u32);
        let world_box = |r: &Region| -> [[i64; 2]; 3] {
            std::array::from_fn(|k| {
                let lo = i64::from(r.min[k]);
                [lo, lo + i64::from(r.raw_size[k])]
            })
        };
        let mut blocks = 0u64;
        for (i, r) in self.regions.iter().enumerate() {
            check_cancel(cancel)?;
            let own = world_box(r);
            let later: Vec<[[i64; 2]; 3]> = self.regions[i + 1..]
                .iter()
                .map(world_box)
                .filter(|b| overlaps(&own, b))
                .collect();
            if later.is_empty() {
                if let Some(raw_count) = r.raw_blocks {
                    blocks += raw_count;
                } else {
                    blocks += match &r.blocks {
                        Blocks::U8(v) => v.iter().filter(|&&b| b != 0).count() as u64,
                        Blocks::U16(v) => v.iter().filter(|&&b| b != 0).count() as u64,
                    };
                }
                continue;
            }
            let [sx, sy, sz] = r.size.map(|n| n as usize);
            let scale = i64::from(r.scale.max(1));
            // Occupied volume of non-air cells, and the part no later region replaces.
            let mut total = 0u64;
            let mut uncovered = 0u64;
            let mut nearby = Vec::new();
            for y in 0..sy {
                check_cancel(cancel)?;
                let wy = own[1][0] + y as i64 * scale;
                let yb = y * sz * sx;
                for z in 0..sz {
                    let wz = own[2][0] + z as i64 * scale;
                    let zb = yb + z * sx;
                    for x in 0..sx {
                        if r.blocks.get(zb + x) == 0 {
                            continue;
                        }
                        let wx = own[0][0] + x as i64 * scale;
                        if scale == 1 {
                            total += 1;
                            let covered = later.iter().any(|b| {
                                (b[0][0]..b[0][1]).contains(&wx)
                                    && (b[1][0]..b[1][1]).contains(&wy)
                                    && (b[2][0]..b[2][1]).contains(&wz)
                            });
                            uncovered += u64::from(!covered);
                            continue;
                        }
                        // A coarse cell stands for every voxel of its box,
                        // clipped at the region's trailing edge.
                        let cell = [wx, wy, wz].map(|lo| [lo, lo + scale]);
                        let cell: [[i64; 2]; 3] =
                            std::array::from_fn(|k| [cell[k][0], cell[k][1].min(own[k][1])]);
                        total += volume(&cell);
                        nearby.clear();
                        nearby.extend(later.iter().filter(|b| overlaps(&cell, b)).map(|b| {
                            std::array::from_fn(|k| {
                                [b[k][0].max(cell[k][0]), b[k][1].min(cell[k][1])]
                            })
                        }));
                        uncovered += uncovered_volume(&cell, &nearby, cancel)?;
                    }
                }
            }
            if let Some(raw_count) = r.raw_blocks {
                if total > 0 {
                    blocks +=
                        (u128::from(raw_count) * u128::from(uncovered) / u128::from(total)) as u64;
                }
            } else {
                blocks += uncovered;
            }
        }
        Ok(SceneStats { blocks, size })
    }

    /// A copy that keeps only the cells whose minimum world corner lies inside
    /// the inclusive box `min..=max`; every other cell becomes air. Regions keep
    /// their placement, so meshes of the copy line up with the original.
    pub fn clipped(&self, min: [i32; 3], max: [i32; 3], cancel: &AtomicBool) -> Result<Scene> {
        let mut regions = Vec::with_capacity(self.regions.len());
        for r in &self.regions {
            check_cancel(cancel)?;
            let scale = i64::from(r.scale.max(1));
            // Stored cell indices whose world origin falls inside the box, per axis.
            let keep: [std::ops::Range<usize>; 3] = std::array::from_fn(|i| {
                let lo = (i64::from(min[i]) - i64::from(r.min[i]) + scale - 1).div_euclid(scale);
                let hi = (i64::from(max[i]) - i64::from(r.min[i])).div_euclid(scale) + 1;
                let n = i64::from(r.size[i]);
                lo.clamp(0, n) as usize..hi.clamp(0, n) as usize
            });
            let blocks = match &r.blocks {
                Blocks::U8(src) => Blocks::U8(keep_box(src, r.size, &keep, cancel)?),
                Blocks::U16(src) => Blocks::U16(keep_box(src, r.size, &keep, cancel)?),
            };
            regions.push(Region {
                name: r.name.clone(),
                min: r.min,
                size: r.size,
                raw_size: r.raw_size,
                scale: r.scale,
                raw_blocks: None,
                blocks,
            });
        }
        Ok(Scene {
            version: self.version,
            data_version: self.data_version,
            palette: self.palette.clone(),
            regions,
            preview: None,
        })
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

type WorldBox = [[i64; 2]; 3];

fn overlaps(a: &WorldBox, b: &WorldBox) -> bool {
    (0..3).all(|k| a[k][0] < b[k][1] && b[k][0] < a[k][1])
}

fn volume(b: &WorldBox) -> u64 {
    b.iter().map(|[lo, hi]| (hi - lo).max(0) as u64).product()
}

/// Volume of `cell` outside the union of `covers`, which lie inside `cell`.
fn uncovered_volume(cell: &WorldBox, covers: &[WorldBox], cancel: &AtomicBool) -> Result<u64> {
    if covers.is_empty() {
        return Ok(volume(cell));
    }
    if covers.len() == 1 {
        return Ok(volume(cell).saturating_sub(volume(&covers[0])));
    }
    if covers.iter().any(|c| c == cell) {
        return Ok(0);
    }
    // Split the cell along every cover face and test each piece once.
    let cuts: [Vec<i64>; 3] = std::array::from_fn(|k| {
        let mut v: Vec<i64> = covers.iter().flat_map(|c| c[k]).chain(cell[k]).collect();
        v.sort_unstable();
        v.dedup();
        v
    });
    let mut free = 0u64;
    for xs in cuts[0].windows(2) {
        check_cancel(cancel)?;
        for ys in cuts[1].windows(2) {
            for zs in cuts[2].windows(2) {
                let piece = [[xs[0], xs[1]], [ys[0], ys[1]], [zs[0], zs[1]]];
                let covered = covers
                    .iter()
                    .any(|c| (0..3).all(|k| c[k][0] <= piece[k][0] && piece[k][1] <= c[k][1]));
                if !covered {
                    free += volume(&piece);
                }
            }
        }
    }
    Ok(free)
}

/// Copy the cells of an X-then-Z-then-Y grid inside `keep`; the rest are air.
fn keep_box<T: Copy + Default>(
    src: &[T],
    size: [u32; 3],
    keep: &[std::ops::Range<usize>; 3],
    cancel: &AtomicBool,
) -> Result<Vec<T>> {
    let mut dst = vec![T::default(); src.len()];
    if keep.iter().any(|k| k.is_empty()) {
        return Ok(dst);
    }
    let [sx, _, sz] = size.map(|n| n as usize);
    for y in keep[1].clone() {
        check_cancel(cancel)?;
        for z in keep[2].clone() {
            let row = (y * sz + z) * sx;
            let span = row + keep[0].start..row + keep[0].end;
            dst[span.clone()].copy_from_slice(&src[span]);
        }
    }
    Ok(dst)
}

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "operation cancelled");
    Ok(())
}

enum Inflated {
    InMemory(Vec<u8>),
    Stream,
}

fn inflate_fast(bytes: &[u8], cancel: &AtomicBool) -> Result<Inflated> {
    ensure!(
        bytes.len() <= MAX_COMPRESSED_BYTES,
        "compressed schematic exceeds 32 MiB"
    );
    check_cancel(cancel)?;
    let hint = if bytes.len() >= 18 {
        let isize_le = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into().unwrap()) as usize;
        if isize_le > FAST_INFLATE_BYTES {
            return Ok(Inflated::Stream);
        }
        isize_le.min(bytes.len().saturating_mul(64))
    } else {
        0
    };
    let mut stream = GzDecoder::new(bytes);
    let cap = if hint > 0 {
        (hint + 1).min(FAST_INFLATE_BYTES + 1)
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
            (FAST_INFLATE_BYTES + 1 - len).min(step)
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
        if len > FAST_INFLATE_BYTES {
            return Ok(Inflated::Stream);
        }
    }
    ensure!(stream.into_inner().is_empty(), "trailing gzip data");
    Ok(Inflated::InMemory(out))
}

pub(crate) fn decode_preview(bytes: &[u8]) -> Option<Preview> {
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
    match inflate_fast(bytes, cancel)? {
        Inflated::Stream => stream::embedded(bytes, cancel),
        Inflated::InMemory(nbt) => {
            if sponge::is_sponge(&nbt, cancel) {
                return Ok(None);
            }
            let validated = nbt::validate(&nbt, cancel)?;
            check_cancel(cancel)?;
            Ok(validated.preview.and_then(decode_preview))
        }
    }
}

#[derive(Debug)]
pub enum Quick {
    Preview(Preview),
    Scene(Scene),
}

/// Obtain a saved image, or decode the scene for generated previews.
/// The fallback reuses the same admitted, inflated NBT.
pub fn parse_quick(bytes: &[u8], cancel: &AtomicBool) -> Result<Quick> {
    match inflate_fast(bytes, cancel)? {
        Inflated::Stream => stream::parse_quick(bytes, cancel),
        Inflated::InMemory(nbt) => {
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
    }
}

pub fn parse(bytes: &[u8], cancel: &AtomicBool) -> Result<Scene> {
    match inflate_fast(bytes, cancel)? {
        Inflated::Stream => stream::parse(bytes, cancel),
        Inflated::InMemory(nbt) => {
            if sponge::is_sponge(&nbt, cancel) {
                return sponge::parse(&nbt, cancel);
            }
            let validated = nbt::validate(&nbt, cancel)?;
            check_cancel(cancel)?;
            let preview = validated.preview.and_then(decode_preview);
            decode_scene(&nbt, preview, &validated.region_words, cancel)
        }
    }
}

fn decode_scene(
    nbt: &[u8],
    preview: Option<Preview>,
    region_words: &BTreeMap<&[u8], &[u8]>,
    cancel: &AtomicBool,
) -> Result<Scene> {
    let raw: Document =
        fastnbt::from_bytes_with_opts(nbt, fastnbt::DeOpts::new().max_seq_len(FAST_INFLATE_BYTES))
            .context("invalid schematic fields")?;

    let air = BlockState {
        name: "minecraft:air".into(),
        properties: BTreeMap::new(),
    };
    let mut palette = vec![air.clone()];
    let mut state_ids = HashMap::from([(air, 0u32)]);

    struct Prepared<'a> {
        name: String,
        min: [i32; 3],
        raw_size: [u32; 3],
        volume: usize,
        width: u32,
        local: Vec<u32>,
        block_states: LongArray<'a>,
    }

    let mut prepared = Vec::with_capacity(raw.regions.len());
    let mut raw_sizes = Vec::with_capacity(raw.regions.len());
    let mut total_raw = 0usize;

    for (name, r) in raw.regions {
        check_cancel(cancel)?;
        let pos = [r.position.x, r.position.y, r.position.z];
        let signed = [r.size.x, r.size.y, r.size.z];
        let raw_size = signed.map(i32::unsigned_abs);
        let mut min = pos;
        let mut volume = 1usize;
        for i in 0..3 {
            ensure!(raw_size[i] > 0, "zero-sized region");
            let other = pos[i]
                .checked_add(signed[i] - signed[i].signum())
                .context("region coordinate overflow")?;
            ensure!(
                pos[i].unsigned_abs().max(other.unsigned_abs()) <= 32_000_000,
                "coordinate outside supported world bounds"
            );
            min[i] = pos[i].min(other);
            volume = volume
                .checked_mul(raw_size[i] as usize)
                .context("region volume overflow")?;
        }
        ensure!(
            volume <= MAX_RAW_CELLS - total_raw,
            "scene exceeds voxel budget"
        );
        total_raw += volume;
        raw_sizes.push(raw_size);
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
            normalize_block_name(&mut state.name);
            let id = if matches!(
                state.name.as_str(),
                "minecraft:air"
                    | "minecraft:cave_air"
                    | "minecraft:void_air"
                    | "minecraft:structure_void"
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
        prepared.push(Prepared {
            name,
            min,
            raw_size,
            volume,
            width,
            local,
            block_states: r.block_states,
        });
    }

    let scale = choose_scale(&raw_sizes, palette.len() > 256);
    let mut regions = Vec::with_capacity(prepared.len());

    for p in prepared {
        let (blocks, size, raw_blocks) = if scale > 1 {
            let max_global = p.local.iter().copied().max().unwrap_or(0);
            let wide = max_global > u8::MAX as u32;
            let expected = (p.volume * p.width as usize).div_ceil(64);
            let (blocks, grid_size, count) = match region_words.get(p.name.as_bytes()) {
                Some(&raw_words) => {
                    let words = raw_words.as_chunks::<8>().0;
                    ensure!(
                        raw_words.len().is_multiple_of(8) && words.len() == expected,
                        "packed word count does not match dimensions and palette"
                    );
                    stream::unpack_slice_downsampled(
                        words, p.raw_size, scale, p.width, &p.local, wide, cancel,
                    )
                }
                None => {
                    ensure!(
                        p.block_states.iter().count() == expected,
                        "packed word count does not match dimensions and palette"
                    );
                    let mut iter = p.block_states.iter().map(|w| w as u64);
                    stream::unpack_words_downsampled(
                        || iter.next().context("truncated block states"),
                        p.raw_size,
                        scale,
                        p.width,
                        &p.local,
                        wide,
                        cancel,
                    )
                }
            }
            .with_context(|| format!("region {}", p.name))?;
            (blocks, grid_size, Some(count))
        } else {
            let blocks = match region_words.get(p.name.as_bytes()) {
                Some(&raw_words) => unpack_bytes(raw_words, p.volume, p.width, &p.local, cancel),
                None => unpack(p.block_states, p.volume, p.width, &p.local, cancel),
            }
            .with_context(|| format!("region {}", p.name))?;
            (blocks, p.raw_size, None)
        };
        regions.push(Region {
            name: p.name,
            min: p.min,
            size,
            raw_size: p.raw_size,
            scale,
            raw_blocks,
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
