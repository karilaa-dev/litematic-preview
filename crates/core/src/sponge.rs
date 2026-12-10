//! Bounded reader for Sponge schematics (`.schem`, versions 1–3), as written
//! by WorldEdit, FastAsyncWorldEdit and Amulet.
use super::{
    check_cancel, choose_scale, stream, BlockState, Blocks, Region, Scene, MAX_CELLS,
    MAX_RAW_CELLS, MAX_STATES,
};
use anyhow::{bail, ensure, Context, Result};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::AtomicBool;

const MAX_NODES: usize = 1_000_000;
const MAX_DEPTH: usize = 48;
const MAX_PALETTE_BYTES: usize = 8 * 1024 * 1024;
const MAX_COORD: u32 = 32_000_000;

#[derive(Default)]
struct Fields<'a> {
    version: Option<i32>,
    data_version: Option<i32>,
    size: [Option<u16>; 3],
    offset: Option<[i32; 3]>,
    /// Palette key → palette index.
    palette: Vec<(&'a [u8], i32)>,
    data: Option<&'a [u8]>,
}

#[derive(Clone, Copy, PartialEq)]
enum At {
    /// The outer root compound, which holds the fields directly in v1/v2.
    Root,
    /// The v3 `Schematic` compound.
    Body,
    /// The v3 `Blocks` container.
    Blocks,
    Palette,
    Other,
}

struct Cursor<'a, 'c> {
    rest: &'a [u8],
    nodes: usize,
    palette_bytes: usize,
    cancel: &'c AtomicBool,
    root: Fields<'a>,
    body: Fields<'a>,
    nested: bool,
    palette_target: At,
}

impl<'a> Cursor<'a, '_> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let (head, tail) = self.rest.split_at_checked(len).context("truncated NBT")?;
        self.rest = tail;
        Ok(head)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn string(&mut self) -> Result<&'a [u8]> {
        let len = u16::from_be_bytes(self.take(2)?.try_into()?) as usize;
        self.take(len)
    }
    fn int(&mut self) -> Result<i32> {
        Ok(i32::from_be_bytes(self.take(4)?.try_into()?))
    }
    fn count(&mut self) -> Result<usize> {
        usize::try_from(self.int()?).context("negative NBT length")
    }
    fn fields(&mut self, at: At) -> &mut Fields<'a> {
        if at == At::Root {
            &mut self.root
        } else {
            &mut self.body
        }
    }

    fn value(&mut self, tag: u8, depth: usize, here: At) -> Result<()> {
        ensure!(depth <= MAX_DEPTH, "NBT nesting exceeds limit");
        self.nodes += 1;
        ensure!(self.nodes <= MAX_NODES, "NBT tag count exceeds limit");
        if self.nodes.is_multiple_of(1024) {
            check_cancel(self.cancel)?;
        }
        match tag {
            1..=6 => {
                self.take([1, 2, 4, 8, 4, 8][tag as usize - 1])?;
            }
            7 | 11 | 12 => {
                let stride = [1, 4, 8][[7, 11, 12].iter().position(|&t| t == tag).unwrap()];
                let n = self.count()?;
                self.take(n.checked_mul(stride).context("oversized NBT array")?)?;
            }
            8 => {
                self.string()?;
            }
            9 => {
                let child = self.byte()?;
                let count = self.count()?;
                ensure!(
                    child <= 12 && (child != 0 || count == 0),
                    "invalid NBT list"
                );
                ensure!(count <= MAX_NODES - self.nodes, "NBT list exceeds limit");
                for _ in 0..count {
                    self.value(child, depth + 1, At::Other)?;
                }
            }
            10 => loop {
                let child = self.byte()?;
                if child == 0 {
                    break;
                }
                let key = self.string()?;
                self.field(here, child, key, depth)?;
            },
            _ => bail!("unknown NBT tag {tag}"),
        }
        Ok(())
    }

    fn field(&mut self, here: At, tag: u8, key: &'a [u8], depth: usize) -> Result<()> {
        if here == At::Palette {
            ensure!(tag == 3, "expected integer palette index");
            let index = self.int()?;
            self.nodes += 1;
            ensure!(self.nodes <= MAX_NODES, "NBT tag count exceeds limit");
            if self.nodes.is_multiple_of(1024) {
                check_cancel(self.cancel)?;
            }
            self.palette_bytes = self
                .palette_bytes
                .checked_add(key.len())
                .filter(|&n| n <= MAX_PALETTE_BYTES)
                .context("aggregate palette data exceeds 8 MiB")?;
            let palette = &mut self.fields(self.palette_target).palette;
            ensure!(palette.len() < MAX_STATES, "palette too large");
            palette.push((key, index));
            return Ok(());
        }
        let top = matches!(here, At::Root | At::Body);
        match (here, key, tag) {
            (At::Root, b"Schematic", 10) => {
                ensure!(!self.nested, "duplicate Schematic field");
                self.nested = true;
                self.value(10, depth + 1, At::Body)
            }
            (_, b"Version", 3) if top => {
                let v = self.int()?;
                self.fields(here).version = Some(v);
                Ok(())
            }
            (_, b"DataVersion", 3) if top => {
                let v = self.int()?;
                self.fields(here).data_version = Some(v);
                Ok(())
            }
            (_, b"Width" | b"Height" | b"Length", 2) if top => {
                let v = u16::from_be_bytes(self.take(2)?.try_into()?);
                let i = match key {
                    b"Width" => 0,
                    b"Height" => 1,
                    _ => 2,
                };
                self.fields(here).size[i] = Some(v);
                Ok(())
            }
            (_, b"Offset", 11) if top => {
                ensure!(self.count()? == 3, "invalid Offset");
                let o = [self.int()?, self.int()?, self.int()?];
                self.fields(here).offset = Some(o);
                Ok(())
            }
            (_, b"Palette", 10) if top || here == At::Blocks => {
                let target = if here == At::Root { At::Root } else { At::Body };
                ensure!(
                    self.fields(target).palette.is_empty(),
                    "duplicate block palette"
                );
                self.palette_target = target;
                self.value(10, depth + 1, At::Palette)
            }
            (_, b"BlockData", 7) if top => {
                let n = self.count()?;
                let d = self.take(n)?;
                self.fields(here).data = Some(d);
                Ok(())
            }
            (At::Body, b"Blocks", 10) => self.value(10, depth + 1, At::Blocks),
            (At::Blocks, b"Data", 7) => {
                let n = self.count()?;
                let d = self.take(n)?;
                self.body.data = Some(d);
                Ok(())
            }
            _ => self.value(tag, depth + 1, At::Other),
        }
    }
}

/// True when the root compound is a Sponge schematic rather than a Litematica
/// document: WorldEdit names v2's root "Schematic", v3 nests a "Schematic"
/// compound, and v1/v2 store "BlockData" at the top level. A top-level
/// "Regions" compound marks a Litematica document, as in `stream::is_sponge_stream`.
pub(super) fn is_sponge(nbt: &[u8], cancel: &AtomicBool) -> bool {
    let mut c = cursor(nbt, cancel);
    (|| -> Result<bool> {
        ensure!(c.byte()? == 10);
        if c.string()? == b"Schematic" {
            return Ok(true);
        }
        loop {
            let tag = c.byte()?;
            if tag == 0 {
                return Ok(false);
            }
            let key = c.string()?;
            if (tag == 10 && key == b"Schematic") || (tag == 7 && key == b"BlockData") {
                return Ok(true);
            }
            // Litematica documents never need their (large) regions skipped here.
            if tag == 10 && key == b"Regions" {
                return Ok(false);
            }
            c.value(tag, 1, At::Other)?;
        }
    })()
    .unwrap_or(false)
}

fn cursor<'a, 'c>(nbt: &'a [u8], cancel: &'c AtomicBool) -> Cursor<'a, 'c> {
    Cursor {
        rest: nbt,
        nodes: 0,
        palette_bytes: 0,
        cancel,
        root: Fields::default(),
        body: Fields::default(),
        nested: false,
        palette_target: At::Root,
    }
}

/// Parse `"minecraft:oak_stairs[facing=east,half=bottom]"`.
fn block_state(key: &[u8]) -> Result<BlockState> {
    let key = std::str::from_utf8(key).context("palette key is not UTF-8")?;
    let (name, props) = match key.split_once('[') {
        Some((n, p)) => (
            n,
            p.strip_suffix(']')
                .context("unterminated block properties")?,
        ),
        None => (key, ""),
    };
    ensure!(!name.is_empty(), "empty block identifier");
    let mut name = name.to_ascii_lowercase();
    if !name.contains(':') {
        name.insert_str(0, "minecraft:");
    }
    let mut properties = BTreeMap::new();
    for pair in props.split(',').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').context("invalid block property")?;
        let (k, v) = (k.trim(), v.trim());
        ensure!(!k.is_empty() && !v.is_empty(), "invalid block property");
        properties.insert(k.to_owned(), v.to_owned());
    }
    Ok(BlockState { name, properties })
}

pub(crate) fn build_palette<'a>(
    entries: impl Iterator<Item = (&'a [u8], i32)>,
    cancel: &AtomicBool,
) -> Result<(Vec<BlockState>, Vec<u32>)> {
    let entries: Vec<(&[u8], i32)> = entries.collect();
    let air = BlockState {
        name: "minecraft:air".into(),
        properties: BTreeMap::new(),
    };
    let mut palette = vec![air.clone()];
    let mut ids = HashMap::from([(air, 0u32)]);
    let max_index = entries.iter().map(|p| p.1).max().unwrap_or(0);
    ensure!(
        (0..MAX_STATES as i32 * 4).contains(&max_index) && entries.iter().all(|p| p.1 >= 0),
        "invalid palette index"
    );
    let mut local = vec![u32::MAX; max_index as usize + 1];
    for (i, &(key, index)) in entries.iter().enumerate() {
        if i.is_multiple_of(1024) {
            check_cancel(cancel)?;
        }
        let state = block_state(key)?;
        let id = if matches!(
            state.name.as_str(),
            "minecraft:air"
                | "minecraft:cave_air"
                | "minecraft:void_air"
                | "minecraft:structure_void"
        ) {
            0
        } else if let Some(&id) = ids.get(&state) {
            id
        } else {
            let next = palette.len();
            ensure!(next < MAX_STATES, "too many distinct block states");
            let id = next as u32;
            ids.insert(state.clone(), id);
            palette.push(state);
            id
        };
        let slot = &mut local[index as usize];
        ensure!(*slot == u32::MAX, "duplicate palette index");
        *slot = id;
    }
    Ok((palette, local))
}

pub(super) fn parse(nbt: &[u8], cancel: &AtomicBool) -> Result<Scene> {
    let mut c = cursor(nbt, cancel);
    ensure!(c.byte()? == 10, "expected NBT root compound");
    c.string()?;
    c.value(10, 0, At::Root)?;
    ensure!(c.rest.is_empty(), "trailing NBT data");
    let f = if c.nested { c.body } else { c.root };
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
    let size = f.size.map(|s| s.map(u32::from));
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
    let data = f.data.context("missing block data")?;

    let (palette, local) = build_palette(f.palette.iter().copied(), cancel)?;

    // Unsigned LEB128 indices; X varies first, then Z, then Y, matching Region.
    let wide = palette.len() > 256;
    let scale = choose_scale(&[raw_size], wide);
    let mut pos = 0usize;
    let mut read_byte = || -> Result<u8> {
        let b = *data.get(pos).context("truncated block data")?;
        pos += 1;
        Ok(b)
    };
    let (blocks, grid_size, raw_blocks) = if scale > 1 {
        if wide {
            let mut writer = stream::DownsampleWriter::<u16>::new(raw_size, scale);
            stream::decode_sponge_varints(&mut read_byte, volume, &local, cancel, |id| {
                writer.push(id, |x| x as u16)
            })?;
            let (v, gs, count) = writer.finish();
            (Blocks::U16(v), gs, Some(count))
        } else {
            let mut writer = stream::DownsampleWriter::<u8>::new(raw_size, scale);
            stream::decode_sponge_varints(&mut read_byte, volume, &local, cancel, |id| {
                writer.push(id, |x| x as u8)
            })?;
            let (v, gs, count) = writer.finish();
            (Blocks::U8(v), gs, Some(count))
        }
    } else {
        ensure!(volume <= MAX_CELLS, "scene exceeds voxel budget");
        let mut blocks = if wide {
            Blocks::U16(vec![0; volume])
        } else {
            Blocks::U8(vec![0; volume])
        };
        let mut i = 0usize;
        stream::decode_sponge_varints(&mut read_byte, volume, &local, cancel, |id| {
            match &mut blocks {
                Blocks::U8(v) => v[i] = id as u8,
                Blocks::U16(v) => v[i] = id as u16,
            }
            i += 1;
        })?;
        (blocks, raw_size, None)
    };
    ensure!(pos == data.len(), "trailing block data");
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
