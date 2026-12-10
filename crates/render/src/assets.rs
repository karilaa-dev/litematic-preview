//! A prepared pack contains only model/state JSON and a compact, fixed-tile RGBA atlas.
//! No archive paths are extracted into the filesystem.
use anyhow::{bail, ensure, Context, Result};
use flate2::read::DeflateDecoder;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, HashMap},
    fs::File,
    io::Read,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
};

#[cfg(feature = "prepare-assets")]
use {
    flate2::{write::DeflateEncoder, Compression},
    std::{
        collections::BTreeSet,
        fs::{self, OpenOptions},
        io::{Cursor, ErrorKind, Write},
        path::PathBuf,
        sync::atomic::{AtomicU64, Ordering},
    },
    zip::ZipArchive,
};

pub(crate) const TILE: usize = 16;
pub(crate) const WIDTH: usize = 1024;
const PER_ROW: usize = WIDTH / TILE;
const MAX_TILES: usize = 4096;
const MAGIC_V1: &[u8; 8] = b"LITEMAT1";
const MAGIC_V2: &[u8; 8] = b"LITEMAT2";
const MAX_INDEX: usize = 32 << 20;
const MAX_PACK: usize = MAX_INDEX + MAX_TILES * TILE * TILE * 4 + 44;
type JsonFiles = BTreeMap<String, String>;

#[derive(Default, Deserialize)]
pub(crate) struct Index {
    pub states: JsonFiles,
    pub models: JsonFiles,
    pub tiles: BTreeMap<String, u16>,
}

pub(crate) struct ModelCache {
    entries: HashMap<litematic_core::BlockState, (Arc<crate::model::Model>, u64)>,
    tick: u64,
}

impl ModelCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            tick: 0,
        }
    }

    pub fn get(&mut self, key: &litematic_core::BlockState) -> Option<Arc<crate::model::Model>> {
        let entry = self.entries.get_mut(key)?;
        self.tick += 1;
        entry.1 = self.tick;
        Some(entry.0.clone())
    }

    pub fn put(&mut self, key: litematic_core::BlockState, val: Arc<crate::model::Model>) {
        if !self.entries.contains_key(&key) && self.entries.len() >= 512 {
            if let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, t))| *t)
                .map(|(k, _)| k.clone())
            {
                self.entries.remove(&oldest);
            }
        }
        self.tick += 1;
        self.entries.insert(key, (val, self.tick));
    }
}

type Models = Mutex<ModelCache>;
type RawModels = Mutex<HashMap<String, Option<Arc<crate::model::RawModel>>>>;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Alpha {
    Solid = 0,
    Cutout = 1,
    Blend = 2,
}

fn read_u16_le(b: &[u8], off: &mut usize) -> Result<u16> {
    let end = off.checked_add(2).context("truncated pack")?;
    let s = b.get(*off..end).context("truncated pack")?;
    *off = end;
    Ok(u16::from_le_bytes(s.try_into().unwrap()))
}

fn read_u32_le(b: &[u8], off: &mut usize) -> Result<u32> {
    let end = off.checked_add(4).context("truncated pack")?;
    let s = b.get(*off..end).context("truncated pack")?;
    *off = end;
    Ok(u32::from_le_bytes(s.try_into().unwrap()))
}

fn inflate_exact(compressed: &[u8], expected: usize) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(expected);
    DeflateDecoder::new(compressed)
        .take(expected as u64 + 1)
        .read_to_end(&mut out)
        .context("corrupt compressed asset section")?;
    ensure!(out.len() == expected, "unexpected inflated asset size");
    Ok(out)
}

struct ChunkEntry {
    first_key: Box<[u8]>,
    raw_len: usize,
    z_off: usize,
    z_len: usize,
    decoded: OnceLock<Box<[u8]>>,
}

struct ChunkedMap {
    chunks: Vec<ChunkEntry>,
}

impl ChunkedMap {
    fn parse(pack: &[u8], off: &mut usize) -> Result<Self> {
        let count = usize::from(read_u16_le(pack, off)?);
        let mut headers = Vec::with_capacity(count);
        let mut total_raw = 0usize;
        for _ in 0..count {
            let klen = usize::from(read_u16_le(pack, off)?);
            let kend = off.checked_add(klen).context("truncated chunk header")?;
            let first_key = pack.get(*off..kend).context("truncated chunk key")?.into();
            *off = kend;
            let raw_len = read_u32_le(pack, off)? as usize;
            let z_len = read_u32_le(pack, off)? as usize;
            total_raw = total_raw.saturating_add(raw_len);
            ensure!(
                raw_len <= 4 << 20 && total_raw <= MAX_INDEX,
                "asset chunk exceeds limit"
            );
            headers.push((first_key, raw_len, z_len));
        }
        let mut chunks = Vec::with_capacity(count);
        for (first_key, raw_len, z_len) in headers {
            let z_off = *off;
            let z_end = z_off
                .checked_add(z_len)
                .context("truncated chunk payload")?;
            ensure!(z_end <= pack.len(), "truncated chunk payload");
            *off = z_end;
            chunks.push(ChunkEntry {
                first_key,
                raw_len,
                z_off,
                z_len,
                decoded: OnceLock::new(),
            });
        }
        Ok(Self { chunks })
    }

    fn get(&self, pack: &[u8], key: &[u8]) -> Option<&str> {
        if self.chunks.is_empty() {
            return None;
        }
        let idx = match self
            .chunks
            .binary_search_by(|c| c.first_key.as_ref().cmp(key))
        {
            Ok(i) => i,
            Err(0) => return None,
            Err(i) => i - 1,
        };
        let chunk = &self.chunks[idx];
        let buf = chunk.decoded.get_or_init(|| {
            inflate_exact(&pack[chunk.z_off..chunk.z_off + chunk.z_len], chunk.raw_len)
                .unwrap_or_default()
                .into_boxed_slice()
        });
        let mut pos = 0usize;
        while pos + 6 <= buf.len() {
            let klen = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
            let vlen = u32::from_le_bytes(buf[pos + 2..pos + 6].try_into().unwrap()) as usize;
            pos += 6;
            if pos + klen + vlen > buf.len() {
                return None;
            }
            let k = &buf[pos..pos + klen];
            let v = &buf[pos + klen..pos + klen + vlen];
            pos += klen + vlen;
            match k.cmp(key) {
                std::cmp::Ordering::Equal => return std::str::from_utf8(v).ok(),
                std::cmp::Ordering::Greater => return None,
                std::cmp::Ordering::Less => {}
            }
        }
        None
    }
}

struct TileTable {
    buf: Vec<u8>,
    entries: Vec<(u32, u16, u16)>,
}

impl TileTable {
    fn get(&self, key: &[u8]) -> Option<u16> {
        self.entries
            .binary_search_by(|&(off, len, _)| {
                let s = off as usize;
                self.buf[s..s + usize::from(len)].cmp(key)
            })
            .ok()
            .map(|i| self.entries[i].2)
    }
}

enum PackStore {
    V2 {
        pack: Cow<'static, [u8]>,
        states: ChunkedMap,
        models: ChunkedMap,
        tiles: TileTable,
    },
    Dynamic(Index),
}

struct PagedPixels {
    pixels: Vec<u8>,
    present: Vec<bool>,
    all_decoded: bool,
}

enum Atlas {
    Flat(Cow<'static, [u8]>),
    Paged {
        pack: Cow<'static, [u8]>,
        tile_count: usize,
        band_tiles: usize,
        height: usize,
        bands: Vec<(usize, usize)>,
        decoded: Mutex<PagedPixels>,
    },
}

impl Atlas {
    fn height(&self) -> usize {
        match self {
            Self::Flat(px) => px.len() / (4 * WIDTH),
            Self::Paged { height, .. } => *height,
        }
    }

    fn decode_band(
        pack: &[u8],
        tile_count: usize,
        band_tiles: usize,
        bands: &[(usize, usize)],
        band: usize,
        out: &mut PagedPixels,
    ) {
        if out.present[band] {
            return;
        }
        let t0 = band * band_tiles;
        let count = (tile_count - t0).min(band_tiles);
        let (z_off, z_len) = bands[band];
        if let Ok(raw) = inflate_exact(&pack[z_off..z_off + z_len], count * TILE * TILE * 4) {
            for k in 0..count {
                let t = t0 + k;
                let tr = t / PER_ROW;
                let tc = t % PER_ROW;
                let src_base = k * TILE * TILE * 4;
                for y in 0..TILE {
                    let dst = ((tr * TILE + y) * WIDTH + tc * TILE) * 4;
                    let src = src_base + y * TILE * 4;
                    out.pixels[dst..dst + TILE * 4].copy_from_slice(&raw[src..src + TILE * 4]);
                }
            }
        }
        out.present[band] = true;
    }

    fn ensure_tile(&self, tile: u16) {
        let Self::Paged {
            pack,
            tile_count,
            band_tiles,
            bands,
            decoded,
            ..
        } = self
        else {
            return;
        };
        let t = usize::from(tile);
        if t >= *tile_count {
            return;
        }
        let band = t / *band_tiles;
        let mut guard = decoded.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.present[band] {
            Self::decode_band(pack, *tile_count, *band_tiles, bands, band, &mut guard);
        }
    }

    fn with_pixels<R>(&self, all: bool, f: impl FnOnce(&[u8]) -> R) -> R {
        match self {
            Self::Flat(px) => f(px),
            Self::Paged {
                pack,
                tile_count,
                band_tiles,
                bands,
                decoded,
                ..
            } => {
                let mut guard = decoded.lock().unwrap_or_else(|e| e.into_inner());
                if all && !guard.all_decoded {
                    for band in 0..bands.len() {
                        Self::decode_band(pack, *tile_count, *band_tiles, bands, band, &mut guard);
                    }
                    guard.all_decoded = true;
                } else if !guard.present[0] {
                    Self::decode_band(pack, *tile_count, *band_tiles, bands, 0, &mut guard);
                }
                f(&guard.pixels)
            }
        }
    }
}

pub(crate) struct Assets {
    pub models: Models,
    pub raw_models: RawModels,
    store: PackStore,
    atlas: Atlas,
    tile_averages: Mutex<HashMap<u16, ([u8; 4], u16)>>,
    pub revision: Cow<'static, str>,
    pub alpha: Cow<'static, [u8]>,
}

impl Assets {
    pub fn default_pack() -> Result<Self> {
        #[cfg(litematic_embedded_assets)]
        {
            static PACK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/default.pack"));
            Self::decode_pack(
                Cow::Borrowed(PACK),
                Some(Cow::Borrowed(crate::DEFAULT_ASSET_REVISION)),
            )
        }
        #[cfg(not(litematic_embedded_assets))]
        {
            Ok(Self::fallback())
        }
    }

    #[cfg(any(test, not(litematic_embedded_assets)))]
    pub fn fallback() -> Self {
        static WHITE_ROW: [u8; WIDTH * TILE * 4] = [255; WIDTH * TILE * 4];
        static SOLID_ALPHA: [u8; PER_ROW] = [Alpha::Solid as u8; PER_ROW];
        Self {
            models: Mutex::new(ModelCache::new()),
            raw_models: Mutex::new(HashMap::new()),
            store: PackStore::Dynamic(Index::default()),
            atlas: Atlas::Flat(Cow::Borrowed(&WHITE_ROW)),
            tile_averages: Mutex::new(HashMap::new()),
            revision: Cow::Borrowed("builtin-1"),
            alpha: Cow::Borrowed(&SOLID_ALPHA),
        }
    }

    #[cfg(test)]
    pub fn dynamic_index_mut(&mut self) -> &mut Index {
        match &mut self.store {
            PackStore::Dynamic(idx) => idx,
            PackStore::V2 { .. } => panic!("cannot mutate packed asset store"),
        }
    }

    #[cfg(all(test, litematic_embedded_assets))]
    pub fn has_entries(&self) -> bool {
        match &self.store {
            PackStore::V2 {
                states,
                models,
                tiles,
                ..
            } => {
                !states.chunks.is_empty() || !models.chunks.is_empty() || !tiles.entries.is_empty()
            }
            PackStore::Dynamic(idx) => {
                !idx.models.is_empty() || !idx.tiles.is_empty() || !idx.states.is_empty()
            }
        }
    }

    #[inline]
    pub fn alpha_of(&self, tile: u16) -> Alpha {
        match self.alpha.get(usize::from(tile)).copied().unwrap_or(0) {
            1 => Alpha::Cutout,
            2 => Alpha::Blend,
            _ => Alpha::Solid,
        }
    }

    pub fn atlas_height(&self) -> usize {
        self.atlas.height()
    }

    pub fn ensure_tile(&self, tile: u16) {
        self.atlas.ensure_tile(tile);
    }

    pub fn with_pixels<R>(&self, all: bool, f: impl FnOnce(&[u8]) -> R) -> R {
        self.atlas.with_pixels(all, f)
    }

    /// Return the alpha-weighted average RGBA color and count of opaque texels
    /// (out of 256) for `tile`, used to produce clean flat-shaded thumbnails.
    pub fn tile_average(&self, tile: u16) -> ([u8; 4], u16) {
        if tile == 0 {
            return ([255, 255, 255, 255], (TILE * TILE) as u16);
        }
        if let Some(&cached) = self
            .tile_averages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tile)
        {
            return cached;
        }
        self.ensure_tile(tile);
        let t = usize::from(tile);
        let tr = t / PER_ROW;
        let tc = t % PER_ROW;
        let computed = self.with_pixels(false, |pixels| {
            let max_rows = pixels.len() / (WIDTH * TILE * 4);
            if tr >= max_rows {
                return ([255, 255, 255, 255], (TILE * TILE) as u16);
            }
            let (mut sr, mut sg, mut sb, mut sa) = (0u64, 0u64, 0u64, 0u64);
            let mut opaque = 0u16;
            for y in 0..TILE {
                let start = ((tr * TILE + y) * WIDTH + tc * TILE) * 4;
                for px in pixels[start..start + TILE * 4].as_chunks::<4>().0 {
                    let a = u64::from(px[3]);
                    if a > 0 {
                        sr += u64::from(px[0]) * a;
                        sg += u64::from(px[1]) * a;
                        sb += u64::from(px[2]) * a;
                        sa += a;
                        if a >= 128 {
                            opaque += 1;
                        }
                    }
                }
            }
            if sa == 0 {
                return ([0, 0, 0, 0], 0);
            }
            let r = ((sr + sa / 2) / sa).min(255) as u8;
            let g = ((sg + sa / 2) / sa).min(255) as u8;
            let b = ((sb + sa / 2) / sa).min(255) as u8;
            let a = (((sa + 128) / (TILE * TILE) as u64).clamp(1, 255)) as u8;
            ([r, g, b, a], opaque)
        });
        self.tile_averages
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tile, computed);
        computed
    }

    pub fn state_json(&self, name: &str) -> Option<&str> {
        match &self.store {
            PackStore::V2 { pack, states, .. } => states.get(pack, name.as_bytes()),
            PackStore::Dynamic(idx) => idx.states.get(name).map(String::as_str),
        }
    }

    pub fn model_json(&self, id: &str) -> Option<&str> {
        match &self.store {
            PackStore::V2 { pack, models, .. } => models.get(pack, id.as_bytes()),
            PackStore::Dynamic(idx) => idx.models.get(id).map(String::as_str),
        }
    }

    pub fn tile_id(&self, name: &str) -> Option<u16> {
        match &self.store {
            PackStore::V2 { tiles, .. } => tiles.get(name.as_bytes()),
            PackStore::Dynamic(idx) => idx.tiles.get(name).copied(),
        }
    }

    pub fn read(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take((MAX_PACK + 1) as u64)
            .read_to_end(&mut bytes)?;
        Self::decode_pack(Cow::Owned(bytes), None)
    }

    fn decode_pack(
        bytes: Cow<'static, [u8]>,
        verified_revision: Option<Cow<'static, str>>,
    ) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_PACK && bytes.len() >= 44,
            "invalid prepared assets"
        );
        let magic = &bytes[..8];
        let revision = match verified_revision {
            Some(rev) => rev,
            None => {
                let digest = Sha256::digest(&bytes[40..]);
                ensure!(digest[..] == bytes[8..40], "asset checksum mismatch");
                Cow::Owned(format!("{digest:x}"))
            }
        };
        if magic == MAGIC_V2 {
            Self::decode_v2(bytes, revision)
        } else if magic == MAGIC_V1 {
            Self::decode_v1(&bytes, revision)
        } else {
            bail!("invalid prepared assets")
        }
    }

    fn decode_v2(pack: Cow<'static, [u8]>, revision: Cow<'static, str>) -> Result<Self> {
        let mut off = 40usize;
        let tile_count = usize::from(read_u16_le(&pack, &mut off)?);
        let band_tiles = usize::from(read_u16_le(&pack, &mut off)?);
        ensure!(
            (1..=MAX_TILES).contains(&tile_count) && (1..=MAX_TILES).contains(&band_tiles),
            "invalid atlas parameters"
        );
        let meta_raw_len = read_u32_le(&pack, &mut off)? as usize;
        let meta_zlen = read_u32_le(&pack, &mut off)? as usize;
        ensure!(meta_raw_len <= MAX_INDEX, "asset metadata exceeds limit");
        let meta_end = off.checked_add(meta_zlen).context("truncated metadata")?;
        ensure!(meta_end <= pack.len(), "truncated metadata");
        let meta = inflate_exact(&pack[off..meta_end], meta_raw_len)?;
        off = meta_end;

        ensure!(meta.len() >= tile_count + 4, "corrupt metadata");
        let alpha = meta[..tile_count].to_vec();
        let mut moff = tile_count;
        let tiles_len = read_u32_le(&meta, &mut moff)? as usize;
        let mut entries = Vec::with_capacity(tiles_len);
        for _ in 0..tiles_len {
            let klen = read_u16_le(&meta, &mut moff)?;
            let tid = read_u16_le(&meta, &mut moff)?;
            ensure!(usize::from(tid) < tile_count, "invalid texture reference");
            let kstart = moff;
            let kend = moff
                .checked_add(usize::from(klen))
                .context("corrupt tile table")?;
            ensure!(kend <= meta.len(), "corrupt tile table");
            moff = kend;
            entries.push((kstart as u32, klen, tid));
        }
        let tiles = TileTable { buf: meta, entries };

        let states = ChunkedMap::parse(&pack, &mut off)?;
        let models = ChunkedMap::parse(&pack, &mut off)?;

        let num_bands = usize::from(read_u16_le(&pack, &mut off)?);
        ensure!(
            num_bands == tile_count.div_ceil(band_tiles),
            "invalid atlas band count"
        );
        let mut zlens = Vec::with_capacity(num_bands);
        for _ in 0..num_bands {
            zlens.push(read_u32_le(&pack, &mut off)? as usize);
        }
        let mut bands = Vec::with_capacity(num_bands);
        for zlen in zlens {
            let z_off = off;
            let z_end = z_off.checked_add(zlen).context("truncated atlas band")?;
            ensure!(z_end <= pack.len(), "truncated atlas band");
            off = z_end;
            bands.push((z_off, zlen));
        }

        let tile_rows = tile_count.div_ceil(PER_ROW);
        let height = tile_rows * TILE;
        let pixels = vec![0u8; tile_rows * WIDTH * TILE * 4];
        let present = vec![false; num_bands];
        let atlas = Atlas::Paged {
            pack: pack.clone(),
            tile_count,
            band_tiles,
            height,
            bands,
            decoded: Mutex::new(PagedPixels {
                pixels,
                present,
                all_decoded: false,
            }),
        };
        Ok(Self {
            models: Mutex::new(ModelCache::new()),
            raw_models: Mutex::new(HashMap::new()),
            store: PackStore::V2 {
                pack,
                states,
                models,
                tiles,
            },
            atlas,
            tile_averages: Mutex::new(HashMap::new()),
            revision,
            alpha: Cow::Owned(alpha),
        })
    }

    fn decode_v1(bytes: &[u8], revision: Cow<'static, str>) -> Result<Self> {
        let len = u32::from_le_bytes(
            bytes
                .get(40..44)
                .context("short asset header")?
                .try_into()?,
        ) as usize;
        ensure!(
            len <= MAX_INDEX && len + 44 <= bytes.len(),
            "invalid asset index"
        );
        let index: Index = serde_json::from_slice(&bytes[44..44 + len])?;
        let pixels = &bytes[44 + len..];
        ensure!(
            !pixels.is_empty()
                && pixels.len().is_multiple_of(WIDTH * TILE * 4)
                && pixels.len() <= MAX_TILES * TILE * TILE * 4,
            "invalid atlas size"
        );
        let count = pixels.len() / (TILE * TILE * 4);
        ensure!(
            index.tiles.values().all(|t| usize::from(*t) < count),
            "invalid texture reference"
        );
        let mut alpha = vec![Alpha::Solid as u8; count];
        let tile_rows = count / PER_ROW;
        for tr in 0..tile_rows {
            for y in 0..TILE {
                let row_base = ((tr * TILE + y) * WIDTH) * 4;
                for tc in 0..PER_ROW {
                    let a = &mut alpha[tr * PER_ROW + tc];
                    if *a == Alpha::Blend as u8 {
                        continue;
                    }
                    let start = row_base + tc * TILE * 4;
                    let slice = &pixels[start..start + TILE * 4];
                    for px in slice.as_chunks::<4>().0 {
                        let av = px[3];
                        if av != 0 && av != 255 {
                            *a = Alpha::Blend as u8;
                            break;
                        } else if av == 0 {
                            *a = Alpha::Cutout as u8;
                        }
                    }
                }
            }
        }
        Ok(Self {
            models: Mutex::new(ModelCache::new()),
            raw_models: Mutex::new(HashMap::new()),
            store: PackStore::Dynamic(index),
            atlas: Atlas::Flat(Cow::Owned(pixels.to_vec())),
            tile_averages: Mutex::new(HashMap::new()),
            revision,
            alpha: Cow::Owned(alpha),
        })
    }

    #[inline]
    pub fn uv(&self, tile: u16, uv: [f32; 2]) -> [f32; 2] {
        let t = tile as usize;
        let height = self.atlas_height();
        // Half-texel inset prevents sampling a neighbouring tile at a face edge.
        [
            ((t % PER_ROW * TILE) as f32 + 0.5 + uv[0].clamp(0., 16.) * (15. / 16.)) / WIDTH as f32,
            ((t / PER_ROW * TILE) as f32 + 0.5 + uv[1].clamp(0., 16.) * (15. / 16.))
                / height as f32,
        ]
    }
}

/// Read the prepared content revision without initializing a GPU or decoding models.
pub fn asset_revision(path: &Path) -> Result<String> {
    let mut header = [0u8; 40];
    File::open(path)?.read_exact(&mut header)?;
    ensure!(
        &header[..8] == MAGIC_V2 || &header[..8] == MAGIC_V1,
        "invalid prepared assets"
    );
    Ok(header[8..].iter().map(|x| format!("{x:02x}")).collect())
}

#[cfg(feature = "prepare-assets")]
mod import {
    use super::*;

    const BAND_TILES: usize = 8;
    const CHUNK_TARGET: usize = 8 * 1024;

    struct TempGuard(Option<PathBuf>);
    impl Drop for TempGuard {
        fn drop(&mut self) {
            if let Some(path) = self.0.take() {
                let _ = fs::remove_file(path);
            }
        }
    }

    fn create_temp(dir: &Path) -> Result<(TempGuard, File)> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        for _ in 0..64 {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".assets-{pid}-{id}.tmp"));
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(file) => return Ok((TempGuard(Some(path)), file)),
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        bail!("could not allocate temporary asset pack")
    }

    fn deflate_best(data: &[u8]) -> Result<Vec<u8>> {
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::best());
        enc.write_all(data)?;
        Ok(enc.finish()?)
    }

    fn write_chunked_map(out: &mut Vec<u8>, items: &BTreeMap<String, String>) -> Result<()> {
        let mut chunks: Vec<(&[u8], usize, Vec<u8>)> = Vec::new();
        let mut cur = Vec::new();
        let mut first_key: Option<&[u8]> = None;
        let mut total_raw = 0usize;
        let mut push = |chunks: &mut Vec<_>, key, raw: &[u8]| -> Result<()> {
            // Mirror `ChunkedMap::parse` so a written pack always reads back.
            total_raw += raw.len();
            ensure!(
                raw.len() <= 4 << 20 && total_raw <= MAX_INDEX,
                "asset chunk exceeds limit"
            );
            chunks.push((key, raw.len(), deflate_best(raw)?));
            Ok(())
        };
        for (k, v) in items {
            let kb = k.as_bytes();
            let vb = v.as_bytes();
            let entry_len = 6 + kb.len() + vb.len();
            if !cur.is_empty() && cur.len() + entry_len > CHUNK_TARGET {
                push(&mut chunks, first_key.take().unwrap(), &cur)?;
                cur.clear();
            }
            if first_key.is_none() {
                first_key = Some(kb);
            }
            cur.extend_from_slice(&(kb.len() as u16).to_le_bytes());
            cur.extend_from_slice(&(vb.len() as u32).to_le_bytes());
            cur.extend_from_slice(kb);
            cur.extend_from_slice(vb);
        }
        if !cur.is_empty() {
            push(&mut chunks, first_key.unwrap(), &cur)?;
        }
        ensure!(chunks.len() <= u16::MAX as usize, "too many asset chunks");
        out.extend_from_slice(&(chunks.len() as u16).to_le_bytes());
        for (fk, raw_len, z) in &chunks {
            out.extend_from_slice(&(fk.len() as u16).to_le_bytes());
            out.extend_from_slice(fk);
            out.extend_from_slice(&(*raw_len as u32).to_le_bytes());
            out.extend_from_slice(&(z.len() as u32).to_le_bytes());
        }
        for (_, _, z) in chunks {
            out.extend_from_slice(&z);
        }
        Ok(())
    }

    // Read by archive name only. Referenced names never become filesystem paths.
    fn resource(
        zip: &mut ZipArchive<File>,
        key: &str,
        dir: &str,
        suffix: &str,
        total: &mut usize,
    ) -> Result<Option<Vec<u8>>> {
        let (ns, path) = key.split_once(':').context("invalid resource identifier")?;
        let path = format!("assets/{ns}/{dir}/{path}.{suffix}");
        let Some(i) = zip.index_for_name(&path) else {
            return Ok(None);
        };
        let mut f = zip.by_index(i)?;
        let limit = if suffix == "png" { 4 << 20 } else { 512 << 10 };
        ensure!(f.size() <= limit, "resource {key} exceeds limit");
        let mut buf = Vec::new();
        (&mut f).take(limit + 1).read_to_end(&mut buf)?;
        ensure!(buf.len() <= limit as usize, "resource {key} exceeds limit");
        *total += buf.len();
        ensure!(*total <= 128 << 20, "expanded assets exceed limit");
        Ok(Some(buf))
    }

    fn collect_refs<'a>(doc: &'a serde_json::Value, field: &str, out: &mut BTreeSet<&'a str>) {
        match doc {
            serde_json::Value::Object(obj) => {
                for (k, v) in obj {
                    if k == field {
                        if let Some(s) = v.as_str().filter(|s| s.len() <= 512) {
                            out.insert(s);
                        }
                    } else {
                        collect_refs(v, field, out);
                    }
                }
            }
            serde_json::Value::Array(a) => {
                for v in a {
                    collect_refs(v, field, out);
                }
            }
            _ => {}
        }
    }

    fn strip_model_json(doc: &mut serde_json::Value) {
        if let Some(obj) = doc.as_object_mut() {
            obj.retain(|k, _| matches!(k.as_str(), "parent" | "textures" | "elements"));
        }
    }

    /// Whether a texture can appear on a placed block rather than only in
    /// inventories, GUIs, particles, or block-breaking overlays.
    fn is_building_texture(key: &str) -> bool {
        let path = key.split_once(':').map_or(key, |(_, p)| p);
        !(path.starts_with("item/")
            || path.starts_with("gui/")
            || path.contains("inventory")
            || path.starts_with("block/destroy_stage_")
            || path.starts_with("block/destroy_oit_stage_")
            || matches!(path, "block/debug" | "block/debug2")
            || path.ends_with("_particle"))
    }

    fn texture_value(v: &serde_json::Value) -> Option<&str> {
        v.as_str()
            .or_else(|| v["sprite"].as_str())
            .filter(|s| s.len() <= 512)
    }

    /// Collect the textures drawn by the elements a root model inherits,
    /// resolving `#name` references exactly like `model::resolve_resource`.
    /// Returns whether the chain defines `elements` at all.
    fn collect_face_textures(
        root: &str,
        docs: &BTreeMap<String, serde_json::Value>,
        out: &mut BTreeSet<String>,
    ) -> bool {
        let mut textures = serde_json::Map::new();
        let mut elements = None;
        let mut seen = BTreeSet::new();
        let mut id = root.to_owned();
        while seen.len() < 32 && seen.insert(id.clone()) {
            let Some(doc) = docs.get(&id) else { break };
            if let Some(map) = doc["textures"].as_object() {
                for (k, v) in map {
                    textures.entry(k.clone()).or_insert_with(|| v.clone());
                }
            }
            if elements.is_none() && !doc["elements"].is_null() {
                elements = Some(&doc["elements"]);
            }
            match doc["parent"].as_str().filter(|s| s.len() <= 512) {
                Some(p) => id = crate::model::namespace(p),
                None => break,
            }
        }
        let Some(elements) = elements else {
            return false;
        };
        let mut faces = BTreeSet::new();
        collect_refs(elements, "texture", &mut faces);
        for face in faces {
            let mut tex = face;
            for _ in 0..32 {
                let key = tex.strip_prefix('#').or_else(|| {
                    (!tex.contains([':', '/']) && textures.contains_key(tex)).then_some(tex)
                });
                match key.and_then(|k| textures.get(k)) {
                    Some(v) => match texture_value(v) {
                        Some(next) => tex = next,
                        None => break,
                    },
                    None => break,
                }
            }
            if !tex.starts_with('#') {
                out.insert(crate::model::namespace(tex));
            }
        }
        true
    }

    fn decode_png_rgba(buf: &[u8], key: &str) -> Result<(usize, usize, Vec<u8>)> {
        let mut decoder = png::Decoder::new(Cursor::new(buf));
        decoder.set_limits(png::Limits { bytes: 32 << 20 });
        decoder.set_transformations(
            png::Transformations::EXPAND
                | png::Transformations::STRIP_16
                | png::Transformations::ALPHA,
        );
        let mut reader = decoder.read_info()?;
        let info = reader.info();
        let (w, h) = (info.width, info.height);
        ensure!(
            w > 0 && h > 0 && w <= 2048 && h <= 8192 && u64::from(w) * u64::from(h) <= 4_194_304,
            "texture {key} exceeds pixel limit"
        );
        let buf_size = reader.output_buffer_size().context("oversized PNG")?;
        let mut raw = vec![0u8; buf_size];
        let frame = reader.next_frame(&mut raw)?;
        let stride = frame.line_size;
        let bpp = match frame.color_type {
            png::ColorType::Rgba => 4usize,
            png::ColorType::GrayscaleAlpha => 2usize,
            other => bail!("unsupported PNG color type {other:?}"),
        };
        let (fw, fh) = (w as usize, h as usize);
        let mut rgba = vec![0u8; fw * fh * 4];
        for y in 0..fh {
            let row = &raw[y * stride..];
            for x in 0..fw {
                let dst = (y * fw + x) * 4;
                if bpp == 4 {
                    rgba[dst..dst + 4].copy_from_slice(&row[x * 4..x * 4 + 4]);
                } else {
                    let l = row[x * 2];
                    rgba[dst..dst + 4].copy_from_slice(&[l, l, l, row[x * 2 + 1]]);
                }
            }
        }
        Ok((fw, fh, rgba))
    }

    fn tile_alpha(tile: &[u8; TILE * TILE * 4]) -> u8 {
        let mut alpha = Alpha::Solid as u8;
        for px in tile.as_chunks::<4>().0 {
            let av = px[3];
            if av != 0 && av != 255 {
                return Alpha::Blend as u8;
            } else if av == 0 {
                alpha = Alpha::Cutout as u8;
            }
        }
        alpha
    }

    fn decode_png_tile(buf: &[u8], key: &str) -> Result<([u8; TILE * TILE * 4], u8)> {
        let (fw, h, rgba) = decode_png_rgba(buf, key)?;
        let fh = h.min(fw);
        let mut tile = [0u8; TILE * TILE * 4];
        for y in 0..TILE {
            let sy = (y * fh / TILE).min(fh - 1);
            for x in 0..TILE {
                let sx = (x * fw / TILE).min(fw - 1);
                let src = (sy * fw + sx) * 4;
                let dst = (y * TILE + x) * 4;
                tile[dst..dst + 4].copy_from_slice(&rgba[src..src + 4]);
            }
        }
        let alpha = tile_alpha(&tile);
        Ok((tile, alpha))
    }

    /// Extract 16×16 top, side, front, and latch tiles from a Minecraft 64×64
    /// (or proportionally scaled) chest entity texture sheet.
    fn decode_chest_tiles(
        buf: &[u8],
        kind: &str,
    ) -> Result<[(&'static str, [u8; TILE * TILE * 4], u8); 4]> {
        let key = format!("minecraft:entity/chest/{kind}");
        let (w, h, rgba) = decode_png_rgba(buf, &key)?;
        ensure!(w >= 64 && h >= 64, "chest texture {key} smaller than 64x64");
        let sample = |u64: usize, v64: usize| -> [u8; 4] {
            let sx = ((u64 * w + w / 2) / 64).min(w - 1);
            let sy = ((v64 * h + h / 2) / 64).min(h - 1);
            let off = (sy * w + sx) * 4;
            [rgba[off], rgba[off + 1], rgba[off + 2], 255]
        };
        // Lid top occupies (28..42, 0..14); place in [1..15, 1..15] with clamped border.
        let mut top = [0u8; TILE * TILE * 4];
        for y in 0..TILE {
            let v = y.saturating_sub(1).min(13);
            for x in 0..TILE {
                let u = x.saturating_sub(1).min(13);
                let dst = (y * TILE + x) * 4;
                top[dst..dst + 4].copy_from_slice(&sample(28 + u, v));
            }
        }
        // Chest sides/front are stored vertically flipped in the 1.15+ sheet:
        // lid rows y=18..=14 (5 px) stacked above base rows y=41..=33 (9 px) -> 14 px tall.
        let build_face = |col_x: usize| -> [u8; TILE * TILE * 4] {
            let mut tile = [0u8; TILE * TILE * 4];
            for y in 0..TILE {
                let row = y.saturating_sub(2).min(13);
                let v = if row < 5 { 18 - row } else { 41 - (row - 5) };
                for x in 0..TILE {
                    let u = x.saturating_sub(1).min(13);
                    let dst = (y * TILE + x) * 4;
                    tile[dst..dst + 4].copy_from_slice(&sample(col_x + u, v));
                }
            }
            tile
        };
        let side = build_face(0);
        let front = build_face(42);
        // Latch front is 2×4 at (1..3, 1..5), stored vertically flipped.
        let mut latch = [0u8; TILE * TILE * 4];
        for y in 0..TILE {
            let v = 4 - (y * 4 / TILE).min(3);
            for x in 0..TILE {
                let u = 1 + (x * 2 / TILE).min(1);
                let dst = (y * TILE + x) * 4;
                latch[dst..dst + 4].copy_from_slice(&sample(u, v));
            }
        }
        Ok([
            ("top", top, Alpha::Solid as u8),
            ("side", side, Alpha::Solid as u8),
            ("front", front, Alpha::Solid as u8),
            ("latch", latch, Alpha::Solid as u8),
        ])
    }

    fn chest_sheet_kind(block_name: &str) -> Option<&'static str> {
        match block_name {
            "chest" => Some("normal"),
            "trapped_chest" => Some("trapped"),
            "ender_chest" => Some("ender"),
            "copper_chest" | "waxed_copper_chest" => Some("copper"),
            "exposed_copper_chest" | "waxed_exposed_copper_chest" => Some("copper_exposed"),
            "weathered_copper_chest" | "waxed_weathered_copper_chest" => Some("copper_weathered"),
            "oxidized_copper_chest" | "waxed_oxidized_copper_chest" => Some("copper_oxidized"),
            _ => None,
        }
    }

    /// Prepare a Minecraft Java client JAR or ZIP resource pack at its normal assets/ root.
    ///
    /// Only assets a placed block can draw are packed: models reachable from
    /// visible blockstates, the textures their faces use, and the plain block
    /// tile for blocks whose models have no elements. Inventory, item, GUI,
    /// particle, and breaking-overlay textures are left out.
    pub fn prepare_assets(source: &Path, destination: &Path) -> Result<()> {
        ensure!(
            !crate::same_file(source, destination),
            "asset source and destination are the same file"
        );
        let file = File::open(source)?;
        ensure!(
            file.metadata()?.len() <= 512 << 20,
            "asset archive exceeds 512 MiB"
        );
        let mut zip = ZipArchive::new(file)?;
        ensure!(zip.len() <= 100_000, "too many archive entries");

        let mut states_map = BTreeMap::new();
        let mut models_map = BTreeMap::new();
        let mut tiles_map = BTreeMap::new();
        let mut tile_pixels = vec![[255u8; TILE * TILE * 4]];
        let mut alpha = vec![Alpha::Solid as u8];
        let mut total = 0;

        let mut states = BTreeSet::new();
        let mut block_textures = BTreeSet::new();
        for name in zip.file_names() {
            let Some((ns, path)) = name.strip_prefix("assets/").and_then(|p| p.split_once('/'))
            else {
                continue;
            };
            ensure!(name.len() <= 1024, "oversized resource identifier");
            if let Some(p) = path
                .strip_prefix("blockstates/")
                .and_then(|s| s.strip_suffix(".json"))
            {
                states.insert(format!("{ns}:{p}"));
            } else if let Some(p) = path
                .strip_prefix("textures/")
                .and_then(|s| s.strip_suffix(".png"))
                .filter(|s| s.starts_with("block/"))
            {
                block_textures.insert(format!("{ns}:{p}"));
            }
        }
        // A texture-only resource pack has no blockstates to trace, so every
        // block tile it ships may replace a built-in texture.
        let mut textures = if states.is_empty() {
            block_textures
        } else {
            BTreeSet::new()
        };

        let mut roots = Vec::new();
        for key in states {
            if crate::model::is_invisible(&key) {
                continue;
            }
            if let Some(buf) = resource(&mut zip, &key, "blockstates", "json", &mut total)? {
                let raw = String::from_utf8(buf)?;
                let mut models = BTreeSet::new();
                let compact = match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(doc) => {
                        let mut refs = BTreeSet::new();
                        collect_refs(&doc, "model", &mut refs);
                        models.extend(refs.into_iter().map(crate::model::namespace));
                        serde_json::to_string(&doc)?
                    }
                    Err(_) => raw,
                };
                states_map.insert(key.clone(), compact);
                roots.push((key, models));
            }
        }

        let mut docs = BTreeMap::new();
        let mut pending: BTreeSet<String> = roots.iter().flat_map(|(_, m)| m.clone()).collect();
        while let Some(key) = pending.pop_first() {
            if models_map.contains_key(&key) {
                continue;
            }
            if let Some(buf) = resource(&mut zip, &key, "models", "json", &mut total)? {
                let raw = String::from_utf8(buf)?;
                let compact = match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(mut doc) => {
                        if let Some(p) = doc["parent"].as_str().filter(|s| s.len() <= 512) {
                            pending.insert(crate::model::namespace(p));
                        }
                        strip_model_json(&mut doc);
                        let compact = serde_json::to_string(&doc)?;
                        docs.insert(key.clone(), doc);
                        compact
                    }
                    Err(_) => raw,
                };
                models_map.insert(key, compact);
            }
        }

        let mut chest_sheets = BTreeSet::new();
        for (state, models) in &roots {
            let mut has_elements = false;
            for root in models {
                has_elements |= collect_face_textures(root, &docs, &mut textures);
            }
            // Element-less models (fluids, chests, banners, shulker boxes,
            // conduits, decorated pots, copper golem statues) are drawn by
            // `model::special_model` or `fallback_model`.
            if !has_elements {
                if let Some((ns, name)) = state.split_once(':') {
                    textures.insert(format!("{ns}:block/{name}"));
                    if ns == "minecraft" {
                        match name {
                            "water" | "bubble_column" => {
                                textures.insert("minecraft:block/water_still".into());
                            }
                            "lava" => {
                                textures.insert("minecraft:block/lava_still".into());
                            }
                            "decorated_pot" => {
                                textures.insert(
                                    "minecraft:entity/decorated_pot/decorated_pot_side".into(),
                                );
                                textures.insert("minecraft:block/terracotta".into());
                            }
                            _ => {
                                if let Some(kind) = chest_sheet_kind(name) {
                                    chest_sheets.insert(kind);
                                } else if let Some(color) = name
                                    .strip_suffix("_wall_banner")
                                    .or_else(|| name.strip_suffix("_banner"))
                                {
                                    textures.insert(format!("minecraft:block/{color}_wool"));
                                    textures.insert("minecraft:block/oak_planks".into());
                                }
                            }
                        }
                    }
                }
            }
        }
        textures.retain(|key| is_building_texture(key));

        for key in textures {
            if let Some(buf) = resource(&mut zip, &key, "textures", "png", &mut total)? {
                let tile_id = tile_pixels.len();
                ensure!(tile_id < MAX_TILES, "too many textures");
                let (tile, tile_alpha) = decode_png_tile(&buf, &key)?;
                tile_pixels.push(tile);
                alpha.push(tile_alpha);
                tiles_map.insert(key, tile_id as u16);
            }
        }
        for kind in chest_sheets {
            let sheet_key = format!("minecraft:entity/chest/{kind}");
            if let Some(buf) = resource(&mut zip, &sheet_key, "textures", "png", &mut total)? {
                if let Ok(parts) = decode_chest_tiles(&buf, kind) {
                    for (suffix, tile, tile_alpha) in parts {
                        let tile_id = tile_pixels.len();
                        ensure!(tile_id < MAX_TILES, "too many textures");
                        tile_pixels.push(tile);
                        alpha.push(tile_alpha);
                        tiles_map.insert(format!("{sheet_key}_{suffix}"), tile_id as u16);
                    }
                }
            }
        }
        drop(zip);
        ensure!(
            !states_map.is_empty() || !models_map.is_empty() || tile_pixels.len() > 1,
            "archive contains no block assets"
        );

        let tile_count = tile_pixels.len();
        let mut meta = Vec::with_capacity(tile_count + 4 + tiles_map.len() * 36);
        meta.extend_from_slice(&alpha);
        meta.extend_from_slice(&(tiles_map.len() as u32).to_le_bytes());
        for (k, tid) in &tiles_map {
            let kb = k.as_bytes();
            ensure!(kb.len() <= u16::MAX as usize, "oversized tile key");
            meta.extend_from_slice(&(kb.len() as u16).to_le_bytes());
            meta.extend_from_slice(&tid.to_le_bytes());
            meta.extend_from_slice(kb);
        }
        ensure!(meta.len() <= MAX_INDEX, "asset metadata exceeds limit");
        let meta_z = deflate_best(&meta)?;

        let mut payload = Vec::new();
        payload.extend_from_slice(&(tile_count as u16).to_le_bytes());
        payload.extend_from_slice(&(BAND_TILES as u16).to_le_bytes());
        payload.extend_from_slice(&(meta.len() as u32).to_le_bytes());
        payload.extend_from_slice(&(meta_z.len() as u32).to_le_bytes());
        payload.extend_from_slice(&meta_z);

        write_chunked_map(&mut payload, &states_map)?;
        write_chunked_map(&mut payload, &models_map)?;

        let mut z_bands = Vec::with_capacity(tile_count.div_ceil(BAND_TILES));
        for group in tile_pixels.chunks(BAND_TILES) {
            let mut raw = Vec::with_capacity(group.len() * TILE * TILE * 4);
            for tile in group {
                raw.extend_from_slice(tile);
            }
            z_bands.push(deflate_best(&raw)?);
        }
        payload.extend_from_slice(&(z_bands.len() as u16).to_le_bytes());
        for band in &z_bands {
            payload.extend_from_slice(&(band.len() as u32).to_le_bytes());
        }
        for band in z_bands {
            payload.extend_from_slice(&band);
        }
        ensure!(payload.len() + 40 <= MAX_PACK, "asset pack exceeds limit");

        let dir = destination
            .parent()
            .filter(|x| !x.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(dir)?;
        let (mut tmp, mut file) = create_temp(dir)?;
        file.write_all(MAGIC_V2)?;
        file.write_all(&Sha256::digest(&payload))?;
        file.write_all(&payload)?;
        file.sync_all()?;
        drop(file);
        let path = tmp.0.as_deref().unwrap();
        Assets::read(path).context("prepared asset pack failed validation")?;
        fs::rename(tmp.0.as_ref().unwrap(), destination)?;
        tmp.0 = None;
        Ok(())
    }
}

#[cfg(feature = "prepare-assets")]
pub use import::prepare_assets;
