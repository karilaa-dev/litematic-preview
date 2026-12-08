//! A prepared pack contains only model/state JSON and a compact, fixed-tile RGBA atlas.
//! No archive paths are extracted into the filesystem.
use anyhow::{ensure, Context, Result};
use image::{imageops, ImageReader};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs::File,
    io::{Cursor, Read, Write},
    path::Path,
    sync::{Arc, Mutex},
};
use zip::ZipArchive;

pub(crate) const TILE: usize = 16;
pub(crate) const WIDTH: usize = 1024;
const PER_ROW: usize = WIDTH / TILE;
const MAX_TILES: usize = 4096;
const MAGIC: &[u8; 8] = b"LITEMAT1";
const MAX_INDEX: usize = 32 << 20;
const MAX_PACK: usize = MAX_INDEX + MAX_TILES * TILE * TILE * 4 + 44;
type JsonFiles = BTreeMap<String, String>;

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Index {
    pub states: JsonFiles,
    pub models: JsonFiles,
    pub tiles: BTreeMap<String, u16>,
}

type Models = Mutex<lru::LruCache<litematic_core::BlockState, Arc<crate::model::Model>>>;
type RawModels = Mutex<HashMap<String, Option<Arc<crate::model::RawModel>>>>;

fn model_cache() -> Models {
    Models::new(lru::LruCache::new(
        std::num::NonZeroUsize::new(512).unwrap(),
    ))
}

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Alpha {
    Solid = 0,
    Cutout = 1,
    Blend = 2,
}

pub(crate) enum PackIndex {
    #[cfg(litematic_embedded_assets)]
    Embedded {
        pack: &'static [u8],
        idx: &'static [u8],
        states_off: usize,
        states_len: usize,
        models_off: usize,
        models_len: usize,
        tiles_off: usize,
        tiles_len: usize,
    },
    Dynamic(Index),
}

#[cfg(litematic_embedded_assets)]
fn read_u32_le(b: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(b[off..off + 4].try_into().unwrap())
}

#[cfg(litematic_embedded_assets)]
fn binary_search_str<'a>(
    pack: &'a [u8],
    idx: &[u8],
    base: usize,
    len: usize,
    key: &[u8],
) -> Option<&'a [u8]> {
    let mut lo = 0usize;
    let mut hi = len;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let off = base + mid * 16;
        let ko = read_u32_le(idx, off) as usize;
        let kl = read_u32_le(idx, off + 4) as usize;
        match pack[ko..ko + kl].cmp(key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                let vo = read_u32_le(idx, off + 8) as usize;
                let vl = read_u32_le(idx, off + 12) as usize;
                return Some(&pack[vo..vo + vl]);
            }
        }
    }
    None
}

#[cfg(litematic_embedded_assets)]
fn binary_search_tile(pack: &[u8], idx: &[u8], base: usize, len: usize, key: &[u8]) -> Option<u16> {
    let mut lo = 0usize;
    let mut hi = len;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let off = base + mid * 12;
        let ko = read_u32_le(idx, off) as usize;
        let kl = read_u32_le(idx, off + 4) as usize;
        match pack[ko..ko + kl].cmp(key) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                let tile = u16::from_le_bytes(idx[off + 8..off + 10].try_into().unwrap());
                return Some(tile);
            }
        }
    }
    None
}

pub(crate) struct Assets {
    pub models: Models,
    pub raw_models: RawModels,
    pub store: PackIndex,
    pub pixels: Cow<'static, [u8]>,
    pub revision: Cow<'static, str>,
    pub alpha: Cow<'static, [u8]>,
}

impl Assets {
    pub fn default_pack() -> Result<Self> {
        #[cfg(litematic_embedded_assets)]
        {
            static PACK: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/default.pack"));
            static IDX: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/default.idx"));
            let json_len = read_u32_le(PACK, 40) as usize;
            let states_len = read_u32_le(IDX, 0) as usize;
            let models_len = read_u32_le(IDX, 4) as usize;
            let tiles_len = read_u32_le(IDX, 8) as usize;
            let alpha_len = read_u32_le(IDX, 12) as usize;
            let states_off = 16;
            let models_off = states_off + states_len * 16;
            let tiles_off = models_off + models_len * 16;
            let alpha_off = tiles_off + tiles_len * 12;
            Ok(Self {
                models: model_cache(),
                raw_models: Mutex::new(HashMap::new()),
                store: PackIndex::Embedded {
                    pack: PACK,
                    idx: IDX,
                    states_off,
                    states_len,
                    models_off,
                    models_len,
                    tiles_off,
                    tiles_len,
                },
                pixels: Cow::Borrowed(&PACK[44 + json_len..]),
                revision: Cow::Borrowed(crate::DEFAULT_ASSET_REVISION),
                alpha: Cow::Borrowed(&IDX[alpha_off..alpha_off + alpha_len]),
            })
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
            models: model_cache(),
            raw_models: Mutex::new(HashMap::new()),
            store: PackIndex::Dynamic(Index::default()),
            pixels: Cow::Borrowed(&WHITE_ROW),
            revision: Cow::Borrowed("builtin-1"),
            alpha: Cow::Borrowed(&SOLID_ALPHA),
        }
    }

    #[cfg(test)]
    pub fn dynamic_index_mut(&mut self) -> &mut Index {
        match &mut self.store {
            PackIndex::Dynamic(idx) => idx,
            #[cfg(litematic_embedded_assets)]
            PackIndex::Embedded { .. } => panic!("cannot mutate embedded asset pack"),
        }
    }

    #[cfg(all(test, litematic_embedded_assets))]
    pub fn has_entries(&self) -> bool {
        match &self.store {
            #[cfg(litematic_embedded_assets)]
            PackIndex::Embedded {
                states_len,
                models_len,
                tiles_len,
                ..
            } => *states_len > 0 || *models_len > 0 || *tiles_len > 0,
            PackIndex::Dynamic(idx) => {
                !idx.models.is_empty() || !idx.tiles.is_empty() || !idx.states.is_empty()
            }
        }
    }

    #[inline]
    pub fn alpha_of(&self, tile: u16) -> Alpha {
        match self.alpha[usize::from(tile)] {
            1 => Alpha::Cutout,
            2 => Alpha::Blend,
            _ => Alpha::Solid,
        }
    }

    pub fn state_json(&self, name: &str) -> Option<Cow<'_, str>> {
        match &self.store {
            #[cfg(litematic_embedded_assets)]
            PackIndex::Embedded {
                pack,
                idx,
                states_off,
                states_len,
                ..
            } => {
                let raw = binary_search_str(pack, idx, *states_off, *states_len, name.as_bytes())?;
                serde_json::from_slice::<String>(raw).ok().map(Cow::Owned)
            }
            PackIndex::Dynamic(idx) => idx.states.get(name).map(|s| Cow::Borrowed(s.as_str())),
        }
    }

    pub fn model_json(&self, id: &str) -> Option<Cow<'_, str>> {
        match &self.store {
            #[cfg(litematic_embedded_assets)]
            PackIndex::Embedded {
                pack,
                idx,
                models_off,
                models_len,
                ..
            } => {
                let raw = binary_search_str(pack, idx, *models_off, *models_len, id.as_bytes())?;
                serde_json::from_slice::<String>(raw).ok().map(Cow::Owned)
            }
            PackIndex::Dynamic(idx) => idx.models.get(id).map(|s| Cow::Borrowed(s.as_str())),
        }
    }

    pub fn tile_id(&self, name: &str) -> Option<u16> {
        match &self.store {
            #[cfg(litematic_embedded_assets)]
            PackIndex::Embedded {
                pack,
                idx,
                tiles_off,
                tiles_len,
                ..
            } => binary_search_tile(pack, idx, *tiles_off, *tiles_len, name.as_bytes()),
            PackIndex::Dynamic(idx) => idx.tiles.get(name).copied(),
        }
    }

    pub fn read(path: &Path) -> Result<Self> {
        let mut bytes = Vec::new();
        File::open(path)?
            .take((MAX_PACK + 1) as u64)
            .read_to_end(&mut bytes)?;
        Self::decode(&bytes)
    }

    fn decode(bytes: &[u8]) -> Result<Self> {
        ensure!(
            bytes.len() <= MAX_PACK && bytes.get(..8) == Some(MAGIC),
            "invalid prepared assets"
        );
        ensure!(bytes.len() >= 44, "short asset header");
        let digest = Sha256::digest(&bytes[40..]);
        ensure!(digest[..] == bytes[8..40], "asset checksum mismatch");
        let revision = format!("{digest:x}");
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
                    for x in 0..TILE {
                        let av = slice[x * 4 + 3];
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
            models: model_cache(),
            raw_models: Mutex::new(HashMap::new()),
            store: PackIndex::Dynamic(index),
            pixels: Cow::Owned(pixels.to_vec()),
            revision: Cow::Owned(revision),
            alpha: Cow::Owned(alpha),
        })
    }

    #[inline]
    pub fn uv(&self, tile: u16, uv: [f32; 2]) -> [f32; 2] {
        let t = tile as usize;
        let height = self.pixels.len() / (4 * WIDTH);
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
    ensure!(&header[..8] == MAGIC, "invalid prepared assets");
    Ok(header[8..].iter().map(|x| format!("{x:02x}")).collect())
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

fn collect_refs(doc: &serde_json::Value, field: &str, out: &mut BTreeSet<String>) {
    match doc {
        serde_json::Value::Object(obj) => {
            for (k, v) in obj {
                if k == field {
                    if let Some(s) = v.as_str().filter(|s| s.len() <= 512 && !s.starts_with('#')) {
                        out.insert(crate::model::namespace(s));
                    }
                } else {
                    collect_refs(v, field, out)
                }
            }
        }
        serde_json::Value::Array(a) => {
            for v in a {
                collect_refs(v, field, out)
            }
        }
        _ => {}
    }
}
/// Prepare a Minecraft Java client JAR or ZIP resource pack at its normal assets/ root.
pub fn prepare_assets(source: &Path, destination: &Path) -> Result<()> {
    let file = File::open(source)?;
    ensure!(
        file.metadata()?.len() <= 512 << 20,
        "asset archive exceeds 512 MiB"
    );
    let mut zip = ZipArchive::new(file)?;
    ensure!(zip.len() <= 100_000, "too many archive entries");
    let mut index = Index::default();
    let mut pixels = vec![255; WIDTH * TILE * 4];
    let mut tile = 1;
    let mut total = 0;
    let mut states = BTreeSet::new();
    let mut models = BTreeSet::new();
    let mut textures = BTreeSet::new();
    for name in zip.file_names() {
        let Some((ns, path)) = name.strip_prefix("assets/").and_then(|p| p.split_once('/')) else {
            continue;
        };
        ensure!(name.len() <= 1024, "oversized resource identifier");
        if let Some(p) = path
            .strip_prefix("blockstates/")
            .and_then(|s| s.strip_suffix(".json"))
        {
            states.insert(format!("{ns}:{p}"));
        } else if let Some(p) = path
            .strip_prefix("models/")
            .and_then(|s| s.strip_suffix(".json"))
            .filter(|s| s.starts_with("block/"))
        {
            models.insert(format!("{ns}:{p}"));
        } else if let Some(p) = path
            .strip_prefix("textures/")
            .and_then(|s| s.strip_suffix(".png"))
            .filter(|s| s.starts_with("block/"))
        {
            textures.insert(format!("{ns}:{p}"));
        }
    }
    for key in states {
        if let Some(buf) = resource(&mut zip, &key, "blockstates", "json", &mut total)? {
            let raw = String::from_utf8(buf)?;
            if let Ok(doc) = serde_json::from_str(&raw) {
                collect_refs(&doc, "model", &mut models)
            }
            index.states.insert(key, raw);
        }
    }
    while let Some(key) = models.pop_first() {
        if index.models.contains_key(&key) {
            continue;
        }
        if let Some(buf) = resource(&mut zip, &key, "models", "json", &mut total)? {
            let raw = String::from_utf8(buf)?;
            if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&raw) {
                if let Some(p) = doc["parent"].as_str().filter(|s| s.len() <= 512) {
                    models.insert(crate::model::namespace(p));
                }
                if let Some(map) = doc["textures"].as_object() {
                    for p in map
                        .values()
                        .filter_map(|x| x.as_str())
                        .filter(|s| s.len() <= 512 && !s.starts_with('#'))
                    {
                        textures.insert(crate::model::namespace(p));
                    }
                }
                collect_refs(&doc["elements"], "texture", &mut textures);
            }
            index.models.insert(key, raw);
        }
    }
    for key in textures {
        if let Some(buf) = resource(&mut zip, &key, "textures", "png", &mut total)? {
            ensure!(tile < MAX_TILES, "too many textures");
            let reader = || ImageReader::with_format(Cursor::new(&buf), image::ImageFormat::Png);
            let (w, h) = reader().into_dimensions()?;
            ensure!(
                w > 0
                    && h > 0
                    && w <= 2048
                    && h <= 8192
                    && u64::from(w) * u64::from(h) <= 4_194_304,
                "texture {key} exceeds pixel limit"
            );
            let img = reader().decode()?.to_rgba8();
            let frame = imageops::crop_imm(&img, 0, 0, w, h.min(w));
            let scaled = imageops::resize(&frame.to_image(), 16, 16, imageops::FilterType::Nearest);
            let base = (tile / PER_ROW) * WIDTH * TILE + (tile % PER_ROW) * TILE;
            pixels.resize((tile / PER_ROW + 1) * WIDTH * TILE * 4, 255);
            for y in 0..TILE {
                pixels[(base + y * WIDTH) * 4..(base + y * WIDTH + TILE) * 4]
                    .copy_from_slice(&scaled.as_raw()[y * 64..(y + 1) * 64]);
            }
            index.tiles.insert(key, tile as u16);
            tile += 1;
        }
    }
    ensure!(
        !index.states.is_empty() || !index.models.is_empty() || tile > 1,
        "archive contains no block assets"
    );
    let json = serde_json::to_vec(&index)?;
    ensure!(json.len() <= MAX_INDEX, "asset index exceeds limit");
    let dir = destination
        .parent()
        .filter(|x| !x.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(dir)?;
    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
    tmp.write_all(MAGIC)?;
    let len = (json.len() as u32).to_le_bytes();
    tmp.write_all(
        &Sha256::new()
            .chain_update(len)
            .chain_update(&json)
            .chain_update(&pixels)
            .finalize(),
    )?;
    tmp.write_all(&len)?;
    tmp.write_all(&json)?;
    tmp.write_all(&pixels)?;
    tmp.as_file().sync_all()?;
    tmp.persist(destination)?;
    Ok(())
}
