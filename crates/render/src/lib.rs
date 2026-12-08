//! Isometric offscreen rendering shared by the CLI and Explorer handlers.
mod assets;
mod gpu;
mod mesh;
mod model;
mod raster;
use anyhow::{ensure, Result};
pub use assets::asset_revision;
#[cfg(feature = "prepare-assets")]
pub use assets::prepare_assets;
use assets::Assets;
use litematic_core::Scene;
pub use mesh::Mesh;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        OnceLock,
    },
};

/// Content identity for cache lookup before creating the device or loading models.
pub const DEFAULT_ASSET_REVISION: &str = env!("LITEMATIC_DEFAULT_REVISION");
/// Fit the longest projected dimension with a 1/64 inset on each limiting edge.
pub const FRAME_FILL: f32 = 31. / 32.;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Quality {
    Fast,
    Detailed,
}
#[derive(Clone, Debug)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct Renderer {
    assets: Assets,
    gpu: Option<gpu::Gpu>,
    pool: OnceLock<raster::WorkerPool>,
    adapter: String,
    gpu_failed: AtomicBool,
}
impl Renderer {
    pub fn new() -> Result<Self> {
        Self::with_assets(None)
    }
    pub fn with_assets(path: Option<&Path>) -> Result<Self> {
        let assets = match path {
            Some(p) => Assets::read(p)?,
            None => Assets::default_pack()?,
        };
        let gpu = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pollster::block_on(gpu::Gpu::new_preferred(&assets))
        }))
        .unwrap_or_else(|_| Err(anyhow::anyhow!("graphics backend initialization failed")));
        let adapter = gpu
            .as_ref()
            .map(|g| g.name.clone())
            .unwrap_or_else(|e| format!("CPU rasterizer ({e})"));
        Ok(Self {
            assets,
            gpu: gpu.ok(),
            pool: OnceLock::new(),
            adapter,
            gpu_failed: AtomicBool::new(false),
        })
    }
    pub fn adapter_name(&self) -> &str {
        if self.gpu_failed.load(Ordering::Relaxed) {
            "CPU rasterizer (graphics readback failed)"
        } else {
            &self.adapter
        }
    }
    pub fn asset_revision(&self) -> &str {
        &self.assets.revision
    }
    pub fn mesh(&self, scene: &Scene, quality: Quality, cancel: &AtomicBool) -> Result<Mesh> {
        mesh::build(scene, &self.assets, quality, cancel)
    }
    pub fn render(
        &self,
        mesh: &Mesh,
        size: u32,
        quality: Quality,
        cancel: &AtomicBool,
    ) -> Result<Image> {
        ensure!((1..=2048).contains(&size), "render size must be 1..=2048");
        check(cancel)?;
        let scale = if quality == Quality::Detailed && size <= 1024 {
            2
        } else {
            1
        };
        let hardware = self
            .gpu
            .as_ref()
            .filter(|_| !self.gpu_failed.load(Ordering::Relaxed));
        let pixels = hardware.and_then(|gpu| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                gpu.draw_resolved(mesh, size, scale)
            })) {
                Ok(Ok(pixels)) => Some(pixels),
                _ => {
                    self.gpu_failed.store(true, Ordering::Relaxed);
                    None
                }
            }
        });
        let rgba = match pixels {
            Some(pixels) => pixels,
            None => {
                check(cancel)?;
                raster::draw_resolved(mesh, &self.assets, &self.pool, size, scale, cancel)?
            }
        };
        check(cancel)?;
        Ok(Image {
            width: size,
            height: size,
            rgba,
        })
    }
}
fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "render cancelled");
    Ok(())
}

#[cfg(test)]
mod tests;
