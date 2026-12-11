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
const RENDER_VERSION: &str = concat!("isometric-9/", env!("CARGO_PKG_VERSION"));

/// Where `prepare-assets` writes the override pack by default.
pub fn asset_path() -> PathBuf {
    user_asset_path()
        .unwrap_or_else(|| env::temp_dir().join("LitematicPreview").join("assets.pack"))
}

/// The override pack in the user's own data directory, if there is one.
fn user_asset_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let base =
        windows_cache::local_app_data().or_else(|| env::var_os("LOCALAPPDATA").map(PathBuf::from));
    #[cfg(not(windows))]
    let base = env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")));
    Some(base?.join("LitematicPreview").join("assets.pack"))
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
    renderer: Option<Arc<Renderer>>,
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
    /// A renderer for `revision`, or the built-in assets when the override at
    /// `path` does not load. The cached renderer is identified by the assets it
    /// actually holds, so a repaired override with the same header is retried.
    fn renderer(&mut self, path: Option<&Path>, revision: &str) -> Result<Arc<Renderer>> {
        if let Some(current) = self
            .renderer
            .as_ref()
            .filter(|r| r.asset_revision() == revision)
        {
            return Ok(current.clone());
        }
        let renderer = match Renderer::with_assets(path) {
            Ok(renderer) => renderer,
            Err(_) if path.is_some() => {
                let builtin = litematic_render::DEFAULT_ASSET_REVISION;
                if let Some(current) = self
                    .renderer
                    .as_ref()
                    .filter(|r| r.asset_revision() == builtin)
                {
                    return Ok(current.clone());
                }
                Renderer::new()?
            }
            Err(err) => return Err(err),
        };
        let renderer = Arc::new(renderer);
        self.renderer = Some(renderer.clone());
        Ok(renderer)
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

/// Slider positions for a sliced preview, each in `0..=1`; `1` keeps the
/// whole build. `top` keeps layers from the bottom up. `side` keeps layers
/// from the screen's left edge along the horizontal axis closest to the
/// screen's rightward direction ([`Camera::screen_right_axis`]).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Slice {
    pub top: f32,
    pub side: f32,
}

impl Default for Slice {
    fn default() -> Self {
        Self { top: 1., side: 1. }
    }
}

/// An inclusive world-space box of blocks to keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Clip {
    pub min: [i32; 3],
    pub max: [i32; 3],
}

/// Layers, of `n`, that a slider at `t` keeps: at least one unless `n` is 0.
pub fn kept_layers(n: u32, t: f32) -> u32 {
    if n <= 1 {
        return n;
    }
    let t = if t.is_nan() { 1. } else { t.clamp(0., 1.) };
    1 + (t * (n - 1) as f32).round() as u32
}

impl Slice {
    /// Layers along the [`Slice::top`] and [`Slice::side`] axes of a build
    /// spanning `bounds`, as seen from `camera`.
    pub fn layers(bounds: ([i32; 3], [i32; 3]), camera: Camera) -> [u32; 2] {
        let (min, max) = bounds;
        let n = |i: usize| {
            (i64::from(max[i]) - i64::from(min[i]) + 1).clamp(0, i64::from(u32::MAX)) as u32
        };
        [n(1), n(camera.screen_right_axis().0)]
    }

    /// The blocks of a build spanning `bounds` that stay visible, or `None`
    /// when the sliders keep all of them.
    pub fn clip(self, bounds: ([i32; 3], [i32; 3]), camera: Camera) -> Option<Clip> {
        let (mut min, mut max) = bounds;
        let [ny, nh] = Self::layers(bounds, camera);
        let (axis, rightward) = camera.screen_right_axis();
        let (top, side) = (kept_layers(ny, self.top), kept_layers(nh, self.side));
        if top == ny && side == nh {
            return None;
        }
        // Layer counts fit i32 offsets because they span i32 bounds.
        max[1] = (i64::from(min[1]) + i64::from(top) - 1) as i32;
        if rightward {
            max[axis] = (i64::from(min[axis]) + i64::from(side) - 1) as i32;
        } else {
            min[axis] = (i64::from(max[axis]) - i64::from(side) + 1) as i32;
        }
        Some(Clip { min, max })
    }
}

/// The renderer owns the exact atlas used to build this selection's mesh.
pub struct PreviewScene {
    gate: Arc<Gate>,
    renderer: Arc<Renderer>,
    scene: Arc<Scene>,
    mesh: Arc<OrbitMesh>,
    bounds: Option<([i32; 3], [i32; 3])>,
    stats: SceneStats,
    /// The most recent slice's mesh. Dragging a slider rebuilds it per layer.
    sliced: Mutex<Option<(Clip, Arc<OrbitMesh>)>>,
}

impl PreviewScene {
    pub fn stats(&self) -> SceneStats {
        self.stats
    }

    /// The inclusive world-space box around every region.
    pub fn bounds(&self) -> Option<([i32; 3], [i32; 3])> {
        self.bounds
    }

    pub fn frame(
        &self,
        camera: Camera,
        size: [u32; 2],
        quality: Quality,
        slice: Slice,
        cancel: &AtomicBool,
    ) -> Result<Image> {
        let _permit = self.gate.enter(true, cancel)?;
        let mesh = match self.bounds.and_then(|b| slice.clip(b, camera)) {
            Some(clip) => self.sliced_mesh(clip, cancel)?,
            None => self.mesh.clone(),
        };
        self.renderer
            .render_view(&mesh, camera, size, quality, cancel)
    }

    fn sliced_mesh(&self, clip: Clip, cancel: &AtomicBool) -> Result<Arc<OrbitMesh>> {
        let mut sliced = self.sliced.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, mesh)) = sliced.as_ref().filter(|(c, _)| *c == clip) {
            return Ok(mesh.clone());
        }
        // Release the previous slice before building the next one.
        *sliced = None;
        let part = self.scene.clipped(clip.min, clip.max, cancel)?;
        let mesh = Arc::new(self.renderer.orbit_mesh_framed(&part, &self.mesh, cancel)?);
        *sliced = Some((clip, mesh.clone()));
        Ok(mesh)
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
            // Never probe a shared temporary directory for assets to trust.
            ..Self::new(user_asset_path(), primary)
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
        let stats = scene.stats_cancellable(cancel)?;
        Ok(PreviewScene {
            gate: self.gate.clone(),
            renderer,
            bounds: scene.bounds(),
            scene,
            mesh: Arc::new(mesh),
            stats,
            sliced: Mutex::new(None),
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
        // File the image under the assets that drew it, never under an
        // override pack that failed to load.
        let key = if actual == revision {
            key
        } else {
            image_key_bytes(&source, &actual, quality, size)
        };
        self.images
            .lock()
            .unwrap()
            .put(key, image.clone(), image.rgba.len());
        if let Some(dir) = &self.disk {
            let _ = disk::write(dir, &key_hex(&key), &image);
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
    fn slices_keep_layers_from_the_bottom_and_the_screen_left() {
        assert_eq!(kept_layers(0, 0.5), 0);
        assert_eq!(kept_layers(1, 0.), 1);
        assert_eq!(kept_layers(5, 0.), 1);
        assert_eq!(kept_layers(5, 0.5), 3);
        assert_eq!(kept_layers(5, 1.), 5);
        assert_eq!(kept_layers(5, f32::NAN), 5);
        let bounds = ([-2, 10, 3], [5, 19, 6]);
        let home = Camera::default();
        assert_eq!(Slice::layers(bounds, home), [10, 8]);
        assert_eq!(Slice::default().clip(bounds, home), None);
        // The default view's screen-right is +X.
        let top = Slice { top: 0., side: 1. };
        assert_eq!(
            top.clip(bounds, home),
            Some(Clip {
                min: [-2, 10, 3],
                max: [5, 10, 6]
            })
        );
        let side = Slice { top: 1., side: 0.5 };
        assert_eq!(
            side.clip(bounds, home),
            Some(Clip {
                min: [-2, 10, 3],
                max: [2, 19, 6]
            })
        );
        // Turned a half circle, screen-right is -X: keep the high-X end.
        let mut back = home;
        back.orbit(std::f32::consts::PI / 0.008, 0.);
        assert_eq!(back.screen_right_axis(), (0, false));
        assert_eq!(
            side.clip(bounds, back).map(|c| (c.min[0], c.max[0])),
            Some((1, 5))
        );
        // Looking down the X axis puts -Z across the screen.
        let mut along_x = home;
        along_x.orbit(-std::f32::consts::FRAC_PI_4 / 0.008, 0.);
        assert_eq!(along_x.screen_right_axis(), (2, false));
        assert_eq!(Slice::layers(bounds, along_x), [10, 4]);
        assert_eq!(
            side.clip(bounds, along_x).map(|c| (c.min[2], c.max[2])),
            Some((4, 6))
        );
    }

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

    /// A gzipped Litematica file holding one stone block.
    fn one_stone() -> Vec<u8> {
        use flate2::{write::GzEncoder, Compression};
        use std::io::Write;
        fn name(out: &mut Vec<u8>, tag: u8, s: &str) {
            out.push(tag);
            out.extend_from_slice(&(s.len() as u16).to_be_bytes());
            out.extend_from_slice(s.as_bytes());
        }
        fn int(out: &mut Vec<u8>, key: &str, v: i32) {
            name(out, 3, key);
            out.extend_from_slice(&v.to_be_bytes());
        }
        let mut nbt = vec![10, 0, 0];
        int(&mut nbt, "Version", 6);
        int(&mut nbt, "MinecraftDataVersion", 3700);
        name(&mut nbt, 10, "Regions");
        name(&mut nbt, 10, "R");
        for key in ["Position", "Size"] {
            name(&mut nbt, 10, key);
            for axis in ["x", "y", "z"] {
                int(&mut nbt, axis, i32::from(key == "Size"));
            }
            nbt.push(0);
        }
        name(&mut nbt, 9, "BlockStatePalette");
        nbt.push(10);
        nbt.extend_from_slice(&2i32.to_be_bytes());
        for block in ["minecraft:air", "minecraft:stone"] {
            name(&mut nbt, 8, "Name");
            nbt.extend_from_slice(&(block.len() as u16).to_be_bytes());
            nbt.extend_from_slice(block.as_bytes());
            nbt.push(0);
        }
        name(&mut nbt, 12, "BlockStates");
        nbt.extend_from_slice(&1i32.to_be_bytes());
        nbt.extend_from_slice(&1i64.to_be_bytes());
        nbt.extend_from_slice(&[0, 0, 0]);
        let mut gz = GzEncoder::new(Vec::new(), Compression::fast());
        gz.write_all(&nbt).unwrap();
        gz.finish().unwrap()
    }

    /// Prepare a pack whose stone texture is solid red.
    fn red_stone_pack(dir: &Path) -> Vec<u8> {
        use std::io::Write;
        let mut tile = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut tile, 16, 16);
            enc.set_color(png::ColorType::Rgba);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer
                .write_image_data(&[255, 0, 0, 255].repeat(256))
                .unwrap();
        }
        let source = dir.join("pack.zip");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&source).unwrap());
        zip.start_file(
            "assets/minecraft/textures/block/stone.png",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        zip.write_all(&tile).unwrap();
        zip.finish().unwrap();
        let pack = dir.join("built.pack");
        litematic_render::prepare_assets(&source, &pack).unwrap();
        std::fs::read(pack).unwrap()
    }

    #[test]
    fn failed_override_is_retried_and_never_caches_under_its_revision() {
        let dir = tempfile::tempdir().unwrap();
        let good = red_stone_pack(dir.path());
        let pack = dir.path().join("assets.pack");
        let mut corrupt = good.clone();
        *corrupt.last_mut().unwrap() ^= 1;
        std::fs::write(&pack, &corrupt).unwrap();
        let header = litematic_render::asset_revision(&pack).unwrap();
        let cache = dir.path().join("images");
        let engine = Engine::new(Some(pack.clone()), Some(cache.clone()));
        let bytes = one_stone();
        let source = blake3::hash(&bytes);
        let run = AtomicBool::new(false);
        let builtin = litematic_render::DEFAULT_ASSET_REVISION;
        let loaded = |engine: &Engine| {
            let work = engine.lock_work();
            work.renderer.as_ref().unwrap().asset_revision().to_owned()
        };

        let fallback = engine.render(&bytes, 32, Quality::Fast, &run).unwrap();
        assert_eq!(loaded(&engine), builtin);
        let failed_key = image_key_bytes(source.as_bytes(), &header, Quality::Fast, 32);
        let builtin_key = image_key_bytes(source.as_bytes(), builtin, Quality::Fast, 32);
        assert!(engine.images.lock().unwrap().get(&failed_key).is_none());
        assert!(engine.images.lock().unwrap().get(&builtin_key).is_some());
        assert!(disk::read(&cache, &key_hex(&failed_key), 32).is_none());

        // Repairing the body keeps the same header revision.
        std::fs::write(&pack, &good).unwrap();
        assert_eq!(litematic_render::asset_revision(&pack).unwrap(), header);
        let repaired = engine.render(&bytes, 32, Quality::Fast, &run).unwrap();
        assert_eq!(loaded(&engine), header);
        assert_ne!(repaired.rgba, fallback.rgba);
        assert!(repaired
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|p| p[3] > 0 && p[0] > 100 && p[1] < 60 && p[2] < 60));
        assert!(engine.images.lock().unwrap().get(&failed_key).is_some());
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
