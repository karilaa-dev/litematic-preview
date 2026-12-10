//! Streaming gzip/NBT reader and on-the-fly downsampling unpacker for large
//! Litematica (`.litematic`) and Sponge (`.schem`) schematics.
use super::{
    check_cancel, choose_scale, decode_preview, normalize_block_name, BlockState, Blocks, Preview,
    Quick, Region, Scene, MAX_CELLS, MAX_COMPRESSED_BYTES, MAX_EXPANDED_BYTES, MAX_RAW_CELLS,
    MAX_REGIONS, MAX_STATES,
};
use anyhow::{bail, ensure, Context, Result};
use flate2::bufread::GzDecoder;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufReader, Read};
use std::sync::atomic::AtomicBool;

/// NBT strings are Java modified UTF-8: plain UTF-8 except that supplementary
/// characters (emoji in region names) are surrogate pairs and NUL is `C0 80`.
fn java_string(raw: Vec<u8>, what: &str) -> Result<String> {
    match String::from_utf8(raw) {
        Ok(s) => Ok(s),
        Err(e) => cesu8::from_java_cesu8(e.as_bytes())
            .map(|s| s.into_owned())
            .map_err(|_| anyhow::anyhow!("invalid {what} string")),
    }
}

const MAX_NODES: usize = 1_000_000;
const MAX_DEPTH: usize = 48;
const MAX_PALETTE_ENTRIES: usize = 131_072;
const MAX_PALETTE_BYTES: usize = 8 * 1024 * 1024;
const MAX_COORD: u32 = 32_000_000;
const MAX_PREVIEW_INTS: usize = 1024 * 1024;

pub(crate) struct DownsampleWriter<T> {
    raw_size: [usize; 3],
    raw_plane: usize,
    grid_size: [usize; 3],
    grid_plane: usize,
    shift: u32,
    mask: usize,
    grid: Vec<T>,
    slice_best: Vec<u32>,
    cur_cy: usize,
    cy_plane: usize,
    cz_row: usize,
    yz_score: u32,
    lx: usize,
    ly: usize,
    lz: usize,
    non_air: u64,
}

impl<T: Copy + Default> DownsampleWriter<T> {
    pub(crate) fn new(raw_size: [u32; 3], scale: u32) -> Self {
        debug_assert!(scale >= 2 && scale.is_power_of_two());
        let rs = raw_size.map(|n| n as usize);
        let gs = raw_size.map(|n| n.div_ceil(scale) as usize);
        let grid_plane = gs[0] * gs[2];
        Self {
            raw_size: rs,
            raw_plane: rs[0] * rs[2],
            grid_size: gs,
            grid_plane,
            shift: scale.trailing_zeros(),
            mask: scale as usize - 1,
            grid: vec![T::default(); gs[0] * gs[1] * gs[2]],
            slice_best: vec![0u32; grid_plane],
            cur_cy: 0,
            cy_plane: 0,
            cz_row: 0,
            yz_score: 1,
            lx: 0,
            ly: 0,
            lz: 0,
            non_air: 0,
        }
    }

    #[inline(always)]
    fn sync_yz(&mut self) {
        self.cz_row = (self.lz >> self.shift) * self.grid_size[0];
        self.yz_score = ((self.ly & self.mask) + (self.lz & self.mask) + 1) as u32;
        let next_cy = self.ly >> self.shift;
        if next_cy != self.cur_cy {
            self.cur_cy = next_cy;
            self.cy_plane = next_cy * self.grid_plane;
            self.slice_best.fill(0);
        }
    }

    #[inline(always)]
    pub(crate) fn push(&mut self, id: u32, cast: impl Fn(u32) -> T) {
        if id != 0 {
            self.non_air += 1;
            let sidx = self.cz_row + (self.lx >> self.shift);
            let score = self.yz_score + (self.lx & self.mask) as u32;
            if score > self.slice_best[sidx] {
                self.slice_best[sidx] = score;
                self.grid[self.cy_plane + sidx] = cast(id);
            }
        }
        self.lx += 1;
        if self.lx == self.raw_size[0] {
            self.lx = 0;
            self.lz += 1;
            if self.lz == self.raw_size[2] {
                self.lz = 0;
                self.ly += 1;
            }
            self.sync_yz();
        }
    }

    #[inline]
    pub(crate) fn skip_air(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        let new_x = self.lx + n;
        if new_x < self.raw_size[0] {
            self.lx = new_x;
            return;
        }
        let linear = self.ly * self.raw_plane + self.lz * self.raw_size[0] + new_x;
        let ny = linear / self.raw_plane;
        let rem = linear - ny * self.raw_plane;
        let nz = rem / self.raw_size[0];
        let nx = rem - nz * self.raw_size[0];
        self.ly = ny;
        self.lz = nz;
        self.lx = nx;
        self.sync_yz();
    }

    pub(crate) fn finish(self) -> (Vec<T>, [u32; 3], u64) {
        (self.grid, self.grid_size.map(|n| n as u32), self.non_air)
    }
}

#[allow(clippy::too_many_arguments)]
fn feed_word_chunk<T: Copy + Default>(
    chunk: &[[u8; 8]],
    writer: &mut DownsampleWriter<T>,
    bits: &mut u128,
    available: &mut u32,
    done: &mut usize,
    volume: usize,
    width: u32,
    mask: u128,
    local: &[u32],
    zero_is_air: bool,
    cast: &impl Fn(u32) -> T,
) -> Result<()> {
    let mut idx = 0usize;
    let len = chunk.len();
    while idx < len && *done < volume {
        if *available < width {
            if zero_is_air && *bits == 0 && chunk[idx] == [0; 8] {
                let start = idx;
                idx += 1;
                while idx < len && chunk[idx] == [0; 8] {
                    idx += 1;
                }
                let zero_bits = ((idx - start) as u64) * 64 + u64::from(*available);
                let skip = ((zero_bits / u64::from(width)) as usize).min(volume - *done);
                *available = (zero_bits - (skip as u64) * u64::from(width)) as u32;
                writer.skip_air(skip);
                *done += skip;
                continue;
            }
            let w = u64::from_be_bytes(chunk[idx]);
            idx += 1;
            *bits |= (w as u128) << *available;
            *available += 64;
        }
        while *available >= width && *done < volume {
            let lidx = (*bits & mask) as usize;
            let id = *local
                .get(lidx)
                .context("block palette index out of range")?;
            writer.push(id, cast);
            *bits >>= width;
            *available -= width;
            *done += 1;
        }
    }
    Ok(())
}

/// Unpack an in-memory slice of big-endian 64-bit words directly into a downsampled grid.
pub(crate) fn unpack_slice_downsampled(
    words: &[[u8; 8]],
    raw_size: [u32; 3],
    scale: u32,
    width: u32,
    local: &[u32],
    wide: bool,
    cancel: &AtomicBool,
) -> Result<(Blocks, [u32; 3], u64)> {
    if wide {
        let (v, size, count) =
            unpack_slice_downsampled_typed(words, raw_size, scale, width, local, cancel, |id| {
                id as u16
            })?;
        Ok((Blocks::U16(v), size, count))
    } else {
        let (v, size, count) =
            unpack_slice_downsampled_typed(words, raw_size, scale, width, local, cancel, |id| {
                id as u8
            })?;
        Ok((Blocks::U8(v), size, count))
    }
}

fn unpack_slice_downsampled_typed<T: Copy + Default>(
    words: &[[u8; 8]],
    raw_size: [u32; 3],
    scale: u32,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
    cast: impl Fn(u32) -> T,
) -> Result<(Vec<T>, [u32; 3], u64)> {
    let volume = raw_size[0] as usize * raw_size[1] as usize * raw_size[2] as usize;
    let mut writer = DownsampleWriter::<T>::new(raw_size, scale);
    let zero_is_air = local[0] == 0;
    let mask = (1u128 << width) - 1;
    let mut bits = 0u128;
    let mut available = 0u32;
    let mut done = 0usize;
    for chunk in words.chunks(4096) {
        check_cancel(cancel)?;
        feed_word_chunk(
            chunk,
            &mut writer,
            &mut bits,
            &mut available,
            &mut done,
            volume,
            width,
            mask,
            local,
            zero_is_air,
            &cast,
        )?;
        if done >= volume {
            break;
        }
    }
    ensure!(done == volume, "truncated block states");
    Ok(writer.finish())
}

fn unpack_stream_downsampled(
    s: &mut GzStream<'_, '_>,
    raw_size: [u32; 3],
    scale: u32,
    width: u32,
    local: &[u32],
    wide: bool,
    cancel: &AtomicBool,
) -> Result<(Blocks, [u32; 3], u64)> {
    if wide {
        let (v, size, count) =
            unpack_stream_downsampled_typed(s, raw_size, scale, width, local, cancel, |id| {
                id as u16
            })?;
        Ok((Blocks::U16(v), size, count))
    } else {
        let (v, size, count) =
            unpack_stream_downsampled_typed(s, raw_size, scale, width, local, cancel, |id| {
                id as u8
            })?;
        Ok((Blocks::U8(v), size, count))
    }
}

fn unpack_stream_downsampled_typed<T: Copy + Default>(
    s: &mut GzStream<'_, '_>,
    raw_size: [u32; 3],
    scale: u32,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
    cast: impl Fn(u32) -> T,
) -> Result<(Vec<T>, [u32; 3], u64)> {
    let volume = raw_size[0] as usize * raw_size[1] as usize * raw_size[2] as usize;
    let expected_words = (volume * width as usize).div_ceil(64);
    let mut writer = DownsampleWriter::<T>::new(raw_size, scale);
    let zero_is_air = local[0] == 0;
    let mask = (1u128 << width) - 1;
    let mut bits = 0u128;
    let mut available = 0u32;
    let mut done = 0usize;
    let mut remaining_words = expected_words;
    let mut buf = [0u8; 4096 * 8];

    while remaining_words > 0 {
        check_cancel(cancel)?;
        let take = remaining_words.min(4096);
        let byte_slice = &mut buf[..take * 8];
        s.read_exact_bytes(byte_slice)?;
        remaining_words -= take;
        if done < volume {
            feed_word_chunk(
                byte_slice.as_chunks::<8>().0,
                &mut writer,
                &mut bits,
                &mut available,
                &mut done,
                volume,
                width,
                mask,
                local,
                zero_is_air,
                &cast,
            )?;
        }
    }
    ensure!(done == volume, "truncated block states");
    Ok(writer.finish())
}

/// Unpack Litematica bit-packed 64-bit words from an iterator into a downsampled grid.
pub(crate) fn unpack_words_downsampled(
    next_word: impl FnMut() -> Result<u64>,
    raw_size: [u32; 3],
    scale: u32,
    width: u32,
    local: &[u32],
    wide: bool,
    cancel: &AtomicBool,
) -> Result<(Blocks, [u32; 3], u64)> {
    if wide {
        let (v, size, count) = unpack_words_downsampled_typed(
            next_word,
            raw_size,
            scale,
            width,
            local,
            cancel,
            |id| id as u16,
        )?;
        Ok((Blocks::U16(v), size, count))
    } else {
        let (v, size, count) = unpack_words_downsampled_typed(
            next_word,
            raw_size,
            scale,
            width,
            local,
            cancel,
            |id| id as u8,
        )?;
        Ok((Blocks::U8(v), size, count))
    }
}

fn unpack_words_downsampled_typed<T: Copy + Default>(
    mut next_word: impl FnMut() -> Result<u64>,
    raw_size: [u32; 3],
    scale: u32,
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
    cast: impl Fn(u32) -> T,
) -> Result<(Vec<T>, [u32; 3], u64)> {
    let volume = raw_size[0] as usize * raw_size[1] as usize * raw_size[2] as usize;
    let expected_words = (volume * width as usize).div_ceil(64);
    let mut writer = DownsampleWriter::<T>::new(raw_size, scale);
    let zero_is_air = local[0] == 0;
    let mask = (1u128 << width) - 1;
    let mut bits = 0u128;
    let mut available = 0u32;
    let mut words_read = 0usize;
    let mut done = 0usize;

    while done < volume {
        if words_read & 4095 == 0 {
            check_cancel(cancel)?;
        }
        if available < width {
            ensure!(words_read < expected_words, "truncated block states");
            let w = next_word()?;
            words_read += 1;
            if zero_is_air && bits == 0 && w == 0 {
                available += 64;
                let skip = ((available / width) as usize).min(volume - done);
                available -= skip as u32 * width;
                writer.skip_air(skip);
                done += skip;
                continue;
            }
            bits |= (w as u128) << available;
            available += 64;
        }
        while available >= width && done < volume {
            let idx = (bits & mask) as usize;
            let id = *local.get(idx).context("block palette index out of range")?;
            writer.push(id, &cast);
            bits >>= width;
            available -= width;
            done += 1;
        }
    }
    while words_read < expected_words {
        let _ = next_word()?;
        words_read += 1;
    }
    Ok(writer.finish())
}

fn unpack_words_full(
    mut next_word: impl FnMut() -> Result<u64>,
    volume: usize,
    width: u32,
    local: &[u32],
    wide: bool,
    cancel: &AtomicBool,
) -> Result<Blocks> {
    let expected_words = (volume * width as usize).div_ceil(64);
    if wide {
        let mut blocks = vec![0u16; volume];
        unpack_words_full_slice(
            &mut next_word,
            expected_words,
            &mut blocks,
            width,
            local,
            cancel,
            |id| id as u16,
        )?;
        Ok(Blocks::U16(blocks))
    } else {
        let mut blocks = vec![0u8; volume];
        unpack_words_full_slice(
            &mut next_word,
            expected_words,
            &mut blocks,
            width,
            local,
            cancel,
            |id| id as u8,
        )?;
        Ok(Blocks::U8(blocks))
    }
}

fn unpack_words_full_slice<T: Copy>(
    next_word: &mut impl FnMut() -> Result<u64>,
    expected_words: usize,
    blocks: &mut [T],
    width: u32,
    local: &[u32],
    cancel: &AtomicBool,
    cast: impl Fn(u32) -> T,
) -> Result<()> {
    let mask = (1u128 << width) - 1;
    let mut bits = 0u128;
    let mut available = 0u32;
    let mut words_read = 0usize;
    for (chunk_idx, dst_chunk) in blocks.chunks_mut(8192).enumerate() {
        if chunk_idx > 0 {
            check_cancel(cancel)?;
        }
        for slot in dst_chunk {
            if available < width {
                ensure!(words_read < expected_words, "truncated block states");
                let w = next_word()?;
                words_read += 1;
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
    while words_read < expected_words {
        let _ = next_word()?;
        words_read += 1;
    }
    Ok(())
}

/// Bounded streaming gzip reader that never buffers the entire uncompressed NBT.
struct GzStream<'a, 'c> {
    reader: BufReader<GzDecoder<&'a [u8]>>,
    offset: usize,
    cancel: &'c AtomicBool,
}

impl<'a, 'c> GzStream<'a, 'c> {
    fn new(bytes: &'a [u8], cancel: &'c AtomicBool) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_COMPRESSED_BYTES,
            "compressed schematic exceeds 32 MiB"
        );
        check_cancel(cancel)?;
        Ok(Self {
            reader: BufReader::with_capacity(64 * 1024, GzDecoder::new(bytes)),
            offset: 0,
            cancel,
        })
    }

    fn reserve(&self, len: usize) -> Result<usize> {
        let next = self
            .offset
            .checked_add(len)
            .filter(|&n| n <= MAX_EXPANDED_BYTES)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "expanded schematic exceeds {} MiB",
                    MAX_EXPANDED_BYTES / (1024 * 1024)
                )
            })?;
        Ok(next)
    }

    fn read_exact_bytes(&mut self, mut buf: &mut [u8]) -> Result<()> {
        let target = self.reserve(buf.len())?;
        while !buf.is_empty() {
            let n = self.reader.read(buf).context("invalid gzip stream")?;
            ensure!(n > 0, "truncated NBT");
            self.offset += n;
            buf = &mut buf[n..];
        }
        debug_assert_eq!(self.offset, target);
        Ok(())
    }

    fn skip(&mut self, mut len: usize) -> Result<()> {
        let _ = self.reserve(len)?;
        let mut scratch = [0u8; 64 * 1024];
        let mut chunks = 0usize;
        while len > 0 {
            if chunks & 3 == 0 {
                check_cancel(self.cancel)?;
            }
            chunks += 1;
            let step = len.min(scratch.len());
            let n = self
                .reader
                .read(&mut scratch[..step])
                .context("invalid gzip stream")?;
            ensure!(n > 0, "truncated NBT");
            self.offset += n;
            len -= n;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<()> {
        let mut extra = [0u8; 1];
        let n = self
            .reader
            .read(&mut extra)
            .context("invalid gzip stream")?;
        ensure!(n == 0, "trailing NBT data");
        ensure!(
            self.reader.into_inner().into_inner().is_empty(),
            "trailing gzip data"
        );
        Ok(())
    }

    fn byte(&mut self) -> Result<u8> {
        let mut b = [0u8; 1];
        self.read_exact_bytes(&mut b)?;
        Ok(b[0])
    }

    fn u16_be(&mut self) -> Result<u16> {
        let mut b = [0u8; 2];
        self.read_exact_bytes(&mut b)?;
        Ok(u16::from_be_bytes(b))
    }

    fn i32_be(&mut self) -> Result<i32> {
        let mut b = [0u8; 4];
        self.read_exact_bytes(&mut b)?;
        Ok(i32::from_be_bytes(b))
    }

    fn u64_be(&mut self) -> Result<u64> {
        let mut b = [0u8; 8];
        self.read_exact_bytes(&mut b)?;
        Ok(u64::from_be_bytes(b))
    }

    fn count(&mut self) -> Result<usize> {
        usize::try_from(self.i32_be()?).context("negative NBT length")
    }

    fn string_bytes(&mut self) -> Result<Vec<u8>> {
        let len = self.u16_be()? as usize;
        let mut buf = vec![0u8; len];
        self.read_exact_bytes(&mut buf)?;
        Ok(buf)
    }

    fn skip_string(&mut self) -> Result<()> {
        let len = self.u16_be()? as usize;
        self.skip(len)
    }
}

/// Detect Sponge vs Litematica by streaming only the root header / top-level tags.
fn is_sponge_stream(bytes: &[u8], cancel: &AtomicBool) -> Result<bool> {
    let mut s = GzStream::new(bytes, cancel)?;
    if s.byte()? != 10 {
        return Ok(false);
    }
    let root_name = s.string_bytes()?;
    if root_name == b"Schematic" {
        return Ok(true);
    }
    let mut nodes = 1usize;
    loop {
        let tag = s.byte()?;
        if tag == 0 {
            return Ok(false);
        }
        let key = s.string_bytes()?;
        if (tag == 10 && key == b"Schematic") || (tag == 7 && key == b"BlockData") {
            return Ok(true);
        }
        if tag == 10 && key == b"Regions" {
            return Ok(false);
        }
        skip_tag(&mut s, tag, 1, &mut nodes)?;
    }
}

fn skip_tag(s: &mut GzStream<'_, '_>, tag: u8, depth: usize, nodes: &mut usize) -> Result<()> {
    ensure!(depth <= MAX_DEPTH, "NBT nesting exceeds limit");
    *nodes += 1;
    ensure!(*nodes <= MAX_NODES, "NBT tag count exceeds limit");
    if (*nodes).is_multiple_of(1024) {
        check_cancel(s.cancel)?;
    }
    match tag {
        1..=6 => s.skip([1, 2, 4, 8, 4, 8][tag as usize - 1]),
        7 | 11 | 12 => {
            let stride = match tag {
                7 => 1,
                11 => 4,
                _ => 8,
            };
            let count = s.count()?;
            let bytes = count.checked_mul(stride).context("oversized NBT array")?;
            s.skip(bytes)
        }
        8 => s.skip_string(),
        9 => {
            let child = s.byte()?;
            let count = s.count()?;
            ensure!(
                child <= 12 && (child != 0 || count == 0),
                "invalid NBT list"
            );
            ensure!(count <= MAX_NODES - *nodes, "NBT list exceeds limit");
            for _ in 0..count {
                skip_tag(s, child, depth + 1, nodes)?;
            }
            Ok(())
        }
        10 => loop {
            let child = s.byte()?;
            if child == 0 {
                return Ok(());
            }
            s.skip_string()?;
            skip_tag(s, child, depth + 1, nodes)?;
        },
        _ => bail!("unknown NBT tag {tag}"),
    }
}

struct StreamRegionMeta {
    name: String,
    position: Option<[i32; 3]>,
    size: Option<[i32; 3]>,
    palette: Option<Vec<BlockState>>,
    words_offset: Option<usize>,
    words_count: Option<usize>,
}

struct LitematicHeader {
    version: i32,
    data_version: i32,
    preview: Option<Preview>,
    regions: Vec<StreamRegionMeta>,
}

fn read_xyz(s: &mut GzStream<'_, '_>, depth: usize, nodes: &mut usize) -> Result<[i32; 3]> {
    ensure!(depth <= MAX_DEPTH, "NBT nesting exceeds limit");
    let (mut x, mut y, mut z) = (None, None, None);
    loop {
        let child = s.byte()?;
        if child == 0 {
            break;
        }
        let key = s.string_bytes()?;
        *nodes += 1;
        ensure!(*nodes <= MAX_NODES, "NBT tag count exceeds limit");
        match (key.as_slice(), child) {
            (b"x", 3) => x = Some(s.i32_be()?),
            (b"y", 3) => y = Some(s.i32_be()?),
            (b"z", 3) => z = Some(s.i32_be()?),
            _ => {
                *nodes -= 1;
                skip_tag(s, child, depth + 1, nodes)?;
            }
        }
    }
    Ok([
        x.context("missing x coordinate")?,
        y.context("missing y coordinate")?,
        z.context("missing z coordinate")?,
    ])
}

fn read_palette_entry(
    s: &mut GzStream<'_, '_>,
    depth: usize,
    nodes: &mut usize,
    byte_limit: usize,
) -> Result<BlockState> {
    ensure!(depth <= MAX_DEPTH, "NBT nesting exceeds limit");
    // Retained strings are checked as they are read, so a single oversized entry
    // fails before it can allocate past the aggregate palette budget.
    let budget = |s: &GzStream<'_, '_>| -> Result<()> {
        ensure!(
            s.offset <= byte_limit,
            "aggregate palette data exceeds 8 MiB"
        );
        Ok(())
    };
    let mut name: Option<String> = None;
    let mut properties = BTreeMap::new();
    loop {
        let child = s.byte()?;
        if child == 0 {
            break;
        }
        let key = s.string_bytes()?;
        match (key.as_slice(), child) {
            (b"Name", 8) => {
                *nodes += 1;
                ensure!(*nodes <= MAX_NODES, "NBT tag count exceeds limit");
                let raw = s.string_bytes()?;
                budget(s)?;
                name = Some(java_string(raw, "block name")?);
            }
            (b"Properties", 10) => {
                *nodes += 1;
                ensure!(*nodes <= MAX_NODES, "NBT tag count exceeds limit");
                ensure!(depth < MAX_DEPTH, "NBT nesting exceeds limit");
                loop {
                    let ptag = s.byte()?;
                    if ptag == 0 {
                        break;
                    }
                    let pk = s.string_bytes()?;
                    if ptag == 8 {
                        *nodes += 1;
                        ensure!(*nodes <= MAX_NODES, "NBT tag count exceeds limit");
                        let pv = s.string_bytes()?;
                        budget(s)?;
                        let pk = java_string(pk, "property key")?;
                        let pv = java_string(pv, "property value")?;
                        properties.insert(pk, pv);
                    } else {
                        skip_tag(s, ptag, depth + 2, nodes)?;
                    }
                }
            }
            _ => skip_tag(s, child, depth + 1, nodes)?,
        }
    }
    let name = name.context("missing block state Name")?;
    Ok(BlockState { name, properties })
}

fn scan_litematic_header(bytes: &[u8], cancel: &AtomicBool) -> Result<LitematicHeader> {
    let mut s = GzStream::new(bytes, cancel)?;
    ensure!(s.byte()? == 10, "expected NBT root compound");
    s.skip_string()?;

    let mut nodes = 1usize;
    let mut version: Option<i32> = None;
    let mut data_version: Option<i32> = None;
    let mut has_regions = false;
    let mut preview: Option<Preview> = None;
    let mut regions: Vec<StreamRegionMeta> = Vec::new();
    let mut palette_entries = 0usize;
    let mut palette_bytes = 0usize;

    loop {
        let child = s.byte()?;
        if child == 0 {
            break;
        }
        let key = s.string_bytes()?;
        match key.as_slice() {
            b"Version" => {
                ensure!(child == 3, "expected integer version field");
                ensure!(version.is_none(), "duplicate Version field");
                let v = s.i32_be()?;
                ensure!((5..=7).contains(&v), "unsupported litematic version {v}");
                version = Some(v);
            }
            b"MinecraftDataVersion" => {
                ensure!(child == 3, "expected integer version field");
                ensure!(
                    data_version.is_none(),
                    "duplicate MinecraftDataVersion field"
                );
                let dv = s.i32_be()?;
                ensure!(
                    dv >= 1519,
                    "pre-flattening Minecraft block states are unsupported"
                );
                data_version = Some(dv);
            }
            b"Metadata" if child == 10 => {
                nodes += 1;
                ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                loop {
                    let mtag = s.byte()?;
                    if mtag == 0 {
                        break;
                    }
                    let mkey = s.string_bytes()?;
                    if mkey == b"PreviewImageData" && mtag == 11 {
                        nodes += 1;
                        ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                        let count = s.count()?;
                        let byte_len = count.checked_mul(4).context("oversized NBT array")?;
                        if count <= MAX_PREVIEW_INTS {
                            let mut buf = vec![0u8; byte_len];
                            s.read_exact_bytes(&mut buf)?;
                            preview = decode_preview(&buf);
                        } else {
                            s.skip(byte_len)?;
                        }
                    } else {
                        skip_tag(&mut s, mtag, 2, &mut nodes)?;
                    }
                }
            }
            b"Regions" => {
                ensure!(!has_regions, "duplicate Regions field");
                ensure!(child == 10, "expected region compound");
                has_regions = true;
                nodes += 1;
                ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                loop {
                    let rtag = s.byte()?;
                    if rtag == 0 {
                        break;
                    }
                    let rkey = s.string_bytes()?;
                    ensure!(regions.len() < MAX_REGIONS, "too many regions");
                    ensure!(rkey.len() <= 1024, "region name exceeds limit");
                    ensure!(rtag == 10, "expected region compound");
                    nodes += 1;
                    ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                    let name = java_string(rkey, "region name")?;
                    let mut meta = StreamRegionMeta {
                        name,
                        position: None,
                        size: None,
                        palette: None,
                        words_offset: None,
                        words_count: None,
                    };
                    loop {
                        let ftag = s.byte()?;
                        if ftag == 0 {
                            break;
                        }
                        let fkey = s.string_bytes()?;
                        match fkey.as_slice() {
                            b"Position" if ftag == 10 => {
                                nodes += 1;
                                ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                                meta.position = Some(read_xyz(&mut s, 3, &mut nodes)?);
                            }
                            b"Size" if ftag == 10 => {
                                nodes += 1;
                                ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                                meta.size = Some(read_xyz(&mut s, 3, &mut nodes)?);
                            }
                            b"BlockStatePalette" => {
                                ensure!(ftag == 9, "expected palette list");
                                nodes += 1;
                                ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                                let elem = s.byte()?;
                                let count = s.count()?;
                                ensure!(
                                    elem == 10 && (1..=MAX_STATES).contains(&count),
                                    "invalid block-state palette"
                                );
                                palette_entries += count;
                                ensure!(
                                    palette_entries <= MAX_PALETTE_ENTRIES,
                                    "aggregate palette entry limit exceeded"
                                );
                                let start_off = s.offset;
                                let byte_limit =
                                    start_off + MAX_PALETTE_BYTES.saturating_sub(palette_bytes);
                                let mut entries = Vec::with_capacity(count);
                                for i in 0..count {
                                    if i.is_multiple_of(1024) {
                                        check_cancel(cancel)?;
                                    }
                                    nodes += 1;
                                    ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                                    entries.push(read_palette_entry(
                                        &mut s, 4, &mut nodes, byte_limit,
                                    )?);
                                }
                                palette_bytes += s.offset - start_off;
                                ensure!(
                                    palette_bytes <= MAX_PALETTE_BYTES,
                                    "aggregate palette data exceeds 8 MiB"
                                );
                                meta.palette = Some(entries);
                            }
                            b"BlockStates" => {
                                ensure!(ftag == 12, "expected BlockStates long array");
                                nodes += 1;
                                ensure!(nodes <= MAX_NODES, "NBT tag count exceeds limit");
                                let count = s.count()?;
                                let byte_len =
                                    count.checked_mul(8).context("oversized NBT array")?;
                                meta.words_offset = Some(s.offset);
                                meta.words_count = Some(count);
                                s.skip(byte_len)?;
                            }
                            _ => skip_tag(&mut s, ftag, 3, &mut nodes)?,
                        }
                    }
                    regions.push(meta);
                }
            }
            _ => skip_tag(&mut s, child, 1, &mut nodes)?,
        }
    }

    s.finish()?;
    let (Some(version), Some(data_version)) = (version, data_version) else {
        bail!("missing required schematic header fields");
    };
    ensure!(has_regions, "missing required schematic header fields");
    Ok(LitematicHeader {
        version,
        data_version,
        preview,
        regions,
    })
}

fn decode_litematic_stream(
    bytes: &[u8],
    header: LitematicHeader,
    cancel: &AtomicBool,
) -> Result<Scene> {
    let air = BlockState {
        name: "minecraft:air".into(),
        properties: BTreeMap::new(),
    };
    let mut palette = vec![air.clone()];
    let mut state_ids = HashMap::from([(air, 0u32)]);

    // Order regions lexicographically by name to match BTreeMap override order.
    let mut sorted_metas: Vec<StreamRegionMeta> = header.regions;
    sorted_metas.sort_by(|a, b| a.name.cmp(&b.name));

    struct Prepared {
        order_idx: usize,
        name: String,
        min: [i32; 3],
        raw_size: [u32; 3],
        volume: usize,
        width: u32,
        local: Vec<u32>,
        words_offset: usize,
    }

    let mut prepared = Vec::with_capacity(sorted_metas.len());
    let mut total_raw = 0usize;
    let mut raw_sizes = Vec::with_capacity(sorted_metas.len());

    for (order_idx, r) in sorted_metas.into_iter().enumerate() {
        check_cancel(cancel)?;
        let pos = r.position.context("missing region Position")?;
        let signed = r.size.context("missing region Size")?;
        let raw_palette = r.palette.context("missing region BlockStatePalette")?;
        let words_offset = r.words_offset.context("missing region BlockStates")?;
        let words_count = r.words_count.context("missing region BlockStates")?;

        let raw_size = signed.map(i32::unsigned_abs);
        let mut min = pos;
        let mut volume = 1usize;
        for i in 0..3 {
            ensure!(raw_size[i] > 0, "zero-sized region");
            let other = pos[i]
                .checked_add(signed[i] - signed[i].signum())
                .context("region coordinate overflow")?;
            ensure!(
                pos[i].unsigned_abs().max(other.unsigned_abs()) <= MAX_COORD,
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

        let local_len = raw_palette.len();
        ensure!(
            (1..=MAX_STATES).contains(&local_len),
            "invalid region palette length"
        );
        let mut local = Vec::with_capacity(local_len);
        for (i, mut state) in raw_palette.into_iter().enumerate() {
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
        let expected = (volume * width as usize).div_ceil(64);
        ensure!(
            words_count == expected,
            "packed word count does not match dimensions and palette"
        );

        prepared.push(Prepared {
            order_idx,
            name: r.name,
            min,
            raw_size,
            volume,
            width,
            local,
            words_offset,
        });
    }

    let wide_scene = palette.len() > 256;
    let scale = choose_scale(&raw_sizes, wide_scene);

    // Stream Pass 2 in ascending uncompressed byte offset order.
    prepared.sort_by_key(|p| p.words_offset);
    let mut regions_out: Vec<Option<Region>> = (0..prepared.len()).map(|_| None).collect();

    if !prepared.is_empty() {
        let mut s = GzStream::new(bytes, cancel)?;
        for p in prepared {
            ensure!(p.words_offset >= s.offset, "overlapping region word stream");
            s.skip(p.words_offset - s.offset)?;
            let max_global = p.local.iter().copied().max().unwrap_or(0);
            let wide = max_global > u8::MAX as u32;
            let (blocks, size, raw_blocks) = if scale > 1 {
                let (b, sz, count) = unpack_stream_downsampled(
                    &mut s, p.raw_size, scale, p.width, &p.local, wide, cancel,
                )
                .with_context(|| format!("region {}", p.name))?;
                (b, sz, Some(count))
            } else {
                let b = unpack_words_full(|| s.u64_be(), p.volume, p.width, &p.local, wide, cancel)
                    .with_context(|| format!("region {}", p.name))?;
                (b, p.raw_size, None)
            };
            regions_out[p.order_idx] = Some(Region {
                name: p.name,
                min: p.min,
                size,
                raw_size: p.raw_size,
                scale,
                raw_blocks,
                blocks,
            });
        }
    }

    Ok(Scene {
        version: header.version,
        data_version: header.data_version,
        palette,
        regions: regions_out.into_iter().map(Option::unwrap).collect(),
        preview: header.preview,
    })
}

#[derive(Default)]
struct SpongeStreamFields {
    version: Option<i32>,
    data_version: Option<i32>,
    size: [Option<u16>; 3],
    offset: Option<[i32; 3]>,
    palette: Vec<(Vec<u8>, i32)>,
    data_offset: Option<usize>,
    data_len: Option<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum SpongeAt {
    Root,
    Body,
    Blocks,
    Palette,
}

fn parse_sponge_stream(bytes: &[u8], cancel: &AtomicBool) -> Result<Scene> {
    let mut s = GzStream::new(bytes, cancel)?;
    ensure!(s.byte()? == 10, "expected NBT root compound");
    s.skip_string()?;

    struct State {
        nodes: usize,
        palette_bytes: usize,
        root: SpongeStreamFields,
        body: SpongeStreamFields,
        nested: bool,
        palette_target: SpongeAt,
    }
    impl State {
        fn fields(&mut self, at: SpongeAt) -> &mut SpongeStreamFields {
            if at == SpongeAt::Root {
                &mut self.root
            } else {
                &mut self.body
            }
        }
    }

    fn visit_compound(
        s: &mut GzStream<'_, '_>,
        st: &mut State,
        here: SpongeAt,
        depth: usize,
    ) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "NBT nesting exceeds limit");
        st.nodes += 1;
        ensure!(st.nodes <= MAX_NODES, "NBT tag count exceeds limit");
        if st.nodes.is_multiple_of(1024) {
            check_cancel(s.cancel)?;
        }
        loop {
            let child = s.byte()?;
            if child == 0 {
                return Ok(());
            }
            let key = s.string_bytes()?;
            if here == SpongeAt::Palette {
                ensure!(child == 3, "expected integer palette index");
                let index = s.i32_be()?;
                st.nodes += 1;
                ensure!(st.nodes <= MAX_NODES, "NBT tag count exceeds limit");
                if st.nodes.is_multiple_of(1024) {
                    check_cancel(s.cancel)?;
                }
                st.palette_bytes = st
                    .palette_bytes
                    .checked_add(key.len())
                    .filter(|&n| n <= MAX_PALETTE_BYTES)
                    .context("aggregate palette data exceeds 8 MiB")?;
                let palette = &mut st.fields(st.palette_target).palette;
                ensure!(palette.len() < MAX_STATES, "palette too large");
                palette.push((key, index));
                continue;
            }
            let top = matches!(here, SpongeAt::Root | SpongeAt::Body);
            match (here, key.as_slice(), child) {
                (SpongeAt::Root, b"Schematic", 10) => {
                    ensure!(!st.nested, "duplicate Schematic field");
                    st.nested = true;
                    visit_compound(s, st, SpongeAt::Body, depth + 1)?;
                }
                (_, b"Version", 3) if top => {
                    st.fields(here).version = Some(s.i32_be()?);
                }
                (_, b"DataVersion", 3) if top => {
                    st.fields(here).data_version = Some(s.i32_be()?);
                }
                (_, b"Width" | b"Height" | b"Length", 2) if top => {
                    let v = s.u16_be()?;
                    let i = match key.as_slice() {
                        b"Width" => 0,
                        b"Height" => 1,
                        _ => 2,
                    };
                    st.fields(here).size[i] = Some(v);
                }
                (_, b"Offset", 11) if top => {
                    ensure!(s.count()? == 3, "invalid Offset");
                    let o = [s.i32_be()?, s.i32_be()?, s.i32_be()?];
                    st.fields(here).offset = Some(o);
                }
                (_, b"Palette", 10) if top || here == SpongeAt::Blocks => {
                    let target = if here == SpongeAt::Root {
                        SpongeAt::Root
                    } else {
                        SpongeAt::Body
                    };
                    ensure!(
                        st.fields(target).palette.is_empty(),
                        "duplicate block palette"
                    );
                    st.palette_target = target;
                    visit_compound(s, st, SpongeAt::Palette, depth + 1)?;
                }
                (_, b"BlockData", 7) if top => {
                    let n = s.count()?;
                    let f = st.fields(here);
                    f.data_offset = Some(s.offset);
                    f.data_len = Some(n);
                    s.skip(n)?;
                }
                (SpongeAt::Body, b"Blocks", 10) => {
                    visit_compound(s, st, SpongeAt::Blocks, depth + 1)?;
                }
                (SpongeAt::Blocks, b"Data", 7) => {
                    let n = s.count()?;
                    st.body.data_offset = Some(s.offset);
                    st.body.data_len = Some(n);
                    s.skip(n)?;
                }
                _ => skip_tag(s, child, depth + 1, &mut st.nodes)?,
            }
        }
    }

    let mut st = State {
        nodes: 0,
        palette_bytes: 0,
        root: SpongeStreamFields::default(),
        body: SpongeStreamFields::default(),
        nested: false,
        palette_target: SpongeAt::Root,
    };
    visit_compound(&mut s, &mut st, SpongeAt::Root, 0)?;
    s.finish()?;

    let f = if st.nested { st.body } else { st.root };
    let version = f.version.context("missing Sponge schematic Version")?;
    ensure!(
        (1..=3).contains(&version),
        "unsupported Sponge schematic version {version}"
    );
    let data_version = f.data_version.unwrap_or(1519);
    ensure!(
        data_version >= 1519,
        "pre-flattening Minecraft block states are unsupported"
    );
    let size = f.size.map(|v| v.map(u32::from));
    let [Some(w), Some(h), Some(l)] = size else {
        bail!("missing schematic dimensions");
    };
    ensure!(w > 0 && h > 0 && l > 0, "zero-sized schematic");
    let raw_size = [w, h, l];
    let min = f.offset.unwrap_or_default();
    for (i, &dim) in raw_size.iter().enumerate() {
        let other = min[i]
            .checked_add((dim - 1) as i32)
            .context("schematic coordinate overflow")?;
        ensure!(
            min[i].unsigned_abs().max(other.unsigned_abs()) <= MAX_COORD,
            "coordinate outside supported world bounds"
        );
    }
    let volume = (w as usize)
        .checked_mul(h as usize)
        .and_then(|v| v.checked_mul(l as usize))
        .context("region volume overflow")?;
    ensure!(volume <= MAX_RAW_CELLS, "scene exceeds voxel budget");
    ensure!(!f.palette.is_empty(), "missing block palette");
    let data_offset = f.data_offset.context("missing block data")?;
    let data_len = f.data_len.context("missing block data")?;

    let (palette, local) = super::sponge::build_palette(
        f.palette.iter().map(|(k, idx)| (k.as_slice(), *idx)),
        cancel,
    )?;
    let wide = palette.len() > 256;
    let scale = choose_scale(&[raw_size], wide);

    let mut s2 = GzStream::new(bytes, cancel)?;
    s2.skip(data_offset)?;
    let mut remaining = data_len;
    let mut read_byte = || -> Result<u8> {
        ensure!(remaining > 0, "truncated block data");
        remaining -= 1;
        s2.byte()
    };

    let (blocks, grid_size, raw_blocks) = if scale > 1 {
        if wide {
            let mut writer = DownsampleWriter::<u16>::new(raw_size, scale);
            decode_sponge_varints(&mut read_byte, volume, &local, cancel, |id| {
                writer.push(id, |x| x as u16)
            })?;
            let (v, gs, count) = writer.finish();
            (Blocks::U16(v), gs, Some(count))
        } else {
            let mut writer = DownsampleWriter::<u8>::new(raw_size, scale);
            decode_sponge_varints(&mut read_byte, volume, &local, cancel, |id| {
                writer.push(id, |x| x as u8)
            })?;
            let (v, gs, count) = writer.finish();
            (Blocks::U8(v), gs, Some(count))
        }
    } else {
        ensure!(volume <= MAX_CELLS, "scene exceeds voxel budget");
        if wide {
            let mut v = vec![0u16; volume];
            let mut idx = 0usize;
            decode_sponge_varints(&mut read_byte, volume, &local, cancel, |id| {
                v[idx] = id as u16;
                idx += 1;
            })?;
            (Blocks::U16(v), raw_size, None)
        } else {
            let mut v = vec![0u8; volume];
            let mut idx = 0usize;
            decode_sponge_varints(&mut read_byte, volume, &local, cancel, |id| {
                v[idx] = id as u8;
                idx += 1;
            })?;
            (Blocks::U8(v), raw_size, None)
        }
    };
    ensure!(remaining == 0, "trailing block data");

    Ok(Scene {
        version,
        data_version,
        palette,
        regions: vec![Region {
            name: "Schematic".into(),
            min,
            size: grid_size,
            raw_size,
            scale,
            raw_blocks,
            blocks,
        }],
        preview: None,
    })
}

pub(crate) fn decode_sponge_varints(
    read_byte: &mut impl FnMut() -> Result<u8>,
    volume: usize,
    local: &[u32],
    cancel: &AtomicBool,
    mut emit: impl FnMut(u32),
) -> Result<()> {
    for i in 0..volume {
        if i.is_multiple_of(65_536) {
            check_cancel(cancel)?;
        }
        let mut value = 0u32;
        let mut shift = 0;
        loop {
            let b = read_byte()?;
            ensure!(
                shift < 28 || (shift == 28 && (b & 0xF0) == 0),
                "oversized block data varint"
            );
            value |= u32::from(b & 0x7F) << shift;
            shift += 7;
            if b & 0x80 == 0 {
                break;
            }
        }
        let id = *local
            .get(value as usize)
            .filter(|&&id| id != u32::MAX)
            .context("block palette index out of range")?;
        emit(id);
    }
    Ok(())
}

pub(crate) fn embedded(bytes: &[u8], cancel: &AtomicBool) -> Result<Option<Preview>> {
    if is_sponge_stream(bytes, cancel)? {
        return Ok(None);
    }
    Ok(scan_litematic_header(bytes, cancel)?.preview)
}

pub(crate) fn parse_quick(bytes: &[u8], cancel: &AtomicBool) -> Result<Quick> {
    if is_sponge_stream(bytes, cancel)? {
        return parse_sponge_stream(bytes, cancel).map(Quick::Scene);
    }
    let header = scan_litematic_header(bytes, cancel)?;
    if let Some(p) = header.preview {
        return Ok(Quick::Preview(p));
    }
    decode_litematic_stream(bytes, header, cancel).map(Quick::Scene)
}

pub(crate) fn parse(bytes: &[u8], cancel: &AtomicBool) -> Result<Scene> {
    if is_sponge_stream(bytes, cancel)? {
        return parse_sponge_stream(bytes, cancel);
    }
    let header = scan_litematic_header(bytes, cancel)?;
    decode_litematic_stream(bytes, header, cancel)
}
