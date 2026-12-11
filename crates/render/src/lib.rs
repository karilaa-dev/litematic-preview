//! Isometric offscreen rendering shared by the CLI and Explorer handlers.
mod assets;
mod camera;
pub use camera::{Camera, OrbitMesh};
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
        self.draw(mesh, None, [size; 2], quality, cancel)
    }

    pub fn orbit_mesh(&self, scene: &Scene, cancel: &AtomicBool) -> Result<OrbitMesh> {
        OrbitMesh::new(
            mesh::build_mesh(scene, &self.assets, mesh::MeshMode::Orbit, cancel)?,
            cancel,
        )
    }

    /// An orbit mesh of a part of a build (such as a [`Scene::clipped`] copy)
    /// framed like `frame`, the mesh of the whole build.
    pub fn orbit_mesh_framed(
        &self,
        scene: &Scene,
        frame: &OrbitMesh,
        cancel: &AtomicBool,
    ) -> Result<OrbitMesh> {
        let mut mesh = mesh::build_mesh(scene, &self.assets, mesh::MeshMode::Orbit, cancel)?;
        // Move the slice into the whole mesh's coordinates, where its blocks sit.
        let shift = (mesh.origin - frame.mesh.origin).as_vec3();
        for v in &mut mesh.vertices {
            v.p = (glam::Vec3::from(v.p) + shift).to_array();
        }
        mesh.origin = frame.mesh.origin;
        Ok(OrbitMesh::new(mesh, cancel)?.reframe(frame))
    }

    pub fn render_view(
        &self,
        scene: &OrbitMesh,
        camera: Camera,
        size: [u32; 2],
        quality: Quality,
        cancel: &AtomicBool,
    ) -> Result<Image> {
        check(cancel)?;
        ensure!(
            size.iter().all(|n| (1..=2048).contains(n)),
            "invalid viewport"
        );
        let view = scene.project(camera, size);
        self.draw(&scene.mesh, Some(&view), size, quality, cancel)
    }

    fn draw(
        &self,
        mesh: &Mesh,
        view: Option<&camera::Projection>,
        size: [u32; 2],
        quality: Quality,
        cancel: &AtomicBool,
    ) -> Result<Image> {
        ensure!(
            size.iter().all(|n| (1..=2048).contains(n)),
            "render dimensions must be 1..=2048"
        );
        check(cancel)?;
        let hardware = self
            .gpu
            .as_ref()
            .filter(|_| !self.gpu_failed.load(Ordering::Relaxed));
        let max_tex_dim = hardware.map_or(4096, |g| g.max_tex_dim);
        // Keep 2x2 SSAA active for tall/high-DPI preview panes (e.g. 700x1400)
        // as long as total pixel area and render-target dimensions fit.
        let area = u64::from(size[0]) * u64::from(size[1]);
        let scale = if quality == Quality::Detailed
            && area <= 1_500_000
            && size[0].max(size[1]).saturating_mul(2) <= max_tex_dim
        {
            2
        } else {
            1
        };
        let pixels = hardware.and_then(|gpu| {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                gpu.draw_resolved(mesh, view, size, scale)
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
                raster::draw_resolved_view(
                    mesh,
                    view,
                    &self.assets,
                    &self.pool,
                    size,
                    scale,
                    cancel,
                )?
            }
        };
        check(cancel)?;
        Ok(Image {
            width: size[0],
            height: size[1],
            rgba,
        })
    }
}
/// Whether two paths name the same existing file, through symbolic links,
/// hard links, or differently spelled paths. Missing files are never the same.
pub fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) if x == y => true,
        (Ok(_), Ok(_)) => file_identity(a).is_some_and(|id| file_identity(b) == Some(id)),
        _ => false,
    }
}

#[cfg(unix)]
fn file_identity(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_identity(path: &Path) -> Option<(u32, u32, u32)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let file = std::fs::File::open(path).ok()?;
    // SAFETY: the handle stays open for the call and `info` is a valid out pointer.
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
    (ok != 0).then_some((
        info.dwVolumeSerialNumber,
        info.nFileIndexHigh,
        info.nFileIndexLow,
    ))
}

#[cfg(not(any(unix, windows)))]
fn file_identity(_: &Path) -> Option<()> {
    None
}

fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Relaxed), "render cancelled");
    Ok(())
}

#[cfg(test)]
mod tests;
