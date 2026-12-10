mod disk;
#[cfg(windows)]
mod windows_cache;

use anyhow::{anyhow, ensure, Result};
pub use litematic_core::SceneStats;
use litematic_core::{parse, Scene};
pub use litematic_render::{Camera, Image, Quality, FRAME_FILL};
use litematic_render::{Mesh, OrbitMesh, Renderer};
use std::{
    collections::HashMap,
    env,
    hash::Hash,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

pub const MAX_SIDE: u32 = 2048;
pub const MAX_INPUT: usize = litematic_core::MAX_COMPRESSED_BYTES;
const RENDER_VERSION: &str = concat!("isometric-8/", env!("CARGO_PKG_VERSION"));

pub fn asset_path() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA")
        .or_else(|| env::var_os("XDG_DATA_HOME"))
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
        .unwrap_or_else(env::temp_dir);
    base.join("LitematicPreview").join("assets.pack")
}

#[cfg(not(windows))]
fn default_cache() -> Option<PathBuf> {
    let base = env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))?;
    Some(base.join("LitematicPreview").join("images-v1"))
}

struct Cache<K: Hash + Eq + Clone, V> {
    values: HashMap<K, (Arc<V>, usize, u64)>,
    used: usize,
    limit: usize,
    tick: u64,
}

impl<K: Hash + Eq + Clone, V> Cache<K, V> {
    fn new(limit: usize) -> Self {
        Self {
            values: HashMap::new(),
            used: 0,
            limit,
            tick: 0,
        }
    }
    fn get(&mut self, key: &K) -> Option<Arc<V>> {
        let entry = self.values.get_mut(key)?;
        self.tick += 1;
        entry.2 = self.tick;
        Some(entry.0.clone())
    }
    fn put(&mut self, key: K, value: Arc<V>, bytes: usize) {
        if bytes > self.limit {
            return;
        }
        if let Some((_, size, _)) = self.values.remove(&key) {
            self.used -= size;
        }
        while self.used + bytes > self.limit || self.values.len() >= 128 {
            let Some(oldest) = self
                .values
                .iter()
                .min_by_key(|(_, (_, _, t))| *t)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some((_, size, _)) = self.values.remove(&oldest) {
                self.used -= size;
            }
        }
        self.tick += 1;
        self.values.insert(key, (value, bytes, self.tick));
        self.used += bytes;
    }
}

#[derive(Default)]
struct Queue {
    busy: bool,
    waiting: usize,
    previews: usize,
}
#[derive(Default)]
struct Gate {
    state: Mutex<Queue>,
    ready: Condvar,
}
struct Permit<'a>(&'a Gate);
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        self.0.state.lock().unwrap().busy = false;
        self.0.ready.notify_all();
    }
}
fn check(cancel: &AtomicBool) -> Result<()> {
    ensure!(!cancel.load(Ordering::Acquire), "render cancelled");
    Ok(())
}
impl Gate {
    fn enter(&self, priority: bool, cancel: &AtomicBool) -> Result<Permit<'_>> {
        let mut q = self.state.lock().unwrap();
        ensure!(q.waiting < 256, "render queue is full");
        q.waiting += 1;
        q.previews += usize::from(priority);
        while !cancel.load(Ordering::Acquire) && (q.busy || (!priority && q.previews != 0)) {
            q = self
                .ready
                .wait_timeout(q, Duration::from_millis(20))
                .unwrap()
                .0;
        }
        q.waiting -= 1;
        q.previews -= usize::from(priority);
        if cancel.load(Ordering::Acquire) {
            self.ready.notify_all();
            return Err(anyhow!("render cancelled"));
        }
        q.busy = true;
        Ok(Permit(self))
    }
}

#[derive(Default, Debug)]
pub struct Timings {
    pub lookup: Duration,
    pub parse: Duration,
    pub setup: Duration,
    pub mesh: Duration,
    pub render: Duration,
    pub total: Duration,
    pub hit: &'static str,
    pub adapter: String,
}
fn image_key_bytes(source: &[u8; 32], revision: &str, quality: Quality, size: u32) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    hash.update(source);
    hash.update(RENDER_VERSION.as_bytes());
    hash.update(b"/");
    hash.update(revision.as_bytes());
    hash.update(match quality {
        Quality::Fast => b"/Fast/",
        Quality::Detailed => b"/Detailed/",
    });
    let mut buf = [0u8; 10];
    let mut n = size;
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    hash.update(&buf[i..]);
    *hash.finalize().as_bytes()
}

fn key_hex(key: &[u8; 32]) -> String {
    blake3::Hash::from_bytes(*key).to_hex().to_string()
}

#[cfg(test)]
fn image_key(source: &[u8; 32], revision: &str, quality: Quality, size: u32) -> String {
    key_hex(&image_key_bytes(source, revision, quality, size))
}

struct Work {
    renderer: Option<(String, Arc<Renderer>)>,
    scenes: Cache<[u8; 32], Scene>,
    meshes: Cache<([u8; 32], String, Quality), Mesh>,
}
impl Default for Work {
    fn default() -> Self {
        Self {
            renderer: None,
            scenes: Cache::new(48 << 20),
            meshes: Cache::new(64 << 20),
        }
    }
}
impl Work {
    fn renderer(&mut self, path: Option<&Path>, revision: &str) -> Result<Arc<Renderer>> {
        if self.renderer.as_ref().map(|x| x.0.as_str()) != Some(revision) {
            let renderer = Renderer::with_assets(path).or_else(|err| {
                if path.is_some() {
                    Renderer::new()
                } else {
                    Err(err)
                }
            })?;
            self.renderer = Some((revision.to_owned(), Arc::new(renderer)));
        }
        Ok(self.renderer.as_ref().unwrap().1.clone())
    }

    fn scene(&mut self, bytes: &[u8], source: [u8; 32], cancel: &AtomicBool) -> Result<Arc<Scene>> {
        if let Some(scene) = self.scenes.get(&source) {
            return Ok(scene);
        }
        let scene = Arc::new(parse(bytes, cancel)?);
        self.scenes.put(source, scene.clone(), scene.size_bytes());
        Ok(scene)
    }
}

/// The renderer owns the exact atlas used to build this selection's mesh.
pub struct PreviewScene {
    gate: Arc<Gate>,
    renderer: Arc<Renderer>,
    mesh: OrbitMesh,
    stats: SceneStats,
}

impl PreviewScene {
    pub fn stats(&self) -> SceneStats {
        self.stats
    }

    pub fn frame(
        &self,
        camera: Camera,
        size: [u32; 2],
        quality: Quality,
        cancel: &AtomicBool,
    ) -> Result<Image> {
        let _permit = self.gate.enter(true, cancel)?;
        self.renderer
            .render_view(&self.mesh, camera, size, quality, cancel)
    }
}

pub struct Engine {
    gate: Arc<Gate>,
    work: Mutex<Work>,
    images: Mutex<Cache<[u8; 32], Image>>,
    assets: Option<PathBuf>,
    disk: Option<PathBuf>,
    readonly_disk: Option<PathBuf>,
}
impl Default for Engine {
    fn default() -> Self {
        #[cfg(windows)]
        let (primary, readonly) = windows_cache::directories();
        #[cfg(not(windows))]
        let (primary, readonly) = (default_cache(), None);
        Self {
            readonly_disk: readonly,
            ..Self::new(Some(asset_path()), primary)
        }
    }
}
impl Engine {
    pub fn new(assets: Option<PathBuf>, disk: Option<PathBuf>) -> Self {
        Self {
            gate: Arc::default(),
            work: Mutex::new(Work::default()),
            readonly_disk: None,
            images: Mutex::new(Cache::new(24 << 20)),
            assets,
            disk,
        }
    }
    fn disk_image(&self, key: &[u8; 32], size: u32) -> Option<Image> {
        if self.disk.is_none() && self.readonly_disk.is_none() {
            return None;
        }
        let hex = key_hex(key);
        self.disk
            .iter()
            .chain(self.readonly_disk.iter())
            .find_map(|dir| disk::read(dir, &hex, size))
    }

    pub fn global() -> &'static Self {
        static ENGINE: OnceLock<Engine> = OnceLock::new();
        ENGINE.get_or_init(Self::default)
    }

    fn lock_work(&self) -> std::sync::MutexGuard<'_, Work> {
        self.work.lock().unwrap_or_else(|err| {
            // An adapter panic is contained at the COM boundary. Recreate the
            // device and its dependent caches on the next request.
            let mut work = err.into_inner();
            *work = Work::default();
            self.work.clear_poison();
            work
        })
    }

    fn asset_config(&self) -> (Option<&Path>, String) {
        self.assets
            .as_deref()
            .and_then(|p| {
                litematic_render::asset_revision(p)
                    .ok()
                    .map(|id| (Some(p), id))
            })
            .unwrap_or_else(|| (None, litematic_render::DEFAULT_ASSET_REVISION.to_owned()))
    }

    pub fn prepare_preview(&self, bytes: &[u8], cancel: &AtomicBool) -> Result<PreviewScene> {
        ensure!(bytes.len() <= MAX_INPUT, "compressed input too large");
        let _permit = self.gate.enter(true, cancel)?;
        let mut work = self.lock_work();
        let scene = work.scene(bytes, *blake3::hash(bytes).as_bytes(), cancel)?;
        let (path, revision) = self.asset_config();
        let renderer = work.renderer(path, &revision)?;
        let mesh = renderer.orbit_mesh(&scene, cancel)?;
        Ok(PreviewScene {
            gate: self.gate.clone(),
            renderer,
            mesh,
            stats: scene.stats(),
        })
    }

    pub fn render(
        &self,
        bytes: &[u8],
        size: u32,
        quality: Quality,
        cancel: &AtomicBool,
    ) -> Result<Arc<Image>> {
        self.measured(bytes, size, quality, false, cancel)
            .map(|v| v.0)
    }
    pub fn quick(&self, bytes: &[u8], size: u32, cancel: &AtomicBool) -> Result<Arc<Image>> {
        self.measured(bytes, size, Quality::Fast, true, cancel)
            .map(|v| v.0)
    }
    pub fn measured(
        &self,
        bytes: &[u8],
        size: u32,
        quality: Quality,
        quick: bool,
        cancel: &AtomicBool,
    ) -> Result<(Arc<Image>, Timings)> {
        let start = Instant::now();
        ensure!(
            (1..=MAX_SIDE).contains(&size),
            "size must be 1..={MAX_SIDE}"
        );
        ensure!(bytes.len() <= MAX_INPUT, "compressed input too large");
        check(cancel)?;
        let source = *blake3::hash(bytes).as_bytes();
        let (path, revision) = self.asset_config();
        let key = image_key_bytes(&source, &revision, quality, size);
        let mut times = Timings::default();
        // Prevhost and the thumbnail surrogate may be different processes.
        // Probe common icon sizes (largest first) before queuing preview work behind a renderer.
        let sizes = [size, 768, 512, 256, 128, 96, 64, 48, 32];
        for (idx, &side) in if quick { &sizes[..] } else { &sizes[..1] }
            .iter()
            .enumerate()
        {
            let candidate = if idx == 0 {
                key
            } else {
                image_key_bytes(&source, &revision, quality, side)
            };
            let memory = self.images.lock().unwrap().get(&candidate);
            let hit = if let Some(img) = memory {
                Some((img, "memory image"))
            } else if quick {
                self.disk_image(&candidate, side)
                    .map(|img| (Arc::new(img), "disk image"))
            } else {
                None
            };
            if let Some((img, kind)) = hit {
                times.hit = kind;
                times.lookup = start.elapsed();
                times.total = times.lookup;
                return Ok((img, times));
            }
        }
        let _permit = self
            .gate
            .enter(quick || quality == Quality::Detailed, cancel)?;
        let mut work = self.lock_work();
        if let Some(img) = self.images.lock().unwrap().get(&key) {
            times.hit = "memory image";
            times.lookup = start.elapsed();
            times.total = times.lookup;
            return Ok((img, times));
        }
        if let Some(img) = self.disk_image(&key, size) {
            let img = Arc::new(img);
            self.images
                .lock()
                .unwrap()
                .put(key, img.clone(), img.rgba.len());
            times.hit = "disk image";
            times.lookup = start.elapsed();
            times.total = times.lookup;
            return Ok((img, times));
        }
        times.lookup = start.elapsed();
        let t = Instant::now();
        let scene = if !quick {
            work.scene(bytes, source, cancel)?
        } else if let Some(scene) = work.scenes.get(&source) {
            scene
        } else {
            match litematic_core::parse_quick(bytes, cancel)? {
                litematic_core::Quick::Preview(p) => {
                    times.parse = t.elapsed();
                    times.hit = "embedded";
                    times.total = start.elapsed();
                    return Ok((
                        Arc::new(Image {
                            width: p.width,
                            height: p.height,
                            rgba: p.rgba,
                        }),
                        times,
                    ));
                }
                litematic_core::Quick::Scene(scene) => {
                    let scene = Arc::new(scene);
                    work.scenes.put(source, scene.clone(), scene.size_bytes());
                    scene
                }
            }
        };
        times.parse = t.elapsed();
        check(cancel)?;
        if quick {
            if let Some(p) = &scene.preview {
                times.hit = "embedded";
                times.total = start.elapsed();
                return Ok((
                    Arc::new(Image {
                        width: p.width,
                        height: p.height,
                        rgba: p.rgba.clone(),
                    }),
                    times,
                ));
            }
        }
        let t = Instant::now();
        let renderer = work.renderer(path, &revision)?;
        let actual = renderer.asset_revision().to_owned();
        times.setup = t.elapsed();
        let t = Instant::now();
        let mesh_key = (source, actual.clone(), quality);
        let mesh = match work.meshes.get(&mesh_key) {
            Some(mesh) => {
                times.hit = "mesh";
                mesh
            }
            None => {
                let mesh = Arc::new(renderer.mesh(&scene, quality, cancel)?);
                work.meshes.put(mesh_key, mesh.clone(), mesh.size_bytes());
                times.hit = "rendered";
                mesh
            }
        };
        times.mesh = t.elapsed();
        check(cancel)?;
        let t = Instant::now();
        let image = Arc::new(renderer.render(&mesh, size, quality, cancel)?);
        times.render = t.elapsed();
        times.adapter = renderer.adapter_name().to_owned();
        check(cancel)?;
        if actual == revision {
            self.images
                .lock()
                .unwrap()
                .put(key, image.clone(), image.rgba.len());
            if let Some(dir) = &self.disk {
                let _ = disk::write(dir, &key_hex(&key), &image);
            }
        }
        times.total = start.elapsed();
        Ok((image, times))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn cancelled_preview_yields_its_queue_slot() {
        let gate = Gate::default();
        let active = AtomicBool::new(false);
        let stop = AtomicBool::new(false);
        let first = gate.enter(false, &active).unwrap();
        thread::scope(|s| {
            let waiting = s.spawn(|| gate.enter(true, &stop).is_err());
            while gate.state.lock().unwrap().previews == 0 {
                thread::yield_now();
            }
            stop.store(true, Ordering::Release);
            assert!(waiting.join().unwrap());
        });
        drop(first);
        assert!(gate.enter(false, &active).is_ok());
    }

    #[test]
    fn waiting_preview_runs_before_next_thumbnail() {
        let gate = Gate::default();
        let stop = AtomicBool::new(false);
        let first = gate.enter(false, &stop).unwrap();
        let order = Mutex::new(Vec::new());
        thread::scope(|s| {
            for priority in [false, true] {
                let order = &order;
                let gate = &gate;
                let stop = &stop;
                s.spawn(move || {
                    let _permit = gate.enter(priority, stop).unwrap();
                    order.lock().unwrap().push(priority);
                });
            }
            while gate.state.lock().unwrap().waiting != 2 {
                thread::yield_now();
            }
            drop(first);
        });
        assert_eq!(order.into_inner().unwrap(), [true, false]);
    }

    #[test]
    fn quick_reuses_another_surrogates_smaller_icon() {
        let dir = tempfile::tempdir().unwrap();
        let bytes = b"existing source revision";
        let key = image_key(
            blake3::hash(bytes).as_bytes(),
            litematic_render::DEFAULT_ASSET_REVISION,
            Quality::Fast,
            96,
        );
        let image = Image {
            width: 96,
            height: 96,
            rgba: vec![42; 96 * 96 * 4],
        };
        disk::write(dir.path(), &key, &image).unwrap();
        let engine = Engine::new(None, Some(dir.path().to_owned()));
        let (hit, t) = engine
            .measured(bytes, 256, Quality::Fast, true, &AtomicBool::new(false))
            .unwrap();
        assert_eq!((hit.width, hit.height, t.hit), (96, 96, "disk image"));
        assert_eq!(hit.rgba, image.rgba);
    }

    #[test]
    fn disk_cache_rejects_corrupt_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let key = "0".repeat(64);
        let image = Image {
            width: 1,
            height: 1,
            rgba: vec![255, 0, 33, 42],
        };
        disk::write(dir.path(), &key, &image).unwrap();
        assert_eq!(disk::read(dir.path(), &key, 1).unwrap().rgba, image.rgba);
        assert!(disk::read(dir.path(), &key, 2).is_none());
        std::fs::write(dir.path().join(format!("{key}.rgba")), [0u8; 36]).unwrap();
        assert!(disk::read(dir.path(), &key, 1).is_none());
    }
}
