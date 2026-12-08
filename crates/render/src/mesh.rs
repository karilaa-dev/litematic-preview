use crate::{
    assets::{Alpha, Assets},
    check,
    model::{base_color, Model},
    Quality,
};
use anyhow::{ensure, Result};
use bytemuck::{Pod, Zeroable};
use glam::{DVec3, I64Vec3, Vec3};
use litematic_core::{Region, Scene};
use std::{collections::HashMap, sync::atomic::AtomicBool};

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
    pub(crate) opaque_indices: u32,
}
impl Mesh {
    pub fn size_bytes(&self) -> usize {
        self.vertices.capacity() * size_of::<Vertex>() + self.indices.capacity() * 4
    }
}
const EYE: Vec3 = Vec3::new(0.57735026, 0.57735026, 0.57735026);
const RIGHT: DVec3 = DVec3::new(
    std::f64::consts::FRAC_1_SQRT_2,
    0.,
    -std::f64::consts::FRAC_1_SQRT_2,
);
const UP: DVec3 = DVec3::new(-0.40824829, 0.81649658, -0.40824829);
const MAX_QUADS: usize = 160_000;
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
    let budget = if quality == Quality::Fast {
        45_000
    } else {
        150_000
    };
    let mut stride = 1i64;
    let upper = |s: i64| {
        scene
            .regions
            .iter()
            .map(|r| {
                r.size
                    .iter()
                    .zip(r.min)
                    .map(|(&len, min)| {
                        (i64::from(min) + i64::from(len) - 1).div_euclid(s)
                            - i64::from(min).div_euclid(s)
                            + 1
                    })
                    .product::<i64>()
            })
            .sum::<i64>()
    };
    while upper(stride) > budget {
        stride *= 2
    }
    loop {
        if let Some(mesh) = build_stride(scene, assets, quality, stride, cancel)? {
            return Ok(mesh);
        }
        stride *= 2;
    }
}
fn build_stride(
    scene: &Scene,
    assets: &Assets,
    quality: Quality,
    stride: i64,
    cancel: &AtomicBool,
) -> Result<Option<Mesh>> {
    check(cancel)?;
    let mut cells = HashMap::new();
    let mut overlap_budget = 64_000_000usize;
    let mut min = I64Vec3::splat(i64::MAX);
    let mut max = I64Vec3::splat(i64::MIN);
    for (i, r) in scene.regions.iter().enumerate() {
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
        // Later regions replace even with air. Mark intersecting runs once instead of
        // searching every later region for every voxel in a large base region.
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
                        check(cancel)?
                    }
                    let offset = (y * sz + z) * sx;
                    covered[offset + lo[0]..offset + hi[0]].fill(true);
                }
            }
        }
        for (n, &state) in r.blocks.iter().enumerate() {
            if n % 4096 == 0 {
                check(cancel)?
            }
            if state == 0 || covered.get(n) == Some(&true) {
                continue;
            }
            let p = I64Vec3::new(
                i64::from(r.min[0]) + (n % sx) as i64,
                i64::from(r.min[1]) + (n / sx / sz) as i64,
                i64::from(r.min[2]) + (n / sx % sz) as i64,
            );
            min = min.min(p);
            max = max.max(p + I64Vec3::ONE);
            let cell = p.div_euclid(I64Vec3::splat(stride));
            // Use the representative material closest to the camera in coarse cells.
            let distance = p.element_sum();
            let sample = cells.entry(cell).or_insert((state, distance));
            if distance > sample.1 {
                *sample = (state, distance)
            }
        }
    }
    let mut mesh = Mesh {
        vertices: Vec::new(),
        indices: Vec::new(),
        opaque_indices: 0,
    };
    if cells.is_empty() {
        return Ok(Some(mesh));
    }
    let span = (max - min).as_dvec3();
    let center = min.as_dvec3() + span * 0.5;
    let extent = span.dot(RIGHT.abs()).max(span.dot(UP.abs())).max(1.) * 0.5 / 0.91;
    let depth_span = span.dot(EYE.as_dvec3()) + 4.;
    let mut palette = HashMap::new();
    let mut model_quads = 0usize;
    let mut glass = Vec::new();
    let mut keys = cells.iter().collect::<Vec<_>>();
    keys.sort_unstable_by_key(|(p, _)| (p.y, p.z, p.x));
    // Resolve all used states before neighbour tests, independent of traversal order.
    for (_, state) in &keys {
        if let std::collections::hash_map::Entry::Vacant(entry) = palette.entry(state.0) {
            check(cancel)?;
            let spec = scene
                .palette
                .get(state.0 as usize)
                .ok_or_else(|| anyhow::anyhow!("invalid global state"))?;
            let m = if stride == 1 && model_quads < 100_000 {
                assets.model(spec)
            } else {
                let mut m = assets.unit_cube(spec);
                if stride > 1 {
                    for f in &mut m.faces {
                        f.color = base_color(&spec.name);
                        f.color[3] = 255;
                        f.tile = 0
                    }
                    m.opaque_cube = true;
                }
                std::sync::Arc::new(m)
            };
            model_quads += m.faces.len();
            entry.insert(m);
        }
    }
    for (i, (&cell, &(state, _))) in keys.into_iter().enumerate() {
        if i % 128 == 0 {
            check(cancel)?
        }
        let origin = (cell * stride).max(min);
        let scale = ((cell * stride + I64Vec3::splat(stride)).min(max) - origin).as_dvec3();
        let model: &Model = &palette[&state];
        for face in &model.faces {
            if face.normal.dot(EYE) <= 0.0001 {
                continue;
            }
            let occludes =
                |id: &u32| -> bool { stride > 1 || palette.get(id).is_some_and(|m| m.opaque_cube) };
            if let Some(dir) = face.cull {
                let neighbour = cell + I64Vec3::from_array(dir.map(i64::from));
                if let Some((id, _)) = cells.get(&neighbour) {
                    if occludes(id) {
                        continue;
                    }
                }
            }
            if mesh.vertices.len() / 4 >= MAX_QUADS {
                return Ok(None);
            }
            let light = 0.58 + 0.42 * face.normal.dot(Vec3::new(0.20, 0.93, 0.30)).max(0.);
            let base = mesh.vertices.len() as u32;
            let mut depth = 0.;
            for (idx, p) in face.points.iter().enumerate() {
                let local = origin.as_dvec3() - center + p.as_dvec3() * scale;
                let z =
                    (0.5 - local.dot(EYE.as_dvec3()) / depth_span).clamp(0.00001, 0.99999) as f32;
                depth += z;
                let mut color = face.color;
                let mut shade = light;
                // Darken lower vertices beside an elevated neighbour for a contact-shadow cue.
                if quality == Quality::Detailed
                    && p.y < 0.51
                    && cells.contains_key(&(cell + I64Vec3::Y))
                {
                    shade *= 0.88;
                }
                for c in &mut color[..3] {
                    *c = (f32::from(*c) * shade).round() as u8
                }
                mesh.vertices.push(Vertex {
                    p: [
                        (local.dot(RIGHT) / extent) as f32,
                        (local.dot(UP) / extent) as f32,
                        z,
                    ],
                    uv: assets.uv(face.tile, face.uv[idx]),
                    color,
                });
            }
            if face.color[3] < 255 || assets.alpha[face.tile as usize] == Alpha::Blend {
                glass.push((depth, base))
            } else {
                quad(&mut mesh.indices, base)
            }
        }
    }
    mesh.opaque_indices = mesh.indices.len() as u32;
    glass.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    for (_, b) in glass {
        quad(&mut mesh.indices, b)
    }
    ensure!(mesh.indices.len() < u32::MAX as usize, "mesh too large");
    Ok(Some(mesh))
}
fn quad(indices: &mut Vec<u32>, b: u32) {
    indices.extend([b, b + 1, b + 2, b, b + 2, b + 3]);
}
