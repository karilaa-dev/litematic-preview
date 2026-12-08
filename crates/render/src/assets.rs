//! A prepared pack contains only model/state JSON and a compact, fixed-tile RGBA atlas.
//! No archive paths are extracted into the filesystem.
use anyhow::{ensure, Context, Result};
use image::{imageops, ImageReader};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::{Cursor, Read, Write},
    path::Path,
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
type Models = std::sync::Mutex<
    lru::LruCache<litematic_core::BlockState, std::sync::Arc<crate::model::Model>>,
>;
fn model_cache() -> Models {
    Models::new(lru::LruCache::new(
        std::num::NonZeroUsize::new(256).unwrap(),
    ))
}
pub(crate) struct Assets {
    pub models: Models,
    pub index: Index,
    pub pixels: Vec<u8>,
    pub revision: String,
    pub alpha: Vec<Alpha>,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Alpha {
    Solid,
    Cutout,
    Blend,
}

impl Assets {
    pub fn default_pack() -> Result<Self> {
        #[cfg(litematic_embedded_assets)]
        {
            Self::decode(include_bytes!(concat!(env!("OUT_DIR"), "/default.pack")))
        }
        #[cfg(not(litematic_embedded_assets))]
        {
            Ok(Self::fallback())
        }
    }

    #[cfg(any(test, not(litematic_embedded_assets)))]
    pub fn fallback() -> Self {
        Self {
            models: model_cache(),
            index: Index::default(),
            pixels: vec![255; WIDTH * TILE * 4],
            revision: "builtin-1".into(),
            alpha: vec![Alpha::Solid; PER_ROW],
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
        let mut alpha = vec![Alpha::Solid; count];
        for (i, p) in pixels.as_chunks::<4>().0.iter().enumerate() {
            let a = &mut alpha[(i / WIDTH / TILE) * PER_ROW + (i % WIDTH / TILE)];
            if p[3] != 0 && p[3] != 255 {
                *a = Alpha::Blend;
            } else if p[3] == 0 && *a == Alpha::Solid {
                *a = Alpha::Cutout;
            }
        }
        Ok(Self {
            models: model_cache(),
            index,
            pixels: pixels.to_vec(),
            revision,
            alpha,
        })
    }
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
