mod disk;

use anyhow::{anyhow, ensure, Result};
use litematic_core::{parse, Scene};
pub use litematic_render::{Image, Quality};
use litematic_render::{Mesh, Renderer};
use lru::LruCache;
use std::{
    env,
    hash::Hash,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

pub const MAX_SIDE: u32 = 2048;
pub const MAX_INPUT: usize = 32 << 20;
const RENDER_VERSION: &str = concat!("isometric-1/", env!("CARGO_PKG_VERSION"));

pub fn asset_path() -> PathBuf {
    let base = env::var_os("LOCALAPPDATA")
        .or_else(|| env::var_os("XDG_DATA_HOME"))
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
        .unwrap_or_else(env::temp_dir);
    base.join("LitematicPreview").join("assets.pack")
}

fn default_cache() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let local = PathBuf::from(env::var_os("LOCALAPPDATA")?);
        Some(
            local
                .parent()?
                .join("LocalLow")
                .join("LitematicPreview")
                .join("images-v1"),
        )
    }
    #[cfg(not(windows))]
    {
        let base = env::var_os("XDG_CACHE_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".cache")))?;
        Some(base.join("LitematicPreview").join("images-v1"))
    }
}

struct Cache<K: Hash + Eq, V> {
    values: LruCache<K, (Arc<V>, usize)>,
    used: usize,
    limit: usize,
}

impl<K: Hash + Eq, V> Cache<K, V> {
    fn new(limit: usize) -> Self {
        Self {
            values: LruCache::unbounded(),
            used: 0,
            limit,
        }
    }
    fn get(&mut self, key: &K) -> Option<Arc<V>> {
        self.values.get(key).map(|(v, _)| v.clone())
    }
    fn put(&mut self, key: K, value: Arc<V>, bytes: usize) {
        if bytes > self.limit {
            return;
        }
        if let Some((_, size)) = self.values.pop(&key) {
            self.used -= size;
        }
        while self.used + bytes > self.limit || self.values.len() >= 128 {
            if let Some((_, (_, size))) = self.values.pop_lru() {
                self.used -= size;
            } else {
                break;
            }
        }
        self.values.put(key, (value, bytes));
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
        ensure!(q.waiting < 32, "render queue is full");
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
struct Work {
    renderer: Option<(String, Renderer)>,
    scenes: Cache<[u8; 32], Scene>,
    meshes: Cache<([u8; 32], String, Quality), Mesh>,
}
pub struct Engine {
    gate: Gate,
    work: Mutex<Work>,
    images: Mutex<Cache<String, Image>>,
    assets: Option<PathBuf>,
    disk: Option<PathBuf>,
}
impl Default for Engine {
    fn default() -> Self {
        Self::new(Some(asset_path()), default_cache())
    }
}
impl Engine {
    pub fn new(assets: Option<PathBuf>, disk: Option<PathBuf>) -> Self {
        Self {
            gate: Gate::default(),
            work: Mutex::new(Work {
                renderer: None,
                scenes: Cache::new(48 << 20),
                meshes: Cache::new(64 << 20),
            }),
            images: Mutex::new(Cache::new(24 << 20)),
            assets,
            disk,
        }
    }
    pub fn global() -> &'static Self {
        static ENGINE: OnceLock<Engine> = OnceLock::new();
        ENGINE.get_or_init(Self::default)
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
        let (mut path, mut revision) = (None, String::from("builtin-1"));
        if let Some(p) = &self.assets {
            if let Ok(id) = litematic_render::asset_revision(p) {
                path = Some(p.as_path());
                revision = id;
            }
        }
        let mut hash = blake3::Hasher::new();
        hash.update(&source);
        hash.update(format!("{RENDER_VERSION}/{revision}/{quality:?}/{size}").as_bytes());
        let key = hash.finalize().to_hex().to_string();
        let mut times = Timings::default();
        if let Some(img) = self.images.lock().unwrap().get(&key) {
            times.hit = "memory image";
            times.lookup = start.elapsed();
            times.total = times.lookup;
            return Ok((img, times));
        }
        let _permit = self
            .gate
            .enter(quick || quality == Quality::Detailed, cancel)?;
        let mut work = self
            .work
            .lock()
            .map_err(|_| anyhow!("render engine failed"))?;
        if let Some(img) = self.images.lock().unwrap().get(&key) {
            times.hit = "memory image";
            times.lookup = start.elapsed();
            times.total = times.lookup;
            return Ok((img, times));
        }
        if let Some(img) = self.disk.as_ref().and_then(|d| disk::read(d, &key, size)) {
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
        let scene = match work.scenes.get(&source) {
            Some(scene) => scene,
            None => {
                let scene = Arc::new(parse(bytes, cancel)?);
                work.scenes.put(source, scene.clone(), scene.size_bytes());
                scene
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
        if work.renderer.as_ref().map(|x| &x.0) != Some(&revision) {
            let renderer = Renderer::with_assets(path).or_else(|e| {
                if path.is_none() {
                    return Err(e);
                }
                Renderer::new()
            })?;
            // Capture the validated identity. A replaced or corrupt pack must never
            // populate an image entry under a different pack's revision.
            work.renderer = Some((revision.clone(), renderer));
        }
        let renderer = &work.renderer.as_ref().unwrap().1;
        let actual = renderer.asset_revision().to_owned();
        times.adapter = renderer.adapter_name().to_owned();
        times.setup = t.elapsed();
        let t = Instant::now();
        let mesh_key = (source, actual.clone(), quality);
        let mesh = match work.meshes.get(&mesh_key) {
            Some(mesh) => {
                times.hit = "mesh";
                mesh
            }
            None => {
                let mesh = Arc::new(
                    work.renderer
                        .as_ref()
                        .unwrap()
                        .1
                        .mesh(&scene, quality, cancel)?,
                );
                work.meshes.put(mesh_key, mesh.clone(), mesh.size_bytes());
                times.hit = "rendered";
                mesh
            }
        };
        times.mesh = t.elapsed();
        check(cancel)?;
        let t = Instant::now();
        let image = Arc::new(
            work.renderer
                .as_ref()
                .unwrap()
                .1
                .render(&mesh, size, quality, cancel)?,
        );
        times.render = t.elapsed();
        check(cancel)?;
        if actual == revision {
            self.images
                .lock()
                .unwrap()
                .put(key.clone(), image.clone(), image.rgba.len());
            if let Some(dir) = &self.disk {
                let _ = disk::write(dir, &key, &image);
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
