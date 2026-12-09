use crate::{
    assets::{Alpha, Assets},
    check,
    model::Model,
    Quality,
};
use anyhow::{ensure, Result};
use bytemuck::{Pod, Zeroable};
use glam::{DVec3, I64Vec3, Vec2, Vec3};
use litematic_core::{Blocks, Region, Scene};
use std::{
    collections::HashMap,
    hash::{BuildHasherDefault, Hasher},
    sync::atomic::AtomicBool,
};

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
pub(crate) struct Vertex {
    pub p: [f32; 3],
    pub uv: [f32; 2],
    pub color: [u8; 4],
}

pub struct Mesh {
    pub(crate) vertices: Vec<Vertex>,
    pub(crate) indices: Vec<u32>,
    /// Indices `0..solid_indices` are fully opaque (no discard, no blend).
    pub(crate) solid_indices: u32,
    /// Indices `solid_indices..opaque_indices` are cutout; `opaque_indices..` are blended.
    pub(crate) opaque_indices: u32,
}

impl Mesh {
    pub fn size_bytes(&self) -> usize {
        self.vertices.capacity() * size_of::<Vertex>() + self.indices.capacity() * 4
    }
}

// Thumbnail view basis for `camera::DEFAULT_PITCH` at a 45° yaw. The eye's x and z
// components are equal and exceed its y component (tan(pitch)·√2 ≤ 1), which the
// two-cell occlusion in `mesh_dense_grid` relies on.
pub(crate) const EYE_D: DVec3 =
    DVec3::new(0.6394705929763181, 0.42679587795225, 0.6394705929763183);
const EYE: Vec3 = Vec3::new(EYE_D.x as f32, EYE_D.y as f32, EYE_D.z as f32);
pub(crate) const RIGHT: DVec3 = DVec3::new(
    std::f64::consts::FRAC_1_SQRT_2,
    0.,
    -std::f64::consts::FRAC_1_SQRT_2,
);
pub(crate) const UP: DVec3 = DVec3::new(
    -0.30179025948250204,
    0.9043479853258745,
    -0.3017902594825021,
);
const LIGHT_DIR: Vec3 = Vec3::new(0.20, 0.93, 0.30);
const MAX_QUADS: usize = 160_000;
const MAX_DENSE_GRID: usize = 4_000_000;
const MAX_OCCLUSION_PLANE: usize = 262_144;

/// Fast non-cryptographic hasher for internal sparse voxel maps.
#[derive(Default)]
struct FxHasher(u64);
impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ u64::from(b)).wrapping_mul(0x517cc1b727220a95);
        }
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517cc1b727220a95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517cc1b727220a95);
    }
}
type FxHashMap<K, V> = HashMap<K, V, BuildHasherDefault<FxHasher>>;

const CULL_NONE: u8 = 0;
const CULL_PX: u8 = 1;
const CULL_NX: u8 = 2;
const CULL_PY: u8 = 3;
const CULL_NY: u8 = 4;
const CULL_PZ: u8 = 5;
const CULL_NZ: u8 = 6;

const LAYER_SOLID: u8 = 0;
const LAYER_CUTOUT: u8 = 1;
const LAYER_BLEND: u8 = 2;

struct PreparedFace {
    points: [Vec3; 4],
    dx_screen: [f64; 4],
    dy_screen: [f64; 4],
    dz_eye: [f64; 4],
    uv: [[f32; 2]; 4],
    lit_color: [u8; 4],
    shadow_color: [u8; 4],
    low_y_mask: u8,
    cull_dir: u8,
    cull_vec: [i32; 3],
    layer: u8,
}

impl PreparedFace {
    fn vertex_color(&self, k: usize, has_above: bool) -> [u8; 4] {
        if has_above && (self.low_y_mask & (1 << k)) != 0 {
            self.shadow_color
        } else {
            self.lit_color
        }
    }
}

struct PreparedModel {
    faces: Vec<PreparedFace>,
    opaque_cube: bool,
    within_unit_cube: bool,
    all_cull_pos: bool,
}

fn prepare_model(model: &Model, assets: &Assets, mode: MeshMode) -> PreparedModel {
    let mut faces = Vec::with_capacity(model.faces.len().min(6));
    let mut all_cull_pos = true;
    for face in &model.faces {
        if mode != MeshMode::Orbit && face.normal.dot(EYE) <= 0.0001 {
            continue;
        }
        assets.ensure_tile(face.tile);
        let light = 0.58 + 0.42 * face.normal.dot(LIGHT_DIR).max(0.);
        let shadow_light = light * 0.88;
        let mut lit_color = face.color;
        let mut shadow_color = face.color;
        for c in 0..3 {
            lit_color[c] = (f32::from(face.color[c]) * light).round() as u8;
            shadow_color[c] = (f32::from(face.color[c]) * shadow_light).round() as u8;
        }
        let mut dx_screen = [0.0; 4];
        let mut dy_screen = [0.0; 4];
        let mut dz_eye = [0.0; 4];
        let mut uv = [[0.0; 2]; 4];
        let mut low_y_mask = 0u8;
        for idx in 0..4 {
            let pd = face.points[idx].as_dvec3();
            dx_screen[idx] = pd.dot(RIGHT);
            dy_screen[idx] = pd.dot(UP);
            dz_eye[idx] = pd.dot(EYE_D);
            uv[idx] = assets.uv(face.tile, face.uv[idx]);
            if face.points[idx].y < 0.51 {
                low_y_mask |= 1 << idx;
            }
        }
        let (cull_dir, cull_vec) = match face.cull {
            Some([1, 0, 0]) => (CULL_PX, [1, 0, 0]),
            Some([-1, 0, 0]) => (CULL_NX, [-1, 0, 0]),
            Some([0, 1, 0]) => (CULL_PY, [0, 1, 0]),
            Some([0, -1, 0]) => (CULL_NY, [0, -1, 0]),
            Some([0, 0, 1]) => (CULL_PZ, [0, 0, 1]),
            Some([0, 0, -1]) => (CULL_NZ, [0, 0, -1]),
            Some(v) => (CULL_NONE, v),
            None => (CULL_NONE, [0, 0, 0]),
        };
        if !matches!(cull_dir, CULL_PX | CULL_PY | CULL_PZ) {
            all_cull_pos = false;
        }
        let alpha = assets.alpha_of(face.tile);
        let layer = if face.force_translucent || face.color[3] < 255 || alpha == Alpha::Blend {
            LAYER_BLEND
        } else if alpha == Alpha::Cutout {
            LAYER_CUTOUT
        } else {
            LAYER_SOLID
        };
        faces.push(PreparedFace {
            points: face.points,
            dx_screen,
            dy_screen,
            dz_eye,
            uv,
            lit_color,
            shadow_color,
            low_y_mask,
            cull_dir,
            cull_vec,
            layer,
        });
    }
    PreparedModel {
        faces,
        opaque_cube: model.opaque_cube,
        within_unit_cube: model.within_unit_cube,
        all_cull_pos,
    }
}

fn resolve_palette(
    scene: &Scene,
    assets: &Assets,
    used_order: &[u32],
    mode: MeshMode,
    cancel: &AtomicBool,
) -> Result<(Vec<Option<PreparedModel>>, Vec<bool>)> {
    let n = scene.palette.len();
    let mut models: Vec<Option<PreparedModel>> = (0..n).map(|_| None).collect();
    let mut opaque = vec![false; n];
    let mut model_quads = 0usize;
    for &id in used_order {
        let idx = id as usize;
        if models.get(idx).is_some_and(Option::is_some) {
            continue;
        }
        check(cancel)?;
        let spec = scene
            .palette
            .get(idx)
            .ok_or_else(|| anyhow::anyhow!("invalid global state"))?;
        let m = if model_quads < 100_000 {
            assets.model(spec)
        } else {
            std::sync::Arc::new(assets.unit_cube(spec))
        };
        model_quads += m.faces.len();
        opaque[idx] = m.opaque_cube;
        models[idx] = Some(prepare_model(&m, assets, mode));
    }
    Ok((models, opaque))
}

#[inline(always)]
fn record_state(state: u32, seen: &mut [bool], used_order: &mut Vec<u32>) {
    let su = state as usize;
    if su < seen.len() && !seen[su] {
        seen[su] = true;
        used_order.push(state);
    }
}

#[inline]
fn overlaps(a: &Region, b: &Region) -> bool {
    (0..3).all(|i| {
        (a.min[i] as i64) < i64::from(b.min[i]) + i64::from(b.size[i])
            && (b.min[i] as i64) < i64::from(a.min[i]) + i64::from(a.size[i])
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MeshMode {
    Isometric(Quality),
    Orbit,
}

pub(crate) fn build(
    scene: &Scene,
    assets: &Assets,
    quality: Quality,
    cancel: &AtomicBool,
) -> Result<Mesh> {
    build_mesh(scene, assets, MeshMode::Isometric(quality), cancel)
}

pub(crate) fn build_mesh(
    scene: &Scene,
    assets: &Assets,
    mode: MeshMode,
    cancel: &AtomicBool,
) -> Result<Mesh> {
    check(cancel)?;
    let budget = if mode == MeshMode::Isometric(Quality::Fast) {
        45_000
    } else {
        150_000
    };
    if scene.regions.is_empty() {
        return Ok(empty_mesh());
    }
    if scene.regions.len() == 1 {
        return build_single_region(scene, &scene.regions[0], assets, mode, budget, cancel);
    }
    build_multi_region(scene, assets, mode, budget, cancel)
}

fn empty_mesh() -> Mesh {
    Mesh {
        vertices: Vec::new(),
        indices: Vec::new(),
        solid_indices: 0,
        opaque_indices: 0,
    }
}

struct SingleRegionScan {
    occupied: usize,
    lo: [usize; 3],
    hi: [usize; 3],
    used_order: Vec<u32>,
}

fn scan_single_region(
    r: &Region,
    palette_len: usize,
    cancel: &AtomicBool,
) -> Result<SingleRegionScan> {
    let [sx, sy, sz] = r.size.map(|n| n as usize);
    let mut occupied = 0usize;
    let (mut lo_x, mut lo_y, mut lo_z) = (usize::MAX, usize::MAX, usize::MAX);
    let (mut hi_x, mut hi_y, mut hi_z) = (0usize, 0usize, 0usize);
    let mut seen = vec![false; palette_len];
    let mut used_order = Vec::new();

    let mut hit_x = |x: usize, s: u32, row_hit: &mut bool| {
        if !*row_hit {
            *row_hit = true;
            lo_x = lo_x.min(x);
        }
        hi_x = hi_x.max(x);
        occupied += 1;
        record_state(s, &mut seen, &mut used_order);
    };

    for y in 0..sy {
        if y & 7 == 0 {
            check(cancel)?;
        }
        let y_base = y * sz * sx;
        for z in 0..sz {
            let start = y_base + z * sx;
            let mut row_hit = false;
            match &r.blocks {
                Blocks::U8(data) => {
                    let row = &data[start..start + sx];
                    let mut x = 0usize;
                    while x + 8 <= sx {
                        if u64::from_ne_bytes(row[x..x + 8].try_into().unwrap()) != 0 {
                            for dx in 0..8 {
                                let s = row[x + dx];
                                if s != 0 {
                                    hit_x(x + dx, u32::from(s), &mut row_hit);
                                }
                            }
                        }
                        x += 8;
                    }
                    for (dx, &s) in row[x..].iter().enumerate() {
                        if s != 0 {
                            hit_x(x + dx, u32::from(s), &mut row_hit);
                        }
                    }
                }
                Blocks::U16(data) => {
                    for (x, &s) in data[start..start + sx].iter().enumerate() {
                        if s != 0 {
                            hit_x(x, u32::from(s), &mut row_hit);
                        }
                    }
                }
            }
            if row_hit {
                lo_y = lo_y.min(y);
                hi_y = y;
                lo_z = lo_z.min(z);
                hi_z = hi_z.max(z);
            }
        }
    }

    Ok(SingleRegionScan {
        occupied,
        lo: [lo_x, lo_y, lo_z],
        hi: [hi_x, hi_y, hi_z],
        used_order,
    })
}

fn build_single_region(
    scene: &Scene,
    r: &Region,
    assets: &Assets,
    mode: MeshMode,
    budget: usize,
    cancel: &AtomicBool,
) -> Result<Mesh> {
    let scan = scan_single_region(r, scene.palette.len(), cancel)?;
    if scan.occupied == 0 {
        return Ok(empty_mesh());
    }
    let min = I64Vec3::new(
        i64::from(r.min[0]) + scan.lo[0] as i64,
        i64::from(r.min[1]) + scan.lo[1] as i64,
        i64::from(r.min[2]) + scan.lo[2] as i64,
    );
    let max = I64Vec3::new(
        i64::from(r.min[0]) + scan.hi[0] as i64 + 1,
        i64::from(r.min[1]) + scan.hi[1] as i64 + 1,
        i64::from(r.min[2]) + scan.hi[2] as i64 + 1,
    );

    if scan.occupied <= budget {
        let (palette, opaque) = resolve_palette(scene, assets, &scan.used_order, mode, cancel)?;
        let sx = r.size[0] as usize;
        let plane = sx * r.size[2] as usize;
        let dims = [
            scan.hi[0] - scan.lo[0] + 1,
            scan.hi[1] - scan.lo[1] + 1,
            scan.hi[2] - scan.lo[2] + 1,
        ];
        if let Some(mesh) = mesh_dense_grid(
            &DenseGridView {
                grid: DenseGrid::from_blocks(&r.blocks),
                full_sx: sx,
                full_plane: plane,
                offset: scan.lo,
                dims,
                cell_min: min,
                min,
                max,
                stride: 1,
            },
            &palette,
            &opaque,
            mode,
            cancel,
        )? {
            return Ok(mesh);
        }
    }

    // Skip strides that cannot fit `scan.occupied` cells (each stride^3 cell holds <= stride^3 voxels).
    let mut stride = 2i64;
    while scan.occupied > budget.saturating_mul((stride * stride * stride) as usize) {
        stride *= 2;
    }
    loop {
        check(cancel)?;
        let cell_min = min.div_euclid(I64Vec3::splat(stride));
        let cell_max = (max - I64Vec3::ONE).div_euclid(I64Vec3::splat(stride));
        let dims = [
            (cell_max.x - cell_min.x + 1) as usize,
            (cell_max.y - cell_min.y + 1) as usize,
            (cell_max.z - cell_min.z + 1) as usize,
        ];

        if let Some((grid, used_order)) = downsample_single_region(
            r,
            cell_min,
            dims,
            stride,
            budget,
            scene.palette.len(),
            cancel,
        )? {
            let (palette, opaque) = resolve_palette(scene, assets, &used_order, mode, cancel)?;
            if let Some(mesh) = mesh_dense_grid(
                &DenseGridView {
                    grid: DenseGrid::from_blocks(&grid),
                    full_sx: dims[0],
                    full_plane: dims[0] * dims[2],
                    offset: [0, 0, 0],
                    dims,
                    cell_min,
                    min,
                    max,
                    stride,
                },
                &palette,
                &opaque,
                mode,
                cancel,
            )? {
                return Ok(mesh);
            }
        }
        stride *= 2;
    }
}

/// Fast 2x2x2 interior downsample matching ascending `(y, z, x)` strict `>` on `(x + y + z)`.
#[inline(always)]
fn best_2x2x2_u8(data: &[u8], base: usize, sx: usize, plane: usize) -> u8 {
    let s = data[base + plane + sx + 1];
    if s != 0 {
        return s;
    }
    let r00 = u16::from_ne_bytes([data[base], data[base + 1]]);
    let r01 = u16::from_ne_bytes([data[base + sx], data[base + sx + 1]]);
    let r10 = u16::from_ne_bytes([data[base + plane], data[base + plane + 1]]);
    let r11 = u16::from_ne_bytes([data[base + plane + sx], data[base + plane + sx + 1]]);
    if (r00 | r01 | r10 | r11) == 0 {
        return 0;
    }
    for off in [sx + 1, plane + 1, plane + sx, 1, sx, plane, 0] {
        let s = data[base + off];
        if s != 0 {
            return s;
        }
    }
    0
}

#[inline(always)]
fn best_subbox_u8(
    data: &[u8],
    sx: usize,
    plane: usize,
    x: (usize, usize),
    y: (usize, usize),
    z: (usize, usize),
) -> u8 {
    let top = data[(y.1 - 1) * plane + (z.1 - 1) * sx + (x.1 - 1)];
    if top != 0 {
        return top;
    }
    let mut best = 0u8;
    let mut best_sum = -1isize;
    let sub_len = x.1 - x.0;
    for ly in y.0..y.1 {
        let yb = ly * plane;
        for lz in z.0..z.1 {
            let row = &data[yb + lz * sx + x.0..][..sub_len];
            if sub_len == 4 && u32::from_ne_bytes(row.try_into().unwrap()) == 0 {
                continue;
            }
            for (dx, &s) in row.iter().enumerate() {
                if s != 0 {
                    let sum = (x.0 + dx + ly + lz) as isize;
                    if sum > best_sum {
                        best_sum = sum;
                        best = s;
                    }
                }
            }
        }
    }
    best
}

#[inline(always)]
fn best_subbox_u16(
    data: &[u16],
    sx: usize,
    plane: usize,
    x: (usize, usize),
    y: (usize, usize),
    z: (usize, usize),
) -> u16 {
    let top = data[(y.1 - 1) * plane + (z.1 - 1) * sx + (x.1 - 1)];
    if top != 0 {
        return top;
    }
    let mut best = 0u16;
    let mut best_sum = -1isize;
    for ly in y.0..y.1 {
        let yb = ly * plane;
        for lz in z.0..z.1 {
            let row = &data[yb + lz * sx + x.0..yb + lz * sx + x.1];
            for (dx, &s) in row.iter().enumerate() {
                if s != 0 {
                    let sum = (x.0 + dx + ly + lz) as isize;
                    if sum > best_sum {
                        best_sum = sum;
                        best = s;
                    }
                }
            }
        }
    }
    best
}

fn downsample_single_region(
    r: &Region,
    cell_min: I64Vec3,
    dims: [usize; 3],
    stride: i64,
    budget: usize,
    palette_len: usize,
    cancel: &AtomicBool,
) -> Result<Option<(Blocks, Vec<u32>)>> {
    let [gx, gy, gz] = dims;
    let [sx, sy, sz] = r.size.map(|n| n as usize);
    let plane = sx * sz;
    let rmin = r.min.map(i64::from);
    let mut occupied = 0usize;
    let mut seen = vec![false; palette_len];
    let mut used_order = Vec::new();

    match &r.blocks {
        Blocks::U8(data) => {
            let mut grid = vec![0u8; gx * gy * gz];
            for cy in 0..gy {
                if stride > 2 || cy & 3 == 0 {
                    check(cancel)?;
                }
                let wy0 = (cell_min.y + cy as i64) * stride - rmin[1];
                let ly0 = wy0.max(0) as usize;
                let ly1 = (wy0 + stride).min(sy as i64) as usize;
                let full_y = stride == 2 && wy0 >= 0 && wy0 + 2 <= sy as i64;
                let gy_off = cy * gz * gx;
                for cz in 0..gz {
                    let wz0 = (cell_min.z + cz as i64) * stride - rmin[2];
                    let lz0 = wz0.max(0) as usize;
                    let lz1 = (wz0 + stride).min(sz as i64) as usize;
                    let full_yz = full_y && wz0 >= 0 && wz0 + 2 <= sz as i64;
                    let gz_off = gy_off + cz * gx;
                    for cx in 0..gx {
                        let wx0 = (cell_min.x + cx as i64) * stride - rmin[0];
                        let winner = if full_yz && wx0 >= 0 && wx0 + 2 <= sx as i64 {
                            let base = (wy0 as usize) * plane + (wz0 as usize) * sx + wx0 as usize;
                            best_2x2x2_u8(data, base, sx, plane)
                        } else {
                            let lx0 = wx0.max(0) as usize;
                            let lx1 = (wx0 + stride).min(sx as i64) as usize;
                            best_subbox_u8(data, sx, plane, (lx0, lx1), (ly0, ly1), (lz0, lz1))
                        };
                        if winner != 0 {
                            occupied += 1;
                            if occupied > budget {
                                return Ok(None);
                            }
                            grid[gz_off + cx] = winner;
                            record_state(u32::from(winner), &mut seen, &mut used_order);
                        }
                    }
                }
            }
            Ok(Some((Blocks::U8(grid), used_order)))
        }
        Blocks::U16(data) => {
            let mut grid = vec![0u16; gx * gy * gz];
            for cy in 0..gy {
                if stride > 2 || cy & 3 == 0 {
                    check(cancel)?;
                }
                let wy0 = (cell_min.y + cy as i64) * stride - rmin[1];
                let ly0 = wy0.max(0) as usize;
                let ly1 = (wy0 + stride).min(sy as i64) as usize;
                let gy_off = cy * gz * gx;
                for cz in 0..gz {
                    let wz0 = (cell_min.z + cz as i64) * stride - rmin[2];
                    let lz0 = wz0.max(0) as usize;
                    let lz1 = (wz0 + stride).min(sz as i64) as usize;
                    let gz_off = gy_off + cz * gx;
                    for cx in 0..gx {
                        let wx0 = (cell_min.x + cx as i64) * stride - rmin[0];
                        let lx0 = wx0.max(0) as usize;
                        let lx1 = (wx0 + stride).min(sx as i64) as usize;
                        let winner =
                            best_subbox_u16(data, sx, plane, (lx0, lx1), (ly0, ly1), (lz0, lz1));
                        if winner != 0 {
                            occupied += 1;
                            if occupied > budget {
                                return Ok(None);
                            }
                            grid[gz_off + cx] = winner;
                            record_state(u32::from(winner), &mut seen, &mut used_order);
                        }
                    }
                }
            }
            Ok(Some((Blocks::U16(grid), used_order)))
        }
    }
}

#[derive(Clone, Copy)]
enum DenseGrid<'a> {
    U8(&'a [u8]),
    U16(&'a [u16]),
}

impl<'a> DenseGrid<'a> {
    fn from_blocks(blocks: &'a Blocks) -> Self {
        match blocks {
            Blocks::U8(v) => Self::U8(v),
            Blocks::U16(v) => Self::U16(v),
        }
    }

    #[inline(always)]
    fn get(&self, idx: usize) -> usize {
        match self {
            Self::U8(s) => usize::from(s[idx]),
            Self::U16(s) => usize::from(s[idx]),
        }
    }
}

struct DenseGridView<'a> {
    grid: DenseGrid<'a>,
    full_sx: usize,
    full_plane: usize,
    offset: [usize; 3],
    dims: [usize; 3],
    cell_min: I64Vec3,
    min: I64Vec3,
    max: I64Vec3,
    stride: i64,
}

struct MeshBuilder {
    vertices: Vec<Vertex>,
    solid_indices: Vec<u32>,
    cutout_bases: Vec<u32>,
    glass: Vec<(f32, u32)>,
    screen_min: Vec2,
    screen_max: Vec2,
}

impl MeshBuilder {
    fn with_capacity(est_quads: usize) -> Self {
        Self {
            vertices: Vec::with_capacity(est_quads * 4),
            solid_indices: Vec::with_capacity(est_quads * 6),
            cutout_bases: Vec::new(),
            glass: Vec::new(),
            screen_min: Vec2::splat(f32::INFINITY),
            screen_max: Vec2::splat(f32::NEG_INFINITY),
        }
    }

    #[inline(always)]
    fn push_face_full(
        &mut self,
        face: &PreparedFace,
        base_proj: [f64; 3],
        stride_f: f64,
        inv_depth_span: f64,
        has_above: bool,
    ) -> bool {
        if self.vertices.len() / 4 >= MAX_QUADS {
            return false;
        }
        let [base_sx, base_sy, base_eye] = base_proj;
        let base = self.vertices.len() as u32;
        let mut depth = 0.0f32;
        for k in 0..4 {
            let sx = (base_sx + face.dx_screen[k] * stride_f) as f32;
            let sy = (base_sy + face.dy_screen[k] * stride_f) as f32;
            let screen = Vec2::new(sx, sy);
            self.screen_min = self.screen_min.min(screen);
            self.screen_max = self.screen_max.max(screen);
            let z = (0.5 - (base_eye + face.dz_eye[k] * stride_f) * inv_depth_span)
                .clamp(0.00001, 0.99999) as f32;
            depth += z;
            let color = face.vertex_color(k, has_above);
            self.vertices.push(Vertex {
                p: [sx, sy, z],
                uv: face.uv[k],
                color,
            });
        }
        self.push_layer(face.layer, base, depth);
        true
    }

    #[inline(always)]
    fn push_face_scaled(
        &mut self,
        face: &PreparedFace,
        base_local: DVec3,
        scale: DVec3,
        inv_depth_span: f64,
        has_above: bool,
    ) -> bool {
        if self.vertices.len() / 4 >= MAX_QUADS {
            return false;
        }
        let base = self.vertices.len() as u32;
        let mut depth = 0.0f32;
        for k in 0..4 {
            let local = base_local + face.points[k].as_dvec3() * scale;
            let sx = local.dot(RIGHT) as f32;
            let sy = local.dot(UP) as f32;
            let screen = Vec2::new(sx, sy);
            self.screen_min = self.screen_min.min(screen);
            self.screen_max = self.screen_max.max(screen);
            let z = (0.5 - local.dot(EYE_D) * inv_depth_span).clamp(0.00001, 0.99999) as f32;
            depth += z;
            let color = face.vertex_color(k, has_above);
            self.vertices.push(Vertex {
                p: [sx, sy, z],
                uv: face.uv[k],
                color,
            });
        }
        self.push_layer(face.layer, base, depth);
        true
    }

    fn push_world_face(
        &mut self,
        face: &PreparedFace,
        origin: DVec3,
        scale: DVec3,
        has_above: bool,
    ) -> bool {
        if self.vertices.len() / 4 >= MAX_QUADS {
            return false;
        }
        let base = self.vertices.len() as u32;
        for k in 0..4 {
            self.vertices.push(Vertex {
                p: (origin + face.points[k].as_dvec3() * scale)
                    .as_vec3()
                    .to_array(),
                uv: face.uv[k],
                color: face.vertex_color(k, has_above),
            });
        }
        self.push_layer(face.layer, base, 0.);
        true
    }

    #[inline(always)]
    fn push_layer(&mut self, layer: u8, base: u32, depth: f32) {
        match layer {
            LAYER_SOLID => quad(&mut self.solid_indices, base),
            LAYER_CUTOUT => self.cutout_bases.push(base),
            _ => self.glass.push((depth, base)),
        }
    }

    fn finish(mut self, mode: MeshMode, cancel: &AtomicBool) -> Result<Mesh> {
        if mode != MeshMode::Orbit && !self.vertices.is_empty() {
            let mid = (self.screen_min + self.screen_max) * 0.5;
            let span = (self.screen_max - self.screen_min).max_element();
            let scale = 2. * crate::FRAME_FILL / span.max(f32::EPSILON);
            for chunk in self.vertices.chunks_mut(4096) {
                check(cancel)?;
                for v in chunk {
                    v.p[0] = (v.p[0] - mid.x) * scale;
                    v.p[1] = (v.p[1] - mid.y) * scale;
                }
            }
        }
        let solid_indices = self.solid_indices.len() as u32;
        if !self.cutout_bases.is_empty() {
            self.solid_indices
                .reserve(self.cutout_bases.len() * 6 + self.glass.len() * 6);
            for b in self.cutout_bases {
                quad(&mut self.solid_indices, b);
            }
        }
        let opaque_indices = self.solid_indices.len() as u32;
        if !self.glass.is_empty() {
            self.solid_indices.reserve(self.glass.len() * 6);
            if mode != MeshMode::Orbit {
                self.glass.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
            }
            for (_, b) in self.glass {
                quad(&mut self.solid_indices, b);
            }
        }
        ensure!(
            self.solid_indices.len() < u32::MAX as usize,
            "mesh too large"
        );
        Ok(Mesh {
            vertices: self.vertices,
            indices: self.solid_indices,
            solid_indices,
            opaque_indices,
        })
    }
}

fn mesh_dense_grid(
    view: &DenseGridView<'_>,
    palette: &[Option<PreparedModel>],
    opaque_cube: &[bool],
    mode: MeshMode,
    cancel: &AtomicBool,
) -> Result<Option<Mesh>> {
    let [x0, y0, z0] = view.offset;
    let [gx, gy, gz] = view.dims;
    let span = (view.max - view.min).as_dvec3();
    let center = view.min.as_dvec3() + span * 0.5;
    let inv_depth_span = (span.dot(EYE_D) + 4.).recip();
    let stride_f = view.stride as f64;
    let detailed = mode != MeshMode::Isometric(Quality::Fast);

    // A cell is hidden when the cells at (+1, 0, +1) and (+1, +1, +1) are each
    // opaque or hidden: with EYE = (a, b, a) and b <= a, every sight line from
    // the cell crosses one of them. Two rolling layers carry this front to back,
    // through air too, so a floor below a distant roof stays hidden.
    let plane = gx * gz;
    let occlusion =
        mode != MeshMode::Orbit && gy >= 2 && gx >= 2 && gz >= 2 && plane <= MAX_OCCLUSION_PLANE;
    let (mut blocked, mut blocked_above, mut hidden) = if occlusion {
        (vec![false; plane], vec![false; plane], vec![false; gx])
    } else {
        (Vec::new(), Vec::new(), Vec::new())
    };

    let mut out = MeshBuilder::with_capacity((gx * gy + gy * gz + gx * gz).min(32_768));

    // Sweep front-to-back relative to EYE (all components positive) for occlusion & Early-Z.
    for ly in (0..gy).rev() {
        check(cancel)?;
        if occlusion {
            std::mem::swap(&mut blocked, &mut blocked_above);
        }
        let wy_lo = (view.cell_min.y + ly as i64) * view.stride;
        let orig_y = wy_lo.max(view.min.y);
        let scale_y = (wy_lo + view.stride).min(view.max.y) - orig_y;
        let full_y = scale_y == view.stride;
        let by = orig_y as f64 - center.y;
        let y_off = (y0 + ly) * view.full_plane;
        let has_yp = ly + 1 < gy;
        let has_yn = ly > 0;

        for lz in (0..gz).rev() {
            let wz_lo = (view.cell_min.z + lz as i64) * view.stride;
            let orig_z = wz_lo.max(view.min.z);
            let scale_z = (wz_lo + view.stride).min(view.max.z) - orig_z;
            let full_yz = full_y && scale_z == view.stride;
            let bz = orig_z as f64 - center.z;
            let row_off = y_off + (z0 + lz) * view.full_sx + x0;
            let has_zp = lz + 1 < gz;
            let has_zn = lz > 0;
            let occ_row = lz * gx;
            if occlusion {
                let front = (lz + 1) * gx + 1;
                for x in 0..gx {
                    hidden[x] = lz + 1 < gz
                        && x + 1 < gx
                        && ly + 1 < gy
                        && blocked[front + x]
                        && blocked_above[front + x];
                }
                blocked[occ_row..occ_row + gx].copy_from_slice(&hidden);
            }

            let mut lx = gx;
            while lx > 0 {
                if let DenseGrid::U8(bytes) = view.grid {
                    if lx >= 8
                        && u64::from_ne_bytes(
                            bytes[row_off + lx - 8..row_off + lx].try_into().unwrap(),
                        ) == 0
                    {
                        lx -= 8;
                        continue;
                    }
                }
                lx -= 1;
                let idx = row_off + lx;
                let state = view.grid.get(idx);
                if state == 0 {
                    continue;
                }
                let Some(pm) = palette[state].as_ref() else {
                    continue;
                };
                if occlusion && pm.within_unit_cube && hidden[lx] {
                    continue;
                }
                let wx_lo = (view.cell_min.x + lx as i64) * view.stride;
                let orig_x = wx_lo.max(view.min.x);
                let scale_x = (wx_lo + view.stride).min(view.max.x) - orig_x;
                let full_cell = full_yz && scale_x == view.stride;

                if occlusion && pm.opaque_cube && full_cell {
                    blocked[occ_row + lx] = true;
                }

                let occ_xp = lx + 1 < gx && opaque_cube[view.grid.get(idx + 1)];
                let occ_yp = has_yp && opaque_cube[view.grid.get(idx + view.full_plane)];
                let occ_zp = has_zp && opaque_cube[view.grid.get(idx + view.full_sx)];
                if pm.all_cull_pos && occ_xp && occ_yp && occ_zp {
                    continue;
                }

                let has_above = detailed && has_yp && view.grid.get(idx + view.full_plane) != 0;
                let bx = orig_x as f64 - center.x;
                let base_sx = bx * RIGHT.x + bz * RIGHT.z;
                let base_sy = bx * UP.x + by * UP.y + bz * UP.z;
                let base_eye = bx * EYE_D.x + by * EYE_D.y + bz * EYE_D.z;

                for face in &pm.faces {
                    let culled = match face.cull_dir {
                        CULL_PX => occ_xp,
                        CULL_PY => occ_yp,
                        CULL_PZ => occ_zp,
                        CULL_NX => lx > 0 && opaque_cube[view.grid.get(idx - 1)],
                        CULL_NY => has_yn && opaque_cube[view.grid.get(idx - view.full_plane)],
                        CULL_NZ => has_zn && opaque_cube[view.grid.get(idx - view.full_sx)],
                        _ => false,
                    };
                    if culled {
                        continue;
                    }
                    let ok = if mode == MeshMode::Orbit {
                        out.push_world_face(
                            face,
                            DVec3::new(bx, by, bz),
                            I64Vec3::new(scale_x, scale_y, scale_z).as_dvec3(),
                            has_above,
                        )
                    } else if full_cell {
                        out.push_face_full(
                            face,
                            [base_sx, base_sy, base_eye],
                            stride_f,
                            inv_depth_span,
                            has_above,
                        )
                    } else {
                        out.push_face_scaled(
                            face,
                            DVec3::new(bx, by, bz),
                            DVec3::new(scale_x as f64, scale_y as f64, scale_z as f64),
                            inv_depth_span,
                            has_above,
                        )
                    };
                    if !ok {
                        return Ok(None);
                    }
                }
            }
        }
    }

    out.finish(mode, cancel).map(Some)
}

fn build_multi_region(
    scene: &Scene,
    assets: &Assets,
    mode: MeshMode,
    budget: usize,
    cancel: &AtomicBool,
) -> Result<Mesh> {
    let mut overlap_budget = 64_000_000usize;
    let mut active_regions: Vec<(usize, Vec<bool>)> = Vec::with_capacity(scene.regions.len());
    let mut min = I64Vec3::splat(i64::MAX);
    let mut max = I64Vec3::splat(i64::MIN);
    let mut total_occupied = 0usize;

    for (i, r) in scene.regions.iter().enumerate() {
        check(cancel)?;
        let later: Vec<_> = scene.regions[i + 1..]
            .iter()
            .filter(|b| overlaps(r, b))
            .collect();
        if later.iter().any(|b| {
            (0..3).all(|k| {
                b.min[k] <= r.min[k]
                    && i64::from(b.min[k]) + i64::from(b.size[k])
                        >= i64::from(r.min[k]) + i64::from(r.size[k])
            })
        }) {
            continue;
        }
        let [sx, sy, sz] = r.size.map(|n| n as usize);
        let mut covered = if later.is_empty() {
            Vec::new()
        } else {
            vec![false; r.blocks.len()]
        };
        for other in later {
            let lo: [usize; 3] = std::array::from_fn(|k| {
                (i64::from(other.min[k]) - i64::from(r.min[k])).max(0) as usize
            });
            let hi: [usize; 3] = std::array::from_fn(|k| {
                (i64::from(other.min[k]) + i64::from(other.size[k]) - i64::from(r.min[k]))
                    .min(i64::from(r.size[k])) as usize
            });
            let count = (hi[0] - lo[0]) * (hi[1] - lo[1]) * (hi[2] - lo[2]);
            overlap_budget = overlap_budget
                .checked_sub(count)
                .ok_or_else(|| anyhow::anyhow!("overlapping regions exceed work limit"))?;
            for y in lo[1]..hi[1] {
                for z in lo[2]..hi[2] {
                    if (y + z) % 512 == 0 {
                        check(cancel)?;
                    }
                    let offset = (y * sz + z) * sx;
                    covered[offset + lo[0]..offset + hi[0]].fill(true);
                }
            }
        }
        for y in 0..sy {
            if y & 15 == 0 {
                check(cancel)?;
            }
            let yb = y * sz * sx;
            for z in 0..sz {
                let zb = yb + z * sx;
                for x in 0..sx {
                    let n = zb + x;
                    if r.blocks.get(n) == 0 || covered.get(n) == Some(&true) {
                        continue;
                    }
                    let p = I64Vec3::new(
                        i64::from(r.min[0]) + x as i64,
                        i64::from(r.min[1]) + y as i64,
                        i64::from(r.min[2]) + z as i64,
                    );
                    min = min.min(p);
                    max = max.max(p + I64Vec3::ONE);
                    total_occupied += 1;
                }
            }
        }
        active_regions.push((i, covered));
    }

    if total_occupied == 0 {
        return Ok(empty_mesh());
    }

    let mut stride = if total_occupied <= budget { 1i64 } else { 2i64 };
    loop {
        check(cancel)?;
        let cell_min = min.div_euclid(I64Vec3::splat(stride));
        let cell_max = (max - I64Vec3::ONE).div_euclid(I64Vec3::splat(stride));
        let gx = (cell_max.x - cell_min.x + 1) as u128;
        let gy = (cell_max.y - cell_min.y + 1) as u128;
        let gz = (cell_max.z - cell_min.z + 1) as u128;
        let dense_vol = gx.saturating_mul(gy).saturating_mul(gz);

        if dense_vol <= MAX_DENSE_GRID as u128 {
            let dims = [gx as usize, gy as usize, gz as usize];
            if let Some(mesh) = build_multi_dense(
                scene,
                &active_regions,
                assets,
                mode,
                budget,
                stride,
                cell_min,
                dims,
                min,
                max,
                cancel,
            )? {
                return Ok(mesh);
            }
        } else if let Some(mesh) = build_multi_sparse(
            scene,
            &active_regions,
            assets,
            mode,
            budget,
            stride,
            min,
            max,
            cancel,
        )? {
            return Ok(mesh);
        }
        stride *= 2;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_multi_dense(
    scene: &Scene,
    active_regions: &[(usize, Vec<bool>)],
    assets: &Assets,
    mode: MeshMode,
    budget: usize,
    stride: i64,
    cell_min: I64Vec3,
    dims: [usize; 3],
    min: I64Vec3,
    max: I64Vec3,
    cancel: &AtomicBool,
) -> Result<Option<Mesh>> {
    let [gx, gy, gz] = dims;
    let plane = gx * gz;
    let mut grid = vec![0u16; gx * gy * gz];
    let mut best_dist = if stride > 1 {
        vec![i64::MIN; gx * gy * gz]
    } else {
        Vec::new()
    };
    let mut occupied = 0usize;

    for (ri, covered) in active_regions {
        let r = &scene.regions[*ri];
        let [sx, sy, sz] = r.size.map(|n| n as usize);
        for y in 0..sy {
            if y & 15 == 0 {
                check(cancel)?;
            }
            let wy = i64::from(r.min[1]) + y as i64;
            let cy = (wy.div_euclid(stride) - cell_min.y) as usize;
            let yb = y * sz * sx;
            for z in 0..sz {
                let wz = i64::from(r.min[2]) + z as i64;
                let cz = (wz.div_euclid(stride) - cell_min.z) as usize;
                let zb = yb + z * sx;
                for x in 0..sx {
                    let n = zb + x;
                    let state = r.blocks.get(n);
                    if state == 0 || covered.get(n) == Some(&true) {
                        continue;
                    }
                    let wx = i64::from(r.min[0]) + x as i64;
                    let cx = (wx.div_euclid(stride) - cell_min.x) as usize;
                    let gidx = cy * plane + cz * gx + cx;
                    if stride == 1 {
                        if grid[gidx] == 0 {
                            occupied += 1;
                            if occupied > budget {
                                return Ok(None);
                            }
                        }
                        grid[gidx] = state as u16;
                    } else {
                        let dist = wx + wy + wz;
                        if grid[gidx] == 0 {
                            occupied += 1;
                            if occupied > budget {
                                return Ok(None);
                            }
                            grid[gidx] = state as u16;
                            best_dist[gidx] = dist;
                        } else if dist > best_dist[gidx] {
                            grid[gidx] = state as u16;
                            best_dist[gidx] = dist;
                        }
                    }
                }
            }
        }
    }

    let mut seen = vec![false; scene.palette.len()];
    let mut used_order = Vec::new();
    for &s in &grid {
        if s != 0 {
            record_state(u32::from(s), &mut seen, &mut used_order);
        }
    }
    let (palette, opaque) = resolve_palette(scene, assets, &used_order, mode, cancel)?;
    mesh_dense_grid(
        &DenseGridView {
            grid: DenseGrid::U16(&grid),
            full_sx: gx,
            full_plane: plane,
            offset: [0, 0, 0],
            dims,
            cell_min,
            min,
            max,
            stride,
        },
        &palette,
        &opaque,
        mode,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_multi_sparse(
    scene: &Scene,
    active_regions: &[(usize, Vec<bool>)],
    assets: &Assets,
    mode: MeshMode,
    budget: usize,
    stride: i64,
    min: I64Vec3,
    max: I64Vec3,
    cancel: &AtomicBool,
) -> Result<Option<Mesh>> {
    let mut cells: FxHashMap<I64Vec3, (u32, i64)> = FxHashMap::default();
    for (ri, covered) in active_regions {
        let r = &scene.regions[*ri];
        let [sx, sy, sz] = r.size.map(|n| n as usize);
        for y in 0..sy {
            if y & 15 == 0 {
                check(cancel)?;
            }
            let wy = i64::from(r.min[1]) + y as i64;
            let yb = y * sz * sx;
            for z in 0..sz {
                let wz = i64::from(r.min[2]) + z as i64;
                let zb = yb + z * sx;
                for x in 0..sx {
                    let n = zb + x;
                    let state = r.blocks.get(n);
                    if state == 0 || covered.get(n) == Some(&true) {
                        continue;
                    }
                    let p = I64Vec3::new(i64::from(r.min[0]) + x as i64, wy, wz);
                    let cell = p.div_euclid(I64Vec3::splat(stride));
                    let distance = p.element_sum();
                    let sample = cells.entry(cell).or_insert((state, distance));
                    if distance > sample.1 {
                        *sample = (state, distance);
                    }
                    if cells.len() > budget {
                        return Ok(None);
                    }
                }
            }
        }
    }

    if cells.is_empty() {
        return Ok(Some(empty_mesh()));
    }

    let mut keys: Vec<(I64Vec3, u32)> = cells.iter().map(|(&p, &(s, _))| (p, s)).collect();
    keys.sort_unstable_by_key(|(p, _)| (p.y, p.z, p.x));
    let mut seen = vec![false; scene.palette.len()];
    let mut used_order = Vec::new();
    for &(_, s) in &keys {
        record_state(s, &mut seen, &mut used_order);
    }
    let (palette, opaque_cube) = resolve_palette(scene, assets, &used_order, mode, cancel)?;

    let span = (max - min).as_dvec3();
    let center = min.as_dvec3() + span * 0.5;
    let inv_depth_span = (span.dot(EYE_D) + 4.).recip();
    let detailed = mode != MeshMode::Isometric(Quality::Fast);
    let mut out = MeshBuilder::with_capacity(keys.len().min(32_768));

    for (i, (cell, state)) in keys.into_iter().rev().enumerate() {
        if i % 128 == 0 {
            check(cancel)?;
        }
        let Some(pm) = palette[state as usize].as_ref() else {
            continue;
        };
        let origin = (cell * stride).max(min);
        let scale = ((cell * stride + I64Vec3::splat(stride)).min(max) - origin).as_dvec3();
        let base_local = origin.as_dvec3() - center;
        let has_above = detailed && cells.contains_key(&(cell + I64Vec3::Y));

        for face in &pm.faces {
            if face.cull_dir != CULL_NONE {
                let neighbour = cell + I64Vec3::from_array(face.cull_vec.map(i64::from));
                if let Some(&(id, _)) = cells.get(&neighbour) {
                    if opaque_cube[id as usize] {
                        continue;
                    }
                }
            }
            let emitted = if mode == MeshMode::Orbit {
                out.push_world_face(face, base_local, scale, has_above)
            } else {
                out.push_face_scaled(face, base_local, scale, inv_depth_span, has_above)
            };
            if !emitted {
                return Ok(None);
            }
        }
    }

    out.finish(mode, cancel).map(Some)
}

#[inline]
pub(crate) fn quad(indices: &mut Vec<u32>, b: u32) {
    indices.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
}
