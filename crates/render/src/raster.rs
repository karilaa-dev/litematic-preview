//! Headless Windows hosts may not expose a graphics adapter. Use the same prepared
//! triangles, linear orthographic interpolation, depth test and premultiplied blend.
use crate::{
    assets::{Assets, WIDTH},
    check,
    mesh::{Mesh, Vertex},
};
use anyhow::Result;
use glam::Vec2;
use std::sync::atomic::AtomicBool;
pub(crate) fn draw(
    mesh: &Mesh,
    assets: &Assets,
    size: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let mut out = vec![0; (size * size * 4) as usize];
    let mut depth = vec![1.; (size * size) as usize];
    let height = assets.pixels.len() / (4 * WIDTH);
    let screen = |v: &Vertex| Vec2::new(v.p[0] + 1., 1. - v.p[1]) * (size as f32 * 0.5);
    for (i, tri) in mesh.indices.as_chunks::<3>().0.iter().enumerate() {
        if i % 256 == 0 {
            check(cancel)?
        }
        let v = [
            &mesh.vertices[tri[0] as usize],
            &mesh.vertices[tri[1] as usize],
            &mesh.vertices[tri[2] as usize],
        ];
        let [a, b, c] = v.map(screen);
        let area = (b - a).perp_dot(c - a);
        if area.abs() < 1e-7 {
            continue;
        }
        // Give exactly one triangle ownership of a shared boundary pixel.
        let inclusive = [c - b, a - c, b - a].map(|edge| {
            let edge = edge * area.signum();
            edge.y < 0. || (edge.y == 0. && edge.x > 0.)
        });
        let min = a.min(b).min(c).floor().max(Vec2::ZERO).as_uvec2();
        let max = a
            .max(b)
            .max(c)
            .ceil()
            .min(Vec2::splat(size as f32))
            .as_uvec2();
        for y in min.y..max.y {
            if y % 64 == 0 {
                check(cancel)?
            }
            for x in min.x..max.x {
                let p = Vec2::new(x as f32 + 0.5, y as f32 + 0.5);
                let w = [
                    (b - p).perp_dot(c - p) / area,
                    (c - p).perp_dot(a - p) / area,
                    (a - p).perp_dot(b - p) / area,
                ];
                if w.iter()
                    .zip(inclusive)
                    .any(|(&t, included)| t < 0. || (t == 0. && !included))
                {
                    continue;
                }
                let interp = |value: [f32; 3]| w[0] * value[0] + w[1] * value[1] + w[2] * value[2];
                let z = interp(v.map(|v| v.p[2]));
                let pixel = (y * size + x) as usize;
                if z > depth[pixel] {
                    continue;
                }
                let u = (interp(v.map(|v| v.uv[0])) * WIDTH as f32) as usize;
                let t = (interp(v.map(|v| v.uv[1])) * height as f32) as usize;
                let tex = &assets.pixels[(t.min(height - 1) * WIDTH + u.min(WIDTH - 1)) * 4..][..4];
                let rgba: [f32; 4] = std::array::from_fn(|c| {
                    f32::from(tex[c]) * interp(v.map(|v| f32::from(v.color[c]))) / 255.
                });
                let alpha = rgba[3] / 255.;
                if alpha < 0.01 {
                    continue;
                }
                let dst = &mut out[pixel * 4..][..4];
                for c in 0..3 {
                    dst[c] = (rgba[c] * alpha + f32::from(dst[c]) * (1. - alpha)).round() as u8
                }
                dst[3] = (rgba[3] + f32::from(dst[3]) * (1. - alpha)).round() as u8;
                if i * 3 < (mesh.opaque_indices as usize) {
                    depth[pixel] = z
                }
            }
        }
    }
    Ok(out)
}
