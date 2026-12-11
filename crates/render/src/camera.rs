//! Orbit about a fixed point on the build. Only the viewport and camera change
//! between frames; hidden neighbours have already been removed from the mesh.
use crate::{check, mesh::quad, Mesh, FRAME_FILL};
use anyhow::Result;
use glam::{Mat4, Vec2, Vec3, Vec3Swizzles, Vec4};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The default view looks 10° below true isometric (35.26°), which shows more
/// of a build's sides. The thumbnail mesher's view vectors match this pitch.
pub(crate) const DEFAULT_PITCH: f32 = 0.615_479_7 - std::f32::consts::PI / 18.;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Camera {
    yaw: f32,
    pitch: f32,
    zoom: f32,
    pan: Vec2,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            yaw: std::f32::consts::FRAC_PI_4,
            pitch: DEFAULT_PITCH,
            zoom: 1.,
            pan: Vec2::ZERO,
        }
    }
}

impl Camera {
    pub fn orbit(&mut self, dx: f32, dy: f32) {
        self.yaw = (self.yaw - dx * 0.008).rem_euclid(std::f32::consts::TAU);
        self.pitch = (self.pitch + dy * 0.008).clamp(-1.56, 1.56);
    }

    /// Move the image by a fraction of the pane width and height (positive y down).
    pub fn pan(&mut self, dx: f32, dy: f32) {
        self.pan = (self.pan + Vec2::new(dx, -dy)).clamp(Vec2::splat(-32.), Vec2::splat(32.));
    }

    pub fn zoom(&mut self, wheel_steps: f32) {
        self.zoom = (self.zoom * 1.2_f32.powf(wheel_steps)).clamp(0.05, 32.);
    }

    /// The horizontal world axis (0 = X, 2 = Z) closest to the screen's
    /// rightward direction, and whether that axis increases to the right.
    /// The X axis wins the tie at 45° yaw, including the default view.
    pub fn screen_right_axis(&self) -> (usize, bool) {
        let (right, _, _) = self.basis();
        if right.x.abs() + 1e-4 >= right.z.abs() {
            (0, right.x > 0.)
        } else {
            (2, right.z > 0.)
        }
    }

    pub(crate) fn basis(&self) -> (Vec3, Vec3, Vec3) {
        let (sy, cy) = self.yaw.sin_cos();
        let (sp, cp) = self.pitch.sin_cos();
        let right = Vec3::new(cy, 0., -sy);
        let eye = Vec3::new(sy * cp, sp, cy * cp);
        (right, eye.cross(right), eye)
    }
}

pub struct OrbitMesh {
    pub(crate) mesh: Mesh,
    id: u64,
    pub(crate) target: Vec3,
    pub(crate) fit_span: Vec2,
    depth_span: f32,
    // A face's mean depth and outward normal determine visibility and sort order in the blend pass.
    glass: Vec<(Vec3, Vec3, u32)>,
}

pub(crate) struct Projection {
    pub transform: Mat4,
    pub eye: Vec3,
    pub mesh_id: u64,
    pub glass_indices: Vec<u32>,
}

impl Projection {
    #[inline]
    pub(crate) fn visible_buckets(&self) -> [bool; 7] {
        const EPS: f32 = 1e-6;
        [
            self.eye.x > EPS,
            self.eye.x < -EPS,
            self.eye.y > EPS,
            self.eye.y < -EPS,
            self.eye.z > EPS,
            self.eye.z < -EPS,
            true,
        ]
    }
}

impl OrbitMesh {
    pub(crate) fn new(mesh: Mesh, cancel: &AtomicBool) -> Result<Self> {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        let (right, up, eye) = Camera::default().basis();
        let mut low = Vec3::splat(f32::INFINITY);
        let mut high = -low;
        for chunk in mesh.vertices.chunks(4096) {
            check(cancel)?;
            for v in chunk {
                let p = Vec3::from(v.p);
                let rotated = Vec3::new(p.dot(right), p.dot(up), p.dot(eye));
                low = low.min(rotated);
                high = high.max(rotated);
            }
        }
        if mesh.vertices.is_empty() {
            low = Vec3::splat(-0.5);
            high = -low;
        }
        let mid = (low + high) * 0.5;
        let span = high - low;
        let glass = mesh.indices[mesh.opaque_indices as usize..]
            .as_chunks::<6>()
            .0
            .iter()
            .map(|q| {
                let b0 = q[0] as usize;
                let p0 = Vec3::from(mesh.vertices[b0].p);
                let p1 = Vec3::from(mesh.vertices[q[1] as usize].p);
                let p2 = Vec3::from(mesh.vertices[q[2] as usize].p);
                let center = (p0 + p2) * 0.5;
                let normal = (p1 - p0).cross(p2 - p0);
                (center, normal, q[0])
            })
            .collect();
        Ok(Self {
            mesh,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            target: right * mid.x + up * mid.y + eye * mid.z,
            fit_span: span.xy().max(Vec2::splat(0.001)),
            depth_span: span.length().max(0.001) * 1.01,
            glass,
        })
    }

    /// Use `frame`'s orbit target and fit, so a slice of a build stays where
    /// the same blocks appear in the whole build's view.
    pub(crate) fn reframe(mut self, frame: &OrbitMesh) -> Self {
        self.target = frame.target;
        self.fit_span = frame.fit_span;
        self.depth_span = frame.depth_span;
        self
    }

    pub(crate) fn project(&self, camera: Camera, [width, height]: [u32; 2]) -> Projection {
        let (right, up, eye) = camera.basis();
        let viewport = Vec2::new(width as f32, height as f32);
        let scale = (viewport / self.fit_span).min_element() * FRAME_FILL * camera.zoom;
        let x = right * (2. * scale / viewport.x);
        let y = up * (2. * scale / viewport.y);
        let z = -eye / self.depth_span;
        let transform = Mat4::from_cols(
            x.extend(2. * camera.pan.x - x.dot(self.target)),
            y.extend(2. * camera.pan.y - y.dot(self.target)),
            z.extend(0.5 - z.dot(self.target)),
            Vec4::W,
        )
        .transpose();
        let mut sorted: Vec<_> = self
            .glass
            .iter()
            .filter(|&&(_, normal, _)| normal.dot(eye) > 0.)
            .map(|&(center, _, base)| (center.dot(eye), base))
            .collect();
        sorted.sort_unstable_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)));
        let mut glass_indices = Vec::with_capacity(6 * sorted.len());
        for (_, base) in sorted {
            quad(&mut glass_indices, base);
        }
        Projection {
            transform,
            eye,
            mesh_id: self.id,
            glass_indices,
        }
    }
}

impl Projection {
    /// The software rasterizer consumes clip-space vertices. Match the GPU's
    /// back-face culling before binning quads, including in the glass pass.
    #[cfg(test)]
    pub(crate) fn software_mesh(&self, mesh: &Mesh, cancel: &AtomicBool) -> Result<Mesh> {
        let mut vertices = Vec::with_capacity(mesh.vertices.len());
        for chunk in mesh.vertices.chunks(4096) {
            check(cancel)?;
            vertices.extend(chunk.iter().map(|v| {
                let p = self.transform.transform_point3(v.p.into()).to_array();
                crate::mesh::Vertex { p, ..*v }
            }));
        }
        let mut indices = Vec::with_capacity(mesh.indices.len() / 2);
        let mut visible = |range: &[u32]| -> Result<u32> {
            for (i, face) in range.as_chunks::<6>().0.iter().enumerate() {
                if i % 4096 == 0 {
                    check(cancel)?;
                }
                let point = |k: usize| Vec3::from(vertices[face[k] as usize].p).xy();
                let a = point(0);
                if (point(1) - a).perp_dot(point(2) - a) > 0. {
                    indices.extend_from_slice(face);
                }
            }
            Ok(indices.len() as u32)
        };
        let solid_indices = visible(&mesh.indices[..mesh.solid_indices as usize])?;
        let opaque_indices =
            visible(&mesh.indices[mesh.solid_indices as usize..mesh.opaque_indices as usize])?;
        visible(&self.glass_indices)?;
        Ok(Mesh {
            vertices,
            indices,
            solid_indices,
            opaque_indices,
            solid_buckets: crate::mesh::empty_buckets(),
            cutout_buckets: crate::mesh::empty_buckets(),
            has_orbit_buckets: false,
            origin: mesh.origin,
        })
    }
}
