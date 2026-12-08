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

const EYE: Vec3 = Vec3::new(0.57735026, 0.57735026, 0.57735026);
const EYE_D: DVec3 = DVec3::new(0.5773502604007721, 0.5773502604007721, 0.5773502604007721);
const RIGHT: DVec3 = DVec3::new(
    std::f64::consts::FRAC_1_SQRT_2,
    0.,
    -std::f64::consts::FRAC_1_SQRT_2,
);
const UP: DVec3 = DVec3::new(-0.40824829, 0.81649658, -0.40824829);
const LIGHT_DIR: Vec3 = Vec3::new(0.20, 0.93, 0.30);
const MAX_QUADS: usize = 160_000;
const MAX_DENSE_GRID: usize = 4_000_000;
const MAX_DIAG_TABLE: usize = 262_144;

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

struct PreparedModel {
    faces: Vec<PreparedFace>,
    opaque_cube: bool,
    within_unit_cube: bool,
    all_cull_pos: bool,
}

fn prepare_model(model: &Model, assets: &Assets) -> PreparedModel {
    let mut faces = Vec::with_capacity(model.faces.len().min(6));
    let mut all_cull_pos = true;
    for face in &model.faces {
        if face.normal.dot(EYE) <= 0.0001 {
            continue;
        }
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
        let layer = if face.color[3] < 255 || alpha == Alpha::Blend {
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
        models[idx] = Some(prepare_model(&m, assets));
    }
    Ok((models, opaque))
}

#[inline]
fn overlaps(a: &Region, b: &Region) -> bool {
    (0..3).all(|i| {
        (a.min[i] as i64) < i64::from(b.min[i]) + i64::from(b.size[i])
            && (b.min[i] as i64) < i64::from(a.min[i]) + i64::from(a.size[i])
    })
}

pub(crate) fn build(
    scene: &Scene,
    assets: &Assets,
    quality: Quality,
    cancel: &AtomicBool,
) -> Result<Mesh> {
    check(cancel)?;
    let budget = if quality == Quality::Fast {
        45_000
    } else {
        150_000
    };
    if scene.regions.is_empty() {
        return Ok(empty_mesh());
    }
    if scene.regions.len() == 1 {
        return build_single_region(scene, &scene.regions[0], assets, quality, budget, cancel);
    }
    build_multi_region(scene, assets, quality, budget, cancel)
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
    let sx = r.size[0] as usize;
    let sy = r.size[1] as usize;
    let sz = r.size[2] as usize;
    let mut occupied = 0usize;
    let mut lo = [usize::MAX; 3];
    let mut hi = [0usize; 3];
    let mut seen = vec![false; palette_len];
    let mut used_order = Vec::new();

    match &r.blocks {
        Blocks::U8(data) => {
            for y in 0..sy {
                if y & 7 == 0 {
                    check(cancel)?;
                }
                let y_base = y * sz * sx;
                for z in 0..sz {
                    let row = &data[y_base + z * sx..][..sx];
                    let mut x = 0usize;
                    let mut row_hit = false;
                    // Skip 8 air voxels at once using 64-bit word checks.
                    while x + 8 <= sx {
                        let word = u64::from_ne_bytes(row[x..x + 8].try_into().unwrap());
                        if word != 0 {
                            for dx in 0..8 {
                                let s = row[x + dx];
                                if s != 0 {
                                    let cx = x + dx;
                                    if !row_hit {
                                        row_hit = true;
                                        lo[0] = lo[0].min(cx);
                                    }
                                    hi[0] = hi[0].max(cx);
                                    occupied += 1;
                                    let su = usize::from(s);
                                    if su < seen.len() && !seen[su] {
                                        seen[su] = true;
                                        used_order.push(u32::from(s));
                                    }
                                }
                            }
                        }
                        x += 8;
                    }
                    while x < sx {
                        let s = row[x];
                        if s != 0 {
                            if !row_hit {
                                row_hit = true;
                                lo[0] = lo[0].min(x);
                            }
                            hi[0] = hi[0].max(x);
                            occupied += 1;
                            let su = usize::from(s);
                            if su < seen.len() && !seen[su] {
                                seen[su] = true;
                                used_order.push(u32::from(s));
                            }
                        }
                        x += 1;
                    }
                    if row_hit {
                        lo[1] = lo[1].min(y);
                        hi[1] = y;
                        lo[2] = lo[2].min(z);
                        hi[2] = hi[2].max(z);
                    }
                }
            }
        }
        Blocks::U16(data) => {
            for y in 0..sy {
                if y & 7 == 0 {
                    check(cancel)?;
                }
                let y_base = y * sz * sx;
                for z in 0..sz {
                    let row = &data[y_base + z * sx..][..sx];
                    let mut row_hit = false;
                    for (x, &s) in row.iter().enumerate() {
                        if s != 0 {
                            if !row_hit {
                                row_hit = true;
                                lo[0] = lo[0].min(x);
                            }
                            hi[0] = hi[0].max(x);
                            occupied += 1;
                            let su = usize::from(s);
                            if su < seen.len() && !seen[su] {
                                seen[su] = true;
                                used_order.push(u32::from(s));
                            }
                        }
                    }
                    if row_hit {
                        lo[1] = lo[1].min(y);
                        hi[1] = y;
                        lo[2] = lo[2].min(z);
                        hi[2] = hi[2].max(z);
                    }
                }
            }
        }
    }

    Ok(SingleRegionScan {
        occupied,
        lo,
        hi,
        used_order,
    })
}

fn build_single_region(
    scene: &Scene,
    r: &Region,
    assets: &Assets,
    quality: Quality,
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
        let (palette, opaque) = resolve_palette(scene, assets, &scan.used_order, cancel)?;
        let sx = r.size[0] as usize;
        let plane = sx * r.size[2] as usize;
        let gx = scan.hi[0] - scan.lo[0] + 1;
        let gy = scan.hi[1] - scan.lo[1] + 1;
        let gz = scan.hi[2] - scan.lo[2] + 1;
        let grid = match &r.blocks {
            Blocks::U8(v) => DenseGrid::U8(v),
            Blocks::U16(v) => DenseGrid::U16(v),
        };
        if let Some(mesh) = mesh_dense_grid(
            grid,
            sx,
            plane,
            scan.lo,
            [gx, gy, gz],
            min,
            min,
            max,
            1,
            &palette,
            &opaque,
            quality,
            cancel,
        )? {
            return Ok(mesh);
        }
    }

    // Need stride >= 2: skip strides that cannot possibly fit `scan.occupied` cells
    // (each stride^3 coarse cell holds at most stride^3 fine voxels).
    let mut stride = 2i64;
    while scan.occupied > budget.saturating_mul((stride * stride * stride) as usize) {
        stride *= 2;
    }
    loop {
        check(cancel)?;
        let cell_min = min.div_euclid(I64Vec3::splat(stride));
        let cell_max = (max - I64Vec3::ONE).div_euclid(I64Vec3::splat(stride));
        let gx = (cell_max.x - cell_min.x + 1) as usize;
        let gy = (cell_max.y - cell_min.y + 1) as usize;
        let gz = (cell_max.z - cell_min.z + 1) as usize;

        if let Some((grid, used_order)) = downsample_single_region(
            r,
            cell_min,
            [gx, gy, gz],
            stride,
            budget,
            scene.palette.len(),
            cancel,
        )? {
            let (palette, opaque) = resolve_palette(scene, assets, &used_order, cancel)?;
            let plane = gx * gz;
            let dense = match &grid {
                Blocks::U8(v) => DenseGrid::U8(v),
                Blocks::U16(v) => DenseGrid::U16(v),
            };
            if let Some(mesh) = mesh_dense_grid(
                dense,
                gx,
                plane,
                [0, 0, 0],
                [gx, gy, gz],
                cell_min,
                min,
                max,
                stride,
                &palette,
                &opaque,
                quality,
                cancel,
            )? {
                return Ok(mesh);
            }
        }
        stride *= 2;
    }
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
    let sx = r.size[0] as usize;
    let sy = r.size[1] as usize;
    let sz = r.size[2] as usize;
    let plane = sx * sz;
    let rmin = [
        i64::from(r.min[0]),
        i64::from(r.min[1]),
        i64::from(r.min[2]),
    ];
    let mut occupied = 0usize;
    let mut seen = vec![false; palette_len];
    let mut used_order = Vec::new();

    if stride == 2 {
        // Check the 8 sub-voxels in descending (dx+dy+dz) order, ties broken by ascending (dy, dz, dx).
        // That matches original strict `>` update in ascending (y, z, x) order bit-for-bit.
        match &r.blocks {
            Blocks::U8(data) => {
                let mut grid = vec![0u8; gx * gy * gz];
                for cy in 0..gy {
                    if cy & 3 == 0 {
                        check(cancel)?;
                    }
                    let wy0 = (cell_min.y + cy as i64) * 2 - rmin[1];
                    let ly0 = wy0.max(0) as usize;
                    let ly1 = (wy0 + 2).min(sy as i64) as usize;
                    let full_y = wy0 >= 0 && wy0 + 2 <= sy as i64;
                    let gy_off = cy * gz * gx;
                    for cz in 0..gz {
                        let wz0 = (cell_min.z + cz as i64) * 2 - rmin[2];
                        let lz0 = wz0.max(0) as usize;
                        let lz1 = (wz0 + 2).min(sz as i64) as usize;
                        let full_yz = full_y && wz0 >= 0 && wz0 + 2 <= sz as i64;
                        let gz_off = gy_off + cz * gx;
                        for cx in 0..gx {
                            let wx0 = (cell_min.x + cx as i64) * 2 - rmin[0];
                            let winner = if full_yz && wx0 >= 0 && wx0 + 2 <= sx as i64 {
                                let base =
                                    (wy0 as usize) * plane + (wz0 as usize) * sx + wx0 as usize;
                                let s = data[base + plane + sx + 1];
                                if s != 0 {
                                    s
                                } else {
                                    let r00 = u16::from_ne_bytes([data[base], data[base + 1]]);
                                    let r01 =
                                        u16::from_ne_bytes([data[base + sx], data[base + sx + 1]]);
                                    let r10 = u16::from_ne_bytes([
                                        data[base + plane],
                                        data[base + plane + 1],
                                    ]);
                                    let r11 = u16::from_ne_bytes([
                                        data[base + plane + sx],
                                        data[base + plane + sx + 1],
                                    ]);
                                    if (r00 | r01 | r10 | r11) == 0 {
                                        0
                                    } else {
                                        let s = data[base + sx + 1];
                                        if s != 0 {
                                            s
                                        } else {
                                            let s = data[base + plane + 1];
                                            if s != 0 {
                                                s
                                            } else {
                                                let s = data[base + plane + sx];
                                                if s != 0 {
                                                    s
                                                } else {
                                                    let s = data[base + 1];
                                                    if s != 0 {
                                                        s
                                                    } else {
                                                        let s = data[base + sx];
                                                        if s != 0 {
                                                            s
                                                        } else {
                                                            let s = data[base + plane];
                                                            if s != 0 {
                                                                s
                                                            } else {
                                                                data[base]
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            } else {
                                let lx0 = wx0.max(0) as usize;
                                let lx1 = (wx0 + 2).min(sx as i64) as usize;
                                let mut best = 0u8;
                                let mut best_sum = -1isize;
                                for ly in ly0..ly1 {
                                    let yb = ly * plane;
                                    for lz in lz0..lz1 {
                                        let zb = yb + lz * sx;
                                        for lx in lx0..lx1 {
                                            let s = data[zb + lx];
                                            if s != 0 {
                                                let sum = (lx + ly + lz) as isize;
                                                if sum > best_sum {
                                                    best_sum = sum;
                                                    best = s;
                                                }
                                            }
                                        }
                                    }
                                }
                                best
                            };
                            if winner != 0 {
                                occupied += 1;
                                if occupied > budget {
                                    return Ok(None);
                                }
                                grid[gz_off + cx] = winner;
                                let su = usize::from(winner);
                                if su < seen.len() && !seen[su] {
                                    seen[su] = true;
                                    used_order.push(u32::from(winner));
                                }
                            }
                        }
                    }
                }
                return Ok(Some((Blocks::U8(grid), used_order)));
            }
            Blocks::U16(data) => {
                let mut grid = vec![0u16; gx * gy * gz];
                for cy in 0..gy {
                    if cy & 3 == 0 {
                        check(cancel)?;
                    }
                    let wy0 = (cell_min.y + cy as i64) * 2 - rmin[1];
                    let ly0 = wy0.max(0) as usize;
                    let ly1 = (wy0 + 2).min(sy as i64) as usize;
                    let gy_off = cy * gz * gx;
                    for cz in 0..gz {
                        let wz0 = (cell_min.z + cz as i64) * 2 - rmin[2];
                        let lz0 = wz0.max(0) as usize;
                        let lz1 = (wz0 + 2).min(sz as i64) as usize;
                        let gz_off = gy_off + cz * gx;
                        for cx in 0..gx {
                            let wx0 = (cell_min.x + cx as i64) * 2 - rmin[0];
                            let lx0 = wx0.max(0) as usize;
                            let lx1 = (wx0 + 2).min(sx as i64) as usize;
                            let mut best = 0u16;
                            let mut best_sum = -1isize;
                            for ly in ly0..ly1 {
                                let yb = ly * plane;
                                for lz in lz0..lz1 {
                                    let zb = yb + lz * sx;
                                    for lx in lx0..lx1 {
                                        let s = data[zb + lx];
                                        if s != 0 {
                                            let sum = (lx + ly + lz) as isize;
                                            if sum > best_sum {
                                                best_sum = sum;
                                                best = s;
                                            }
                                        }
                                    }
                                }
                            }
                            if best != 0 {
                                occupied += 1;
                                if occupied > budget {
                                    return Ok(None);
                                }
                                grid[gz_off + cx] = best;
                                let su = usize::from(best);
                                if su < seen.len() && !seen[su] {
                                    seen[su] = true;
                                    used_order.push(u32::from(best));
                                }
                            }
                        }
                    }
                }
                return Ok(Some((Blocks::U16(grid), used_order)));
            }
        }
    }

    // General stride >= 4: iterate each coarse cell's sub-box.
    match &r.blocks {
        Blocks::U8(data) => {
            let mut grid = vec![0u8; gx * gy * gz];
            for cy in 0..gy {
                check(cancel)?;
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
                        // (lx1-1, ly1-1, lz1-1) has the unique maximum (x+y+z) in this cell.
                        let top = data[(ly1 - 1) * plane + (lz1 - 1) * sx + (lx1 - 1)];
                        let best = if top != 0 {
                            top
                        } else {
                            let mut best = 0u8;
                            let mut best_sum = -1isize;
                            let sub_len = lx1 - lx0;
                            for ly in ly0..ly1 {
                                let yb = ly * plane;
                                for lz in lz0..lz1 {
                                    let row = &data[yb + lz * sx + lx0..][..sub_len];
                                    // Fast skip 4-byte air sub-rows (common for stride=4).
                                    if sub_len == 4
                                        && u32::from_ne_bytes(row.try_into().unwrap()) == 0
                                    {
                                        continue;
                                    }
                                    for (dx, &s) in row.iter().enumerate() {
                                        if s != 0 {
                                            let sum = (lx0 + dx + ly + lz) as isize;
                                            if sum > best_sum {
                                                best_sum = sum;
                                                best = s;
                                            }
                                        }
                                    }
                                }
                            }
                            best
                        };
                        if best != 0 {
                            occupied += 1;
                            if occupied > budget {
                                return Ok(None);
                            }
                            grid[gz_off + cx] = best;
                            let su = usize::from(best);
                            if su < seen.len() && !seen[su] {
                                seen[su] = true;
                                used_order.push(u32::from(best));
                            }
                        }
                    }
                }
            }
            Ok(Some((Blocks::U8(grid), used_order)))
        }
        Blocks::U16(data) => {
            let mut grid = vec![0u16; gx * gy * gz];
            for cy in 0..gy {
                check(cancel)?;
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
                        let mut best = 0u16;
                        let mut best_sum = -1isize;
                        for ly in ly0..ly1 {
                            let yb = ly * plane;
                            for lz in lz0..lz1 {
                                let zb = yb + lz * sx;
                                for lx in lx0..lx1 {
                                    let s = data[zb + lx];
                                    if s != 0 {
                                        let sum = (lx + ly + lz) as isize;
                                        if sum > best_sum {
                                            best_sum = sum;
                                            best = s;
                                        }
                                    }
                                }
                            }
                        }
                        if best != 0 {
                            occupied += 1;
                            if occupied > budget {
                                return Ok(None);
                            }
                            grid[gz_off + cx] = best;
                            let su = usize::from(best);
                            if su < seen.len() && !seen[su] {
                                seen[su] = true;
                                used_order.push(u32::from(best));
                            }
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

impl DenseGrid<'_> {
    #[inline(always)]
    fn get(&self, idx: usize) -> usize {
        match self {
            Self::U8(s) => usize::from(s[idx]),
            Self::U16(s) => usize::from(s[idx]),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mesh_dense_grid(
    grid: DenseGrid<'_>,
    full_sx: usize,
    full_plane: usize,
    offset: [usize; 3],
    dims: [usize; 3],
    cell_min: I64Vec3,
    min: I64Vec3,
    max: I64Vec3,
    stride: i64,
    palette: &[Option<PreparedModel>],
    opaque_cube: &[bool],
    quality: Quality,
    cancel: &AtomicBool,
) -> Result<Option<Mesh>> {
    let [x0, y0, z0] = offset;
    let [gx, gy, gz] = dims;
    let span = (max - min).as_dvec3();
    let center = min.as_dvec3() + span * 0.5;
    let inv_depth_span = (span.dot(EYE_D) + 4.).recip();
    let stride_f = stride as f64;
    let detailed = quality == Quality::Detailed;

    let du_stride = gx + gy;
    let dv_count = gz + gy;
    let use_diag =
        gy >= 2 && gx >= 2 && gz >= 2 && du_stride.saturating_mul(dv_count) <= MAX_DIAG_TABLE;
    let mut diag_occ = if use_diag {
        vec![false; du_stride * dv_count]
    } else {
        Vec::new()
    };

    let mut vertices: Vec<Vertex> =
        Vec::with_capacity((gx * gy + gy * gz + gx * gz).min(32_768) * 4);
    let mut solid_indices: Vec<u32> = Vec::with_capacity(vertices.capacity() / 4 * 6);
    let mut cutout_bases: Vec<u32> = Vec::new();
    let mut glass: Vec<(f32, u32)> = Vec::new();
    let mut screen_min = Vec2::splat(f32::INFINITY);
    let mut screen_max = Vec2::splat(f32::NEG_INFINITY);

    // Sweep front-to-back relative to EYE = (+1, +1, +1) for diagonal occlusion & Early-Z.
    for ly in (0..gy).rev() {
        check(cancel)?;
        let cell_y = cell_min.y + ly as i64;
        let wy_lo = cell_y * stride;
        let orig_y = wy_lo.max(min.y);
        let scale_y = (wy_lo + stride).min(max.y) - orig_y;
        let full_y = scale_y == stride;
        let by = orig_y as f64 - center.y;
        let y_off = (y0 + ly) * full_plane;
        let has_yp = ly + 1 < gy;
        let has_yn = ly > 0;
        let diag_y_shift = (gy - 1) - ly;

        for lz in (0..gz).rev() {
            let cell_z = cell_min.z + lz as i64;
            let wz_lo = cell_z * stride;
            let orig_z = wz_lo.max(min.z);
            let scale_z = (wz_lo + stride).min(max.z) - orig_z;
            let full_yz = full_y && scale_z == stride;
            let bz = orig_z as f64 - center.z;
            let row_off = y_off + (z0 + lz) * full_sx + x0;
            let has_zp = lz + 1 < gz;
            let has_zn = lz > 0;
            let diag_row = (lz + diag_y_shift) * du_stride + diag_y_shift;

            let mut lx = gx;
            while lx > 0 {
                // Skip 8 consecutive air voxels at once on compact U8 grids.
                if let DenseGrid::U8(bytes) = grid {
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
                let state = grid.get(idx);
                if state == 0 {
                    continue;
                }
                let Some(pm) = palette[state].as_ref() else {
                    continue;
                };
                let diag_idx = diag_row + lx;
                if use_diag && pm.within_unit_cube && diag_occ[diag_idx] {
                    continue;
                }
                let cell_x = cell_min.x + lx as i64;
                let wx_lo = cell_x * stride;
                let orig_x = wx_lo.max(min.x);
                let scale_x = (wx_lo + stride).min(max.x) - orig_x;
                let full_cell = full_yz && scale_x == stride;

                if use_diag && pm.opaque_cube && full_cell {
                    diag_occ[diag_idx] = true;
                }

                let occ_xp = lx + 1 < gx && opaque_cube[grid.get(idx + 1)];
                let occ_yp = has_yp && opaque_cube[grid.get(idx + full_plane)];
                let occ_zp = has_zp && opaque_cube[grid.get(idx + full_sx)];
                if pm.all_cull_pos && occ_xp && occ_yp && occ_zp {
                    continue;
                }

                let has_above = detailed && has_yp && grid.get(idx + full_plane) != 0;
                let bx = orig_x as f64 - center.x;
                let base_sx = bx * RIGHT.x + bz * RIGHT.z;
                let base_sy = bx * UP.x + by * UP.y + bz * UP.z;
                let base_eye = (bx + by + bz) * EYE_D.x;

                for face in &pm.faces {
                    let culled = match face.cull_dir {
                        CULL_PX => occ_xp,
                        CULL_PY => occ_yp,
                        CULL_PZ => occ_zp,
                        CULL_NX => lx > 0 && opaque_cube[grid.get(idx - 1)],
                        CULL_NY => has_yn && opaque_cube[grid.get(idx - full_plane)],
                        CULL_NZ => has_zn && opaque_cube[grid.get(idx - full_sx)],
                        _ => false,
                    };
                    if culled {
                        continue;
                    }
                    if vertices.len() / 4 >= MAX_QUADS {
                        return Ok(None);
                    }
                    let base = vertices.len() as u32;
                    let mut depth = 0.0f32;
                    if full_cell {
                        for k in 0..4 {
                            let sx = (base_sx + face.dx_screen[k] * stride_f) as f32;
                            let sy = (base_sy + face.dy_screen[k] * stride_f) as f32;
                            let screen = Vec2::new(sx, sy);
                            screen_min = screen_min.min(screen);
                            screen_max = screen_max.max(screen);
                            let z = (0.5 - (base_eye + face.dz_eye[k] * stride_f) * inv_depth_span)
                                .clamp(0.00001, 0.99999) as f32;
                            depth += z;
                            let color = if has_above && (face.low_y_mask & (1 << k)) != 0 {
                                face.shadow_color
                            } else {
                                face.lit_color
                            };
                            vertices.push(Vertex {
                                p: [sx, sy, z],
                                uv: face.uv[k],
                                color,
                            });
                        }
                    } else {
                        let scale = DVec3::new(scale_x as f64, scale_y as f64, scale_z as f64);
                        let base_local = DVec3::new(bx, by, bz);
                        for k in 0..4 {
                            let local = base_local + face.points[k].as_dvec3() * scale;
                            let sx = local.dot(RIGHT) as f32;
                            let sy = local.dot(UP) as f32;
                            let screen = Vec2::new(sx, sy);
                            screen_min = screen_min.min(screen);
                            screen_max = screen_max.max(screen);
                            let z = (0.5 - local.dot(EYE_D) * inv_depth_span)
                                .clamp(0.00001, 0.99999) as f32;
                            depth += z;
                            let color = if has_above && (face.low_y_mask & (1 << k)) != 0 {
                                face.shadow_color
                            } else {
                                face.lit_color
                            };
                            vertices.push(Vertex {
                                p: [sx, sy, z],
                                uv: face.uv[k],
                                color,
                            });
                        }
                    }
                    match face.layer {
                        LAYER_SOLID => quad(&mut solid_indices, base),
                        LAYER_CUTOUT => cutout_bases.push(base),
                        _ => glass.push((depth, base)),
                    }
                }
            }
        }
    }

    finalize_mesh(
        vertices,
        solid_indices,
        cutout_bases,
        glass,
        screen_min,
        screen_max,
        cancel,
    )
    .map(Some)
}

fn finalize_mesh(
    mut vertices: Vec<Vertex>,
    mut indices: Vec<u32>,
    cutout_bases: Vec<u32>,
    mut glass: Vec<(f32, u32)>,
    screen_min: Vec2,
    screen_max: Vec2,
    cancel: &AtomicBool,
) -> Result<Mesh> {
    if !vertices.is_empty() {
        let mid = (screen_min + screen_max) * 0.5;
        let span = (screen_max - screen_min).max_element();
        let scale = 2. * crate::FRAME_FILL / span.max(f32::EPSILON);
        for chunk in vertices.chunks_mut(4096) {
            check(cancel)?;
            for v in chunk {
                v.p[0] = (v.p[0] - mid.x) * scale;
                v.p[1] = (v.p[1] - mid.y) * scale;
            }
        }
    }
    let solid_indices = indices.len() as u32;
    if !cutout_bases.is_empty() {
        indices.reserve(cutout_bases.len() * 6 + glass.len() * 6);
        for b in cutout_bases {
            quad(&mut indices, b);
        }
    }
    let opaque_indices = indices.len() as u32;
    if !glass.is_empty() {
        indices.reserve(glass.len() * 6);
        glass.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
        for (_, b) in glass {
            quad(&mut indices, b);
        }
    }
    ensure!(indices.len() < u32::MAX as usize, "mesh too large");
    Ok(Mesh {
        vertices,
        indices,
        solid_indices,
        opaque_indices,
    })
}

fn build_multi_region(
    scene: &Scene,
    assets: &Assets,
    quality: Quality,
    budget: usize,
    cancel: &AtomicBool,
) -> Result<Mesh> {
    // Compute overlap masks once (not per stride attempt!) and enforce overlap_budget.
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
        let sx = r.size[0] as usize;
        let sz = r.size[2] as usize;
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
        let sy = r.size[1] as usize;
        for y in 0..sy {
            if y & 15 == 0 {
                check(cancel)?;
            }
            let yb = y * sz * sx;
            for z in 0..sz {
                let zb = yb + z * sx;
                for x in 0..sx {
                    let n = zb + x;
                    let state = r.blocks.get(n);
                    if state == 0 || covered.get(n) == Some(&true) {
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
                quality,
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
            quality,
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
    quality: Quality,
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
        let sx = r.size[0] as usize;
        let sy = r.size[1] as usize;
        let sz = r.size[2] as usize;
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
            let su = usize::from(s);
            if su < seen.len() && !seen[su] {
                seen[su] = true;
                used_order.push(u32::from(s));
            }
        }
    }
    let (palette, opaque) = resolve_palette(scene, assets, &used_order, cancel)?;
    mesh_dense_grid(
        DenseGrid::U16(&grid),
        gx,
        plane,
        [0, 0, 0],
        dims,
        cell_min,
        min,
        max,
        stride,
        &palette,
        &opaque,
        quality,
        cancel,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_multi_sparse(
    scene: &Scene,
    active_regions: &[(usize, Vec<bool>)],
    assets: &Assets,
    quality: Quality,
    budget: usize,
    stride: i64,
    min: I64Vec3,
    max: I64Vec3,
    cancel: &AtomicBool,
) -> Result<Option<Mesh>> {
    let mut cells: FxHashMap<I64Vec3, (u32, i64)> = FxHashMap::default();
    for (ri, covered) in active_regions {
        let r = &scene.regions[*ri];
        let sx = r.size[0] as usize;
        let sy = r.size[1] as usize;
        let sz = r.size[2] as usize;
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
        let su = s as usize;
        if su < seen.len() && !seen[su] {
            seen[su] = true;
            used_order.push(s);
        }
    }
    let (palette, opaque_cube) = resolve_palette(scene, assets, &used_order, cancel)?;

    let span = (max - min).as_dvec3();
    let center = min.as_dvec3() + span * 0.5;
    let inv_depth_span = (span.dot(EYE_D) + 4.).recip();
    let detailed = quality == Quality::Detailed;
    let mut vertices = Vec::new();
    let mut solid_indices = Vec::new();
    let mut cutout_bases = Vec::new();
    let mut glass = Vec::new();
    let mut screen_min = Vec2::splat(f32::INFINITY);
    let mut screen_max = Vec2::splat(f32::NEG_INFINITY);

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
            if vertices.len() / 4 >= MAX_QUADS {
                return Ok(None);
            }
            let base = vertices.len() as u32;
            let mut depth = 0.0f32;
            for k in 0..4 {
                let local = base_local + face.points[k].as_dvec3() * scale;
                let sx = local.dot(RIGHT) as f32;
                let sy = local.dot(UP) as f32;
                let screen = Vec2::new(sx, sy);
                screen_min = screen_min.min(screen);
                screen_max = screen_max.max(screen);
                let z = (0.5 - local.dot(EYE_D) * inv_depth_span).clamp(0.00001, 0.99999) as f32;
                depth += z;
                let color = if has_above && (face.low_y_mask & (1 << k)) != 0 {
                    face.shadow_color
                } else {
                    face.lit_color
                };
                vertices.push(Vertex {
                    p: [sx, sy, z],
                    uv: face.uv[k],
                    color,
                });
            }
            match face.layer {
                LAYER_SOLID => quad(&mut solid_indices, base),
                LAYER_CUTOUT => cutout_bases.push(base),
                _ => glass.push((depth, base)),
            }
        }
    }

    finalize_mesh(
        vertices,
        solid_indices,
        cutout_bases,
        glass,
        screen_min,
        screen_max,
        cancel,
    )
    .map(Some)
}

#[inline]
fn quad(indices: &mut Vec<u32>, b: u32) {
    indices.extend_from_slice(&[b, b + 1, b + 2, b, b + 2, b + 3]);
}
