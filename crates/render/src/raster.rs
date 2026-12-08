//! Headless Windows hosts may not expose a graphics adapter. Use the same prepared
//! triangles/quads, linear orthographic interpolation, depth test and premultiplied blend.
//! Uses L1-cache tiling, watertight convex quad & triangle scanline walking, no-gather AVX2
//! solid/gradient shading, and a reusable worker pool joined cleanly on drop.
use crate::{
    assets::{Assets, WIDTH},
    check,
    mesh::{Mesh, Vertex},
};
use anyhow::Result;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex, OnceLock,
};

const LAYER_SOLID: u8 = 0;
const LAYER_CUTOUT: u8 = 1;
const LAYER_BLEND: u8 = 2;

/// Output tile edge in final pixels (32 -> 64x64 sample tile at scale=2 = 32 KiB color+depth in L1).
const TILE_OUT: usize = 32;

// ---------------------------------------------------------------------------
// Reusable scoped worker pool (lazily started, synchronously joined on Drop)
// ---------------------------------------------------------------------------

struct Job {
    data: *const (),
    call: unsafe fn(*const (), usize),
}
// SAFETY: `Job` is only invoked while the caller's `run()` frame holds `&F` (where `F: Sync`)
// alive and blocks until every worker finishes before returning or unwinding.
unsafe impl Send for Job {}

struct PoolState {
    generation: u64,
    shutdown: bool,
    job: Option<Job>,
    active_workers: usize,
    remaining: usize,
}

struct PoolShared {
    state: Mutex<PoolState>,
    wake_workers: Condvar,
    wake_main: Condvar,
}

pub(crate) struct WorkerPool {
    shared: Arc<PoolShared>,
    handles: Vec<std::thread::JoinHandle<()>>,
}

impl WorkerPool {
    pub fn new() -> Self {
        let total = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(1)
            .min(16);
        let bg = total.saturating_sub(1);
        let shared = Arc::new(PoolShared {
            state: Mutex::new(PoolState {
                generation: 0,
                shutdown: false,
                job: None,
                active_workers: 0,
                remaining: 0,
            }),
            wake_workers: Condvar::new(),
            wake_main: Condvar::new(),
        });
        let mut handles = Vec::with_capacity(bg);
        for worker_id in 1..=bg {
            let s = shared.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("litematic-raster-{worker_id}"))
                .spawn(move || worker_loop(worker_id, s))
            {
                handles.push(h);
            }
        }
        Self { shared, handles }
    }

    pub fn max_threads(&self) -> usize {
        self.handles.len() + 1
    }

    pub fn run<F: Fn(usize) + Sync>(&self, requested_threads: usize, f: &F) {
        let n = requested_threads.min(self.max_threads()).max(1);
        if n <= 1 {
            f(0);
            return;
        }
        unsafe fn invoke<F: Fn(usize) + Sync>(ptr: *const (), id: usize) {
            (*(ptr as *const F))(id);
        }
        let bg = n - 1;
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.job = Some(Job {
                data: (f as *const F).cast(),
                call: invoke::<F>,
            });
            st.active_workers = bg;
            st.remaining = bg;
            st.generation = st.generation.wrapping_add(1);
            self.shared.wake_workers.notify_all();
        }
        let main_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(0)));
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.remaining > 0 {
                st = self
                    .shared
                    .wake_main
                    .wait(st)
                    .unwrap_or_else(|e| e.into_inner());
            }
            st.job = None;
            st.active_workers = 0;
        }
        if let Err(payload) = main_res {
            std::panic::resume_unwind(payload);
        }
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        {
            let mut st = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.shutdown = true;
            self.shared.wake_workers.notify_all();
        }
        for h in self.handles.drain(..) {
            let _ = h.join();
        }
    }
}

fn worker_loop(worker_id: usize, shared: Arc<PoolShared>) {
    let mut seen_gen = 0u64;
    loop {
        let job = {
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            while !st.shutdown && st.generation == seen_gen {
                st = shared
                    .wake_workers
                    .wait(st)
                    .unwrap_or_else(|e| e.into_inner());
            }
            if st.shutdown {
                return;
            }
            seen_gen = st.generation;
            if worker_id <= st.active_workers {
                st.job.as_ref().map(|j| (j.data, j.call))
            } else {
                None
            }
        };
        if let Some((data, call)) = job {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
                call(data, worker_id);
            }));
            let mut st = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            st.remaining -= 1;
            if st.remaining == 0 {
                shared.wake_main.notify_one();
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Primitive setup (supports both convex planar quads and single triangles)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct ColorGrad {
    r_0: f32,
    dr_dx: f32,
    dr_dy: f32,
    g_0: f32,
    dg_dx: f32,
    dg_dy: f32,
    b_0: f32,
    db_dx: f32,
    db_dy: f32,
    a_0: f32,
    da_dx: f32,
    da_dy: f32,
}

#[derive(Clone, Copy)]
struct PrimSetup {
    min_x: u16,
    min_y: u16,
    max_x: u16,
    max_y: u16,
    /// For quads: 4 vertices in screen CW order rotated so `pts[0]` is topmost `(min y, min x)`.
    /// For tris: 3 vertices sorted by `(y, x)` ascending (`pts[3]` unused).
    pts: [[f32; 2]; 4],
    /// Plane equations relative to `(min_x + 0.5, min_y + 0.5)`.
    z_0: f32,
    dz_dx: f32,
    dz_dy: f32,
    u_0: f32,
    du_dx: f32,
    du_dy: f32,
    v_0: f32,
    dv_dx: f32,
    dv_dy: f32,
    flat_color: [u8; 4],
    grad_idx: u32,
    /// Bits 0..1: layer; bit 2: `is_quad`.
    flags: u8,
}

#[inline(always)]
fn div255_round(v: u32) -> u8 {
    ((v + 128 + ((v + 128) >> 8)) >> 8) as u8
}

#[inline(always)]
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn build_plane(
    v0: &Vertex,
    v1: &Vertex,
    v2: &Vertex,
    ax: f32,
    ay: f32,
    bx: f32,
    by: f32,
    cx: f32,
    cy: f32,
    min_x: f32,
    min_y: f32,
    inv_area: f32,
    tex_w: f32,
    tex_h: f32,
    is_flat: bool,
) -> (
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    f32,
    Option<ColorGrad>,
) {
    let de1_dx = (cy - ay) * inv_area;
    let de1_dy = (ax - cx) * inv_area;
    let de2_dx = (ay - by) * inv_area;
    let de2_dy = (bx - ax) * inv_area;

    let ox = (min_x + 0.5) - ax;
    let oy = (min_y + 0.5) - ay;
    let interp_plane = |f0: f32, f1: f32, f2: f32| -> (f32, f32, f32) {
        let df1 = f1 - f0;
        let df2 = f2 - f0;
        let df_dx = de1_dx * df1 + de2_dx * df2;
        let df_dy = de1_dy * df1 + de2_dy * df2;
        (f0 + df_dx * ox + df_dy * oy, df_dx, df_dy)
    };

    let (z_0, dz_dx, dz_dy) = interp_plane(v0.p[2], v1.p[2], v2.p[2]);
    let (u_0, du_dx, du_dy) = interp_plane(v0.uv[0] * tex_w, v1.uv[0] * tex_w, v2.uv[0] * tex_w);
    let (v_0, dv_dx, dv_dy) = interp_plane(v0.uv[1] * tex_h, v1.uv[1] * tex_h, v2.uv[1] * tex_h);

    let grad = if is_flat {
        None
    } else {
        let (r_0, dr_dx, dr_dy) = interp_plane(
            f32::from(v0.color[0]),
            f32::from(v1.color[0]),
            f32::from(v2.color[0]),
        );
        let (g_0, dg_dx, dg_dy) = interp_plane(
            f32::from(v0.color[1]),
            f32::from(v1.color[1]),
            f32::from(v2.color[1]),
        );
        let (b_0, db_dx, db_dy) = interp_plane(
            f32::from(v0.color[2]),
            f32::from(v1.color[2]),
            f32::from(v2.color[2]),
        );
        let (a_0, da_dx, da_dy) = interp_plane(
            f32::from(v0.color[3]),
            f32::from(v1.color[3]),
            f32::from(v2.color[3]),
        );
        Some(ColorGrad {
            r_0,
            dr_dx,
            dr_dy,
            g_0,
            dg_dx,
            dg_dy,
            b_0,
            db_dx,
            db_dy,
            a_0,
            da_dx,
            da_dy,
        })
    };

    (
        z_0, dz_dx, dz_dy, u_0, du_dx, du_dy, v_0, dv_dx, dv_dy, grad,
    )
}

/// Try to set up a parallelogram quad `[v0, v1, v2, v3]` as a single primitive.
#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn try_build_quad(
    v0: &Vertex,
    v1: &Vertex,
    v2: &Vertex,
    v3: &Vertex,
    half: f32,
    samples: u32,
    tex_w: f32,
    tex_h: f32,
    layer: u8,
) -> Option<(PrimSetup, Option<ColorGrad>)> {
    // Check parallelogram geometry & linear attribute coplanarity.
    let ax = (v0.p[0] + 1.0) * half;
    let ay = (1.0 - v0.p[1]) * half;
    let bx = (v1.p[0] + 1.0) * half;
    let by = (1.0 - v1.p[1]) * half;
    let cx = (v2.p[0] + 1.0) * half;
    let cy = (1.0 - v2.p[1]) * half;
    let dx = (v3.p[0] + 1.0) * half;
    let dy = (1.0 - v3.p[1]) * half;

    if (ax + cx - bx - dx).abs() > 1e-3 || (ay + cy - by - dy).abs() > 1e-3 {
        return None;
    }
    if (v0.p[2] + v2.p[2] - v1.p[2] - v3.p[2]).abs() > 1e-5
        || (v0.uv[0] + v2.uv[0] - v1.uv[0] - v3.uv[0]).abs() > 1e-5
        || (v0.uv[1] + v2.uv[1] - v1.uv[1] - v3.uv[1]).abs() > 1e-5
    {
        return None;
    }
    for c in 0..4 {
        if i16::from(v0.color[c]) + i16::from(v2.color[c])
            != i16::from(v1.color[c]) + i16::from(v3.color[c])
        {
            return None;
        }
    }

    let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
    if area.abs() < 1e-7 {
        return None;
    }

    let max_f = samples as f32;
    let min_x = ax.min(bx).min(cx).min(dx).floor().max(0.0);
    let min_y = ay.min(by).min(cy).min(dy).floor().max(0.0);
    let max_x = ax.max(bx).max(cx).max(dx).ceil().min(max_f);
    let max_y = ay.max(by).max(cy).max(dy).ceil().min(max_f);
    if min_x >= max_x || min_y >= max_y {
        return None;
    }

    let is_flat = v0.color == v1.color && v0.color == v2.color;
    let (z_0, dz_dx, dz_dy, u_0, du_dx, du_dy, v_0, dv_dx, dv_dy, grad) = build_plane(
        v0,
        v1,
        v2,
        ax,
        ay,
        bx,
        by,
        cx,
        cy,
        min_x,
        min_y,
        area.recip(),
        tex_w,
        tex_h,
        is_flat,
    );

    // Orient vertices in screen-CW order (area > 0 in Y-down coordinates), then rotate
    // so `pts[0]` is the topmost vertex (min y, tie-break min x).
    let mut pts = if area > 0.0 {
        [[ax, ay], [bx, by], [cx, cy], [dx, dy]]
    } else {
        [[ax, ay], [dx, dy], [cx, cy], [bx, by]]
    };
    let mut top = 0usize;
    for k in 1..4 {
        if pts[k][1] < pts[top][1] || (pts[k][1] == pts[top][1] && pts[k][0] < pts[top][0]) {
            top = k;
        }
    }
    pts.rotate_left(top);

    Some((
        PrimSetup {
            min_x: min_x as u16,
            min_y: min_y as u16,
            max_x: max_x as u16,
            max_y: max_y as u16,
            pts,
            z_0,
            dz_dx,
            dz_dy,
            u_0,
            du_dx,
            du_dy,
            v_0,
            dv_dx,
            dv_dy,
            flat_color: v0.color,
            grad_idx: u32::MAX,
            flags: layer | 4,
        },
        grad,
    ))
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn build_tri(
    v0: &Vertex,
    v1: &Vertex,
    v2: &Vertex,
    half: f32,
    samples: u32,
    tex_w: f32,
    tex_h: f32,
    layer: u8,
) -> Option<(PrimSetup, Option<ColorGrad>)> {
    let ax = (v0.p[0] + 1.0) * half;
    let ay = (1.0 - v0.p[1]) * half;
    let bx = (v1.p[0] + 1.0) * half;
    let by = (1.0 - v1.p[1]) * half;
    let cx = (v2.p[0] + 1.0) * half;
    let cy = (1.0 - v2.p[1]) * half;

    let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
    if area.abs() < 1e-7 {
        return None;
    }

    let max_f = samples as f32;
    let min_x = ax.min(bx).min(cx).floor().max(0.0);
    let min_y = ay.min(by).min(cy).floor().max(0.0);
    let max_x = ax.max(bx).max(cx).ceil().min(max_f);
    let max_y = ay.max(by).max(cy).ceil().min(max_f);
    if min_x >= max_x || min_y >= max_y {
        return None;
    }

    let is_flat = v0.color == v1.color && v0.color == v2.color;
    let (z_0, dz_dx, dz_dy, u_0, du_dx, du_dy, v_0, dv_dx, dv_dy, grad) = build_plane(
        v0,
        v1,
        v2,
        ax,
        ay,
        bx,
        by,
        cx,
        cy,
        min_x,
        min_y,
        area.recip(),
        tex_w,
        tex_h,
        is_flat,
    );

    let mut p0 = [ax, ay];
    let mut p1 = [bx, by];
    let mut p2 = [cx, cy];
    if p1[1] < p0[1] || (p1[1] == p0[1] && p1[0] < p0[0]) {
        std::mem::swap(&mut p0, &mut p1);
    }
    if p2[1] < p1[1] || (p2[1] == p1[1] && p2[0] < p1[0]) {
        std::mem::swap(&mut p1, &mut p2);
    }
    if p1[1] < p0[1] || (p1[1] == p0[1] && p1[0] < p0[0]) {
        std::mem::swap(&mut p0, &mut p1);
    }
    if p2[1] <= p0[1] {
        return None;
    }

    Some((
        PrimSetup {
            min_x: min_x as u16,
            min_y: min_y as u16,
            max_x: max_x as u16,
            max_y: max_y as u16,
            pts: [p0, p1, p2, [0.0, 0.0]],
            z_0,
            dz_dx,
            dz_dy,
            u_0,
            du_dx,
            du_dy,
            v_0,
            dv_dx,
            dv_dy,
            flat_color: v0.color,
            grad_idx: u32::MAX,
            flags: layer,
        },
        grad,
    ))
}

// ---------------------------------------------------------------------------
// AVX2 no-gather solid & contact-shadowed span fillers
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn fill_solid_flat_avx2(
    depth_row: &mut [f32],
    color_row: &mut [u32],
    mut z: f32,
    dz_dx: f32,
    mut u: f32,
    du_dx: f32,
    mut v: f32,
    dv_dx: f32,
    cr: u32,
    cg: u32,
    cb: u32,
    tex_pixels: &[u8],
    tex_h_m1: i32,
) {
    use std::arch::x86_64::*;

    const { assert!(WIDTH == 1024) };
    let len = depth_row.len();
    let depth_ptr = depth_row.as_mut_ptr();
    let color_ptr = color_row.as_mut_ptr();
    let tex_u32_ptr = tex_pixels.as_ptr().cast::<i32>();

    let mut i = 0usize;
    if len >= 8 {
        let step_f = _mm256_setr_ps(0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0);
        let mut z_vec = _mm256_add_ps(
            _mm256_set1_ps(z),
            _mm256_mul_ps(_mm256_set1_ps(dz_dx), step_f),
        );
        let dz8 = _mm256_set1_ps(dz_dx * 8.0);
        let mut u_vec = _mm256_add_ps(
            _mm256_set1_ps(u),
            _mm256_mul_ps(_mm256_set1_ps(du_dx), step_f),
        );
        let du8 = _mm256_set1_ps(du_dx * 8.0);
        let mut v_vec = _mm256_add_ps(
            _mm256_set1_ps(v),
            _mm256_mul_ps(_mm256_set1_ps(dv_dx), step_f),
        );
        let dv8 = _mm256_set1_ps(dv_dx * 8.0);

        let zero_i = _mm256_setzero_si256();
        let max_u = _mm256_set1_epi32((WIDTH - 1) as i32);
        let max_v = _mm256_set1_epi32(tex_h_m1);
        let cr16 = cr as i16;
        let cg16 = cg as i16;
        let cb16 = cb as i16;
        let color16 = _mm256_setr_epi16(
            cr16, cg16, cb16, 255, cr16, cg16, cb16, 255, cr16, cg16, cb16, 255, cr16, cg16, cb16,
            255,
        );
        let c128 = _mm256_set1_epi16(128);
        let alpha_ff = _mm256_set1_epi32(0xFF00_0000_u32 as i32);

        while i + 8 <= len {
            let d_cur = _mm256_loadu_ps(depth_ptr.add(i));
            let cmp = _mm256_cmp_ps::<_CMP_LE_OQ>(z_vec, d_cur);
            let mask = _mm256_movemask_ps(cmp);
            if mask != 0 {
                let tx =
                    _mm256_min_epi32(_mm256_max_epi32(_mm256_cvttps_epi32(u_vec), zero_i), max_u);
                let ty =
                    _mm256_min_epi32(_mm256_max_epi32(_mm256_cvttps_epi32(v_vec), zero_i), max_v);
                let tidx = _mm256_add_epi32(_mm256_slli_epi32::<10>(ty), tx);
                let mut idx_arr = [0i32; 8];
                _mm256_storeu_si256(idx_arr.as_mut_ptr().cast(), tidx);

                if mask == 0xFF {
                    let load_px = |idx: i32| -> i32 {
                        std::ptr::read_unaligned(tex_u32_ptr.add(idx as usize))
                    };
                    let tex = _mm256_setr_epi32(
                        load_px(idx_arr[0]),
                        load_px(idx_arr[1]),
                        load_px(idx_arr[2]),
                        load_px(idx_arr[3]),
                        load_px(idx_arr[4]),
                        load_px(idx_arr[5]),
                        load_px(idx_arr[6]),
                        load_px(idx_arr[7]),
                    );
                    let lo = _mm256_unpacklo_epi8(tex, zero_i);
                    let hi = _mm256_unpackhi_epi8(tex, zero_i);
                    let lo_p = _mm256_add_epi16(_mm256_mullo_epi16(lo, color16), c128);
                    let lo_r = _mm256_srli_epi16::<8>(_mm256_add_epi16(
                        lo_p,
                        _mm256_srli_epi16::<8>(lo_p),
                    ));
                    let hi_p = _mm256_add_epi16(_mm256_mullo_epi16(hi, color16), c128);
                    let hi_r = _mm256_srli_epi16::<8>(_mm256_add_epi16(
                        hi_p,
                        _mm256_srli_epi16::<8>(hi_p),
                    ));
                    let packed = _mm256_or_si256(_mm256_packus_epi16(lo_r, hi_r), alpha_ff);
                    _mm256_storeu_si256(color_ptr.add(i).cast(), packed);
                    _mm256_storeu_ps(depth_ptr.add(i), z_vec);
                } else {
                    let mut z_arr = [0.0f32; 8];
                    _mm256_storeu_ps(z_arr.as_mut_ptr(), z_vec);
                    let mut m = mask as u32;
                    while m != 0 {
                        let k = m.trailing_zeros() as usize;
                        m &= m - 1;
                        let off = (idx_arr[k] as usize) * 4;
                        let r = div255_round(u32::from(*tex_pixels.get_unchecked(off)) * cr);
                        let g = div255_round(u32::from(*tex_pixels.get_unchecked(off + 1)) * cg);
                        let b = div255_round(u32::from(*tex_pixels.get_unchecked(off + 2)) * cb);
                        *color_ptr.add(i + k) = u32::from_ne_bytes([r, g, b, 255]);
                        *depth_ptr.add(i + k) = z_arr[k];
                    }
                }
            }
            z_vec = _mm256_add_ps(z_vec, dz8);
            u_vec = _mm256_add_ps(u_vec, du8);
            v_vec = _mm256_add_ps(v_vec, dv8);
            i += 8;
        }
        let fi = i as f32;
        z += dz_dx * fi;
        u += du_dx * fi;
        v += dv_dx * fi;
    }

    let tex_h_m1_u = tex_h_m1 as usize;
    while i < len {
        if z <= *depth_ptr.add(i) {
            let tx = (u as usize).min(WIDTH - 1);
            let ty = (v as usize).min(tex_h_m1_u);
            let off = ((ty << 10) + tx) * 4;
            let r = div255_round(u32::from(*tex_pixels.get_unchecked(off)) * cr);
            let g = div255_round(u32::from(*tex_pixels.get_unchecked(off + 1)) * cg);
            let b = div255_round(u32::from(*tex_pixels.get_unchecked(off + 2)) * cb);
            *color_ptr.add(i) = u32::from_ne_bytes([r, g, b, 255]);
            *depth_ptr.add(i) = z;
        }
        z += dz_dx;
        u += du_dx;
        v += dv_dx;
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn fill_solid_grad_avx2(
    depth_row: &mut [f32],
    color_row: &mut [u32],
    mut z: f32,
    dz_dx: f32,
    mut u: f32,
    du_dx: f32,
    mut v: f32,
    dv_dx: f32,
    mut cr: f32,
    dr_dx: f32,
    mut cg: f32,
    dg_dx: f32,
    mut cb: f32,
    db_dx: f32,
    tex_pixels: &[u8],
    tex_h_m1: i32,
) {
    use std::arch::x86_64::*;

    const { assert!(WIDTH == 1024) };
    let len = depth_row.len();
    let depth_ptr = depth_row.as_mut_ptr();
    let color_ptr = color_row.as_mut_ptr();
    let tex_u32_ptr = tex_pixels.as_ptr().cast::<i32>();

    let mut i = 0usize;
    if len >= 8 {
        let step_f = _mm256_setr_ps(0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0);
        let mut z_vec = _mm256_add_ps(
            _mm256_set1_ps(z),
            _mm256_mul_ps(_mm256_set1_ps(dz_dx), step_f),
        );
        let dz8 = _mm256_set1_ps(dz_dx * 8.0);
        let mut u_vec = _mm256_add_ps(
            _mm256_set1_ps(u),
            _mm256_mul_ps(_mm256_set1_ps(du_dx), step_f),
        );
        let du8 = _mm256_set1_ps(du_dx * 8.0);
        let mut v_vec = _mm256_add_ps(
            _mm256_set1_ps(v),
            _mm256_mul_ps(_mm256_set1_ps(dv_dx), step_f),
        );
        let dv8 = _mm256_set1_ps(dv_dx * 8.0);

        let mut r_vec = _mm256_add_ps(
            _mm256_set1_ps(cr),
            _mm256_mul_ps(_mm256_set1_ps(dr_dx), step_f),
        );
        let dr8 = _mm256_set1_ps(dr_dx * 8.0);
        let mut g_vec = _mm256_add_ps(
            _mm256_set1_ps(cg),
            _mm256_mul_ps(_mm256_set1_ps(dg_dx), step_f),
        );
        let dg8 = _mm256_set1_ps(dg_dx * 8.0);
        let mut b_vec = _mm256_add_ps(
            _mm256_set1_ps(cb),
            _mm256_mul_ps(_mm256_set1_ps(db_dx), step_f),
        );
        let db8 = _mm256_set1_ps(db_dx * 8.0);

        let zero_i = _mm256_setzero_si256();
        let max_u = _mm256_set1_epi32((WIDTH - 1) as i32);
        let max_v = _mm256_set1_epi32(tex_h_m1);
        let max_255 = _mm256_set1_epi32(255);
        let c128 = _mm256_set1_epi16(128);
        let alpha_ff = _mm256_set1_epi32(0xFF00_0000_u32 as i32);

        while i + 8 <= len {
            let d_cur = _mm256_loadu_ps(depth_ptr.add(i));
            let cmp = _mm256_cmp_ps::<_CMP_LE_OQ>(z_vec, d_cur);
            let mask = _mm256_movemask_ps(cmp);
            if mask != 0 {
                let tx =
                    _mm256_min_epi32(_mm256_max_epi32(_mm256_cvttps_epi32(u_vec), zero_i), max_u);
                let ty =
                    _mm256_min_epi32(_mm256_max_epi32(_mm256_cvttps_epi32(v_vec), zero_i), max_v);
                let tidx = _mm256_add_epi32(_mm256_slli_epi32::<10>(ty), tx);
                let mut idx_arr = [0i32; 8];
                _mm256_storeu_si256(idx_arr.as_mut_ptr().cast(), tidx);

                let ri =
                    _mm256_min_epi32(_mm256_max_epi32(_mm256_cvtps_epi32(r_vec), zero_i), max_255);
                let gi =
                    _mm256_min_epi32(_mm256_max_epi32(_mm256_cvtps_epi32(g_vec), zero_i), max_255);
                let bi =
                    _mm256_min_epi32(_mm256_max_epi32(_mm256_cvtps_epi32(b_vec), zero_i), max_255);

                if mask == 0xFF {
                    let load_px = |idx: i32| -> i32 {
                        std::ptr::read_unaligned(tex_u32_ptr.add(idx as usize))
                    };
                    let tex = _mm256_setr_epi32(
                        load_px(idx_arr[0]),
                        load_px(idx_arr[1]),
                        load_px(idx_arr[2]),
                        load_px(idx_arr[3]),
                        load_px(idx_arr[4]),
                        load_px(idx_arr[5]),
                        load_px(idx_arr[6]),
                        load_px(idx_arr[7]),
                    );
                    let col = _mm256_or_si256(
                        _mm256_or_si256(ri, _mm256_slli_epi32::<8>(gi)),
                        _mm256_or_si256(_mm256_slli_epi32::<16>(bi), alpha_ff),
                    );
                    let lo = _mm256_unpacklo_epi8(tex, zero_i);
                    let hi = _mm256_unpackhi_epi8(tex, zero_i);
                    let clo = _mm256_unpacklo_epi8(col, zero_i);
                    let chi = _mm256_unpackhi_epi8(col, zero_i);
                    let lo_p = _mm256_add_epi16(_mm256_mullo_epi16(lo, clo), c128);
                    let lo_r = _mm256_srli_epi16::<8>(_mm256_add_epi16(
                        lo_p,
                        _mm256_srli_epi16::<8>(lo_p),
                    ));
                    let hi_p = _mm256_add_epi16(_mm256_mullo_epi16(hi, chi), c128);
                    let hi_r = _mm256_srli_epi16::<8>(_mm256_add_epi16(
                        hi_p,
                        _mm256_srli_epi16::<8>(hi_p),
                    ));
                    let packed = _mm256_or_si256(_mm256_packus_epi16(lo_r, hi_r), alpha_ff);
                    _mm256_storeu_si256(color_ptr.add(i).cast(), packed);
                    _mm256_storeu_ps(depth_ptr.add(i), z_vec);
                } else {
                    let mut z_arr = [0.0f32; 8];
                    let mut r_arr = [0i32; 8];
                    let mut g_arr = [0i32; 8];
                    let mut b_arr = [0i32; 8];
                    _mm256_storeu_ps(z_arr.as_mut_ptr(), z_vec);
                    _mm256_storeu_si256(r_arr.as_mut_ptr().cast(), ri);
                    _mm256_storeu_si256(g_arr.as_mut_ptr().cast(), gi);
                    _mm256_storeu_si256(b_arr.as_mut_ptr().cast(), bi);
                    let mut m = mask as u32;
                    while m != 0 {
                        let k = m.trailing_zeros() as usize;
                        m &= m - 1;
                        let off = (idx_arr[k] as usize) * 4;
                        let r = div255_round(
                            u32::from(*tex_pixels.get_unchecked(off)) * (r_arr[k] as u32),
                        );
                        let g = div255_round(
                            u32::from(*tex_pixels.get_unchecked(off + 1)) * (g_arr[k] as u32),
                        );
                        let b = div255_round(
                            u32::from(*tex_pixels.get_unchecked(off + 2)) * (b_arr[k] as u32),
                        );
                        *color_ptr.add(i + k) = u32::from_ne_bytes([r, g, b, 255]);
                        *depth_ptr.add(i + k) = z_arr[k];
                    }
                }
            }
            z_vec = _mm256_add_ps(z_vec, dz8);
            u_vec = _mm256_add_ps(u_vec, du8);
            v_vec = _mm256_add_ps(v_vec, dv8);
            r_vec = _mm256_add_ps(r_vec, dr8);
            g_vec = _mm256_add_ps(g_vec, dg8);
            b_vec = _mm256_add_ps(b_vec, db8);
            i += 8;
        }
        let fi = i as f32;
        z += dz_dx * fi;
        u += du_dx * fi;
        v += dv_dx * fi;
        cr += dr_dx * fi;
        cg += dg_dx * fi;
        cb += db_dx * fi;
    }

    let tex_h_m1_u = tex_h_m1 as usize;
    while i < len {
        if z <= *depth_ptr.add(i) {
            let tx = (u as usize).min(WIDTH - 1);
            let ty = (v as usize).min(tex_h_m1_u);
            let off = ((ty << 10) + tx) * 4;
            let ri = (cr + 0.5).clamp(0.0, 255.0) as u32;
            let gi = (cg + 0.5).clamp(0.0, 255.0) as u32;
            let bi = (cb + 0.5).clamp(0.0, 255.0) as u32;
            let r = div255_round(u32::from(*tex_pixels.get_unchecked(off)) * ri);
            let g = div255_round(u32::from(*tex_pixels.get_unchecked(off + 1)) * gi);
            let b = div255_round(u32::from(*tex_pixels.get_unchecked(off + 2)) * bi);
            *color_ptr.add(i) = u32::from_ne_bytes([r, g, b, 255]);
            *depth_ptr.add(i) = z;
        }
        z += dz_dx;
        u += du_dx;
        v += dv_dx;
        cr += dr_dx;
        cg += dg_dx;
        cb += db_dx;
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// Scanline span rasterization for trapezoid slabs
// ---------------------------------------------------------------------------

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn rasterize_span_slab(
    prim: &PrimSetup,
    grads: &[ColorGrad],
    y_start: f32,
    y_end: f32,
    xl_base: f32,
    yl_anchor: f32,
    xl_slope: f32,
    xr_base: f32,
    yr_anchor: f32,
    xr_slope: f32,
    tx0: usize,
    ty0: usize,
    tw: usize,
    th: usize,
    tile_color: &mut [u32],
    tile_depth: &mut [f32],
    tex_pixels: &[u8],
    tex_h_m1: usize,
    use_avx2: bool,
) {
    let iy0 = ((y_start - 0.5).ceil().max(ty0 as f32)) as usize;
    let iy1 = ((y_end - 0.5).ceil().min((ty0 + th) as f32)) as usize;
    if iy0 >= iy1 {
        return;
    }

    let layer = prim.flags & 3;
    let min_x_f = prim.min_x as f32;
    let min_y_f = prim.min_y as f32;
    let tx0_f = tx0 as f32;
    let tx1_f = (tx0 + tw) as f32;
    let dy_start = iy0 as f32 - min_y_f;

    let mut z_y = prim.z_0 + prim.dz_dy * dy_start;
    let mut u_y = prim.u_0 + prim.du_dy * dy_start;
    let mut v_y = prim.v_0 + prim.dv_dy * dy_start;

    if layer == LAYER_SOLID && prim.grad_idx == u32::MAX {
        let cr = u32::from(prim.flat_color[0]);
        let cg = u32::from(prim.flat_color[1]);
        let cb = u32::from(prim.flat_color[2]);
        for y in iy0..iy1 {
            let yf = y as f32 + 0.5;
            let xl = xl_base + (yf - yl_anchor) * xl_slope;
            let xr = xr_base + (yf - yr_anchor) * xr_slope;
            let xs = ((xl - 0.5).ceil().max(tx0_f)) as usize;
            let xe = ((xr - 0.5).ceil().min(tx1_f)) as usize;
            if xs < xe {
                let dxf = xs as f32 - min_x_f;
                let len = xe - xs;
                let mut z = z_y + prim.dz_dx * dxf;
                let mut u = u_y + prim.du_dx * dxf;
                let mut v = v_y + prim.dv_dx * dxf;
                let row_idx = (y - ty0) * tw + (xs - tx0);
                let depth_row = &mut tile_depth[row_idx..row_idx + len];
                let color_row = &mut tile_color[row_idx..row_idx + len];

                #[cfg(target_arch = "x86_64")]
                if use_avx2 && len >= 8 {
                    // SAFETY: `use_avx2` verified AVX2 support; texel coordinates are clamped.
                    unsafe {
                        fill_solid_flat_avx2(
                            depth_row,
                            color_row,
                            z,
                            prim.dz_dx,
                            u,
                            prim.du_dx,
                            v,
                            prim.dv_dx,
                            cr,
                            cg,
                            cb,
                            tex_pixels,
                            tex_h_m1 as i32,
                        );
                    }
                    z_y += prim.dz_dy;
                    u_y += prim.du_dy;
                    v_y += prim.dv_dy;
                    continue;
                }
                let _ = use_avx2;
                for i in 0..len {
                    if z <= depth_row[i] {
                        let tx = (u as usize).min(WIDTH - 1);
                        let ty = (v as usize).min(tex_h_m1);
                        let off = (ty * WIDTH + tx) * 4;
                        let r = div255_round(u32::from(tex_pixels[off]) * cr);
                        let g = div255_round(u32::from(tex_pixels[off + 1]) * cg);
                        let b = div255_round(u32::from(tex_pixels[off + 2]) * cb);
                        color_row[i] = u32::from_ne_bytes([r, g, b, 255]);
                        depth_row[i] = z;
                    }
                    z += prim.dz_dx;
                    u += prim.du_dx;
                    v += prim.dv_dx;
                }
            }
            z_y += prim.dz_dy;
            u_y += prim.du_dy;
            v_y += prim.dv_dy;
        }
        return;
    }

    if layer == LAYER_SOLID {
        let g = &grads[prim.grad_idx as usize];
        let mut r_y = g.r_0 + g.dr_dy * dy_start;
        let mut g_y = g.g_0 + g.dg_dy * dy_start;
        let mut b_y = g.b_0 + g.db_dy * dy_start;
        for y in iy0..iy1 {
            let yf = y as f32 + 0.5;
            let xl = xl_base + (yf - yl_anchor) * xl_slope;
            let xr = xr_base + (yf - yr_anchor) * xr_slope;
            let xs = ((xl - 0.5).ceil().max(tx0_f)) as usize;
            let xe = ((xr - 0.5).ceil().min(tx1_f)) as usize;
            if xs < xe {
                let dxf = xs as f32 - min_x_f;
                let len = xe - xs;
                let mut z = z_y + prim.dz_dx * dxf;
                let mut u = u_y + prim.du_dx * dxf;
                let mut v = v_y + prim.dv_dx * dxf;
                let mut cr = r_y + g.dr_dx * dxf;
                let mut cg = g_y + g.dg_dx * dxf;
                let mut cb = b_y + g.db_dx * dxf;
                let row_idx = (y - ty0) * tw + (xs - tx0);
                let depth_row = &mut tile_depth[row_idx..row_idx + len];
                let color_row = &mut tile_color[row_idx..row_idx + len];

                #[cfg(target_arch = "x86_64")]
                if use_avx2 && len >= 8 {
                    // SAFETY: `use_avx2` verified AVX2 support; texel coordinates are clamped.
                    unsafe {
                        fill_solid_grad_avx2(
                            depth_row,
                            color_row,
                            z,
                            prim.dz_dx,
                            u,
                            prim.du_dx,
                            v,
                            prim.dv_dx,
                            cr,
                            g.dr_dx,
                            cg,
                            g.dg_dx,
                            cb,
                            g.db_dx,
                            tex_pixels,
                            tex_h_m1 as i32,
                        );
                    }
                    z_y += prim.dz_dy;
                    u_y += prim.du_dy;
                    v_y += prim.dv_dy;
                    r_y += g.dr_dy;
                    g_y += g.dg_dy;
                    b_y += g.db_dy;
                    continue;
                }
                let _ = use_avx2;
                for i in 0..len {
                    if z <= depth_row[i] {
                        let tx = (u as usize).min(WIDTH - 1);
                        let ty = (v as usize).min(tex_h_m1);
                        let off = (ty * WIDTH + tx) * 4;
                        let ri = (cr + 0.5).clamp(0.0, 255.0) as u32;
                        let gi = (cg + 0.5).clamp(0.0, 255.0) as u32;
                        let bi = (cb + 0.5).clamp(0.0, 255.0) as u32;
                        let r = div255_round(u32::from(tex_pixels[off]) * ri);
                        let g_ = div255_round(u32::from(tex_pixels[off + 1]) * gi);
                        let b = div255_round(u32::from(tex_pixels[off + 2]) * bi);
                        color_row[i] = u32::from_ne_bytes([r, g_, b, 255]);
                        depth_row[i] = z;
                    }
                    z += prim.dz_dx;
                    u += prim.du_dx;
                    v += prim.dv_dx;
                    cr += g.dr_dx;
                    cg += g.dg_dx;
                    cb += g.db_dx;
                }
            }
            z_y += prim.dz_dy;
            u_y += prim.du_dy;
            v_y += prim.dv_dy;
            r_y += g.dr_dy;
            g_y += g.dg_dy;
            b_y += g.db_dy;
        }
        return;
    }

    // Cutout and Blend layers. Small depth epsilon on cutout preserves coplanar block overlays
    // (e.g. grass_block_side_overlay drawn on top of grass_block_side) across SIMD/scalar z paths.
    let write_depth = layer == LAYER_CUTOUT;
    let z_eps = if write_depth { 5e-7f32 } else { 0.0f32 };
    let is_flat = prim.grad_idx == u32::MAX;
    let (
        mut r_y,
        dr_dx,
        dr_dy,
        mut g_y,
        dg_dx,
        dg_dy,
        mut b_y,
        db_dx,
        db_dy,
        mut a_y,
        da_dx,
        da_dy,
    ) = if is_flat {
        (
            f32::from(prim.flat_color[0]),
            0.0,
            0.0,
            f32::from(prim.flat_color[1]),
            0.0,
            0.0,
            f32::from(prim.flat_color[2]),
            0.0,
            0.0,
            f32::from(prim.flat_color[3]),
            0.0,
            0.0,
        )
    } else {
        let g = &grads[prim.grad_idx as usize];
        (
            g.r_0 + g.dr_dy * dy_start,
            g.dr_dx,
            g.dr_dy,
            g.g_0 + g.dg_dy * dy_start,
            g.dg_dx,
            g.dg_dy,
            g.b_0 + g.db_dy * dy_start,
            g.db_dx,
            g.db_dy,
            g.a_0 + g.da_dy * dy_start,
            g.da_dx,
            g.da_dy,
        )
    };

    for y in iy0..iy1 {
        let yf = y as f32 + 0.5;
        let xl = xl_base + (yf - yl_anchor) * xl_slope;
        let xr = xr_base + (yf - yr_anchor) * xr_slope;
        let xs = ((xl - 0.5).ceil().max(tx0_f)) as usize;
        let xe = ((xr - 0.5).ceil().min(tx1_f)) as usize;
        if xs < xe {
            let dxf = xs as f32 - min_x_f;
            let len = xe - xs;
            let mut z = z_y + prim.dz_dx * dxf;
            let mut u = u_y + prim.du_dx * dxf;
            let mut v = v_y + prim.dv_dx * dxf;
            let mut cr = r_y + dr_dx * dxf;
            let mut cg = g_y + dg_dx * dxf;
            let mut cb = b_y + db_dx * dxf;
            let mut ca = a_y + da_dx * dxf;
            let row_idx = (y - ty0) * tw + (xs - tx0);
            let depth_row = &mut tile_depth[row_idx..row_idx + len];
            let color_row = &mut tile_color[row_idx..row_idx + len];
            for i in 0..len {
                if z <= depth_row[i] + z_eps {
                    let tx = (u as usize).min(WIDTH - 1);
                    let ty = (v as usize).min(tex_h_m1);
                    let off = (ty * WIDTH + tx) * 4;
                    let ta = tex_pixels[off + 3];
                    if ta != 0 {
                        let sa = f32::from(ta) * ca * (1.0 / 255.0);
                        let alpha = sa * (1.0 / 255.0);
                        if alpha >= 0.01 {
                            let sr = f32::from(tex_pixels[off]) * cr * (1.0 / 255.0);
                            let sg = f32::from(tex_pixels[off + 1]) * cg * (1.0 / 255.0);
                            let sb = f32::from(tex_pixels[off + 2]) * cb * (1.0 / 255.0);
                            if alpha >= 0.9999 {
                                color_row[i] = u32::from_ne_bytes([
                                    sr.round() as u8,
                                    sg.round() as u8,
                                    sb.round() as u8,
                                    255,
                                ]);
                            } else {
                                let inv_a = 1.0 - alpha;
                                let dst = color_row[i].to_ne_bytes();
                                let r = (sr * alpha + f32::from(dst[0]) * inv_a).round() as u8;
                                let g_ = (sg * alpha + f32::from(dst[1]) * inv_a).round() as u8;
                                let b = (sb * alpha + f32::from(dst[2]) * inv_a).round() as u8;
                                let a = (sa + f32::from(dst[3]) * inv_a).round() as u8;
                                color_row[i] = u32::from_ne_bytes([r, g_, b, a]);
                            }
                            if write_depth {
                                depth_row[i] = z;
                            }
                        }
                    }
                }
                z += prim.dz_dx;
                u += prim.du_dx;
                v += prim.dv_dx;
                cr += dr_dx;
                cg += dg_dx;
                cb += db_dx;
                ca += da_dx;
            }
        }
        z_y += prim.dz_dy;
        u_y += prim.du_dy;
        v_y += prim.dv_dy;
        r_y += dr_dy;
        g_y += dg_dy;
        b_y += db_dy;
        a_y += da_dy;
    }
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
fn rasterize_prim_in_tile(
    prim: &PrimSetup,
    grads: &[ColorGrad],
    tx0: usize,
    ty0: usize,
    tw: usize,
    th: usize,
    tile_color: &mut [u32],
    tile_depth: &mut [f32],
    tex_pixels: &[u8],
    tex_h_m1: usize,
    use_avx2: bool,
) {
    if (prim.flags & 4) != 0 {
        // Convex CW quad with topmost vertex at `pts[0]`.
        let p = &prim.pts;
        let mut li = 0usize;
        let mut ri = 0usize;
        let mut l_next = 3usize;
        let mut r_next = 1usize;
        let mut y_cur = p[0][1];
        // Skip any horizontal top edge on left or right chain.
        while p[l_next][1] <= y_cur && l_next != ri {
            li = l_next;
            l_next = (li + 3) & 3;
        }
        while p[r_next][1] <= y_cur && r_next != li {
            ri = r_next;
            r_next = (ri + 1) & 3;
        }
        for _ in 0..4 {
            let yl_end = p[l_next][1];
            let yr_end = p[r_next][1];
            if yl_end <= y_cur || yr_end <= y_cur {
                break;
            }
            let y_next = yl_end.min(yr_end);
            let xl_slope = (p[l_next][0] - p[li][0]) / (yl_end - p[li][1]);
            let xr_slope = (p[r_next][0] - p[ri][0]) / (yr_end - p[ri][1]);
            rasterize_span_slab(
                prim, grads, y_cur, y_next, p[li][0], p[li][1], xl_slope, p[ri][0], p[ri][1],
                xr_slope, tx0, ty0, tw, th, tile_color, tile_depth, tex_pixels, tex_h_m1, use_avx2,
            );
            y_cur = y_next;
            if yl_end <= y_cur {
                li = l_next;
                l_next = (li + 3) & 3;
            }
            if yr_end <= y_cur {
                ri = r_next;
                r_next = (ri + 1) & 3;
            }
            if li == ri {
                break;
            }
        }
        return;
    }

    // Triangle with `pts[0..3]` sorted by `(y, x)`.
    let [p0, p1, p2, _] = prim.pts;
    let dx_long = (p2[0] - p0[0]) / (p2[1] - p0[1]);
    let x_mid = p0[0] + (p1[1] - p0[1]) * dx_long;
    let p1_is_left = p1[0] < x_mid;

    if p1[1] > p0[1] {
        let dx_top = (p1[0] - p0[0]) / (p1[1] - p0[1]);
        let (xl_s, xr_s) = if p1_is_left {
            (dx_top, dx_long)
        } else {
            (dx_long, dx_top)
        };
        rasterize_span_slab(
            prim, grads, p0[1], p1[1], p0[0], p0[1], xl_s, p0[0], p0[1], xr_s, tx0, ty0, tw, th,
            tile_color, tile_depth, tex_pixels, tex_h_m1, use_avx2,
        );
    }
    if p2[1] > p1[1] {
        let dx_bot = (p2[0] - p1[0]) / (p2[1] - p1[1]);
        let (xl_b, yl_a, xl_s, xr_b, yr_a, xr_s) = if p1_is_left {
            (p1[0], p1[1], dx_bot, p0[0], p0[1], dx_long)
        } else {
            (p0[0], p0[1], dx_long, p1[0], p1[1], dx_bot)
        };
        rasterize_span_slab(
            prim, grads, p1[1], p2[1], xl_b, yl_a, xl_s, xr_b, yr_a, xr_s, tx0, ty0, tw, th,
            tile_color, tile_depth, tex_pixels, tex_h_m1, use_avx2,
        );
    }
}

/// Write a rendered sample tile into the output band (`premultiplied`, `scale == 1`, or `scale == 2`).
#[inline]
#[allow(clippy::too_many_arguments)]
fn flush_tile(
    tile_color: &[u32],
    tx_out: usize,
    out_w: usize,
    out_h: usize,
    scale: usize,
    unpremultiply: bool,
    band_out: &mut [u8],
    full_size: usize,
) {
    let tw = out_w * scale;
    let row_bytes = full_size * 4;
    if scale == 1 && !unpremultiply {
        for y in 0..out_h {
            let src = &tile_color[y * tw..y * tw + out_w];
            let dst = &mut band_out[y * row_bytes + tx_out * 4..][..out_w * 4];
            for (p, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                *chunk = p.to_ne_bytes();
            }
        }
        return;
    }

    if scale == 1 {
        for y in 0..out_h {
            let src = &tile_color[y * tw..y * tw + out_w];
            let dst = &mut band_out[y * row_bytes + tx_out * 4..][..out_w * 4];
            for (&p, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                if p == 0 {
                    continue;
                }
                let b = p.to_ne_bytes();
                let a = u32::from(b[3]);
                if a == 255 {
                    *chunk = b;
                } else if a > 0 {
                    let half = a / 2;
                    chunk[0] = ((u32::from(b[0]) * 255 + half) / a).min(255) as u8;
                    chunk[1] = ((u32::from(b[1]) * 255 + half) / a).min(255) as u8;
                    chunk[2] = ((u32::from(b[2]) * 255 + half) / a).min(255) as u8;
                    chunk[3] = b[3];
                }
            }
        }
        return;
    }

    // scale == 2: 2x2 box average directly from L1 tile buffer + unpremultiply.
    for y in 0..out_h {
        let s0 = &tile_color[(y * 2) * tw..(y * 2 + 1) * tw];
        let s1 = &tile_color[(y * 2 + 1) * tw..(y * 2 + 2) * tw];
        let dst = &mut band_out[y * row_bytes + tx_out * 4..][..out_w * 4];
        for (x, chunk) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let p00 = s0[x * 2];
            let p10 = s0[x * 2 + 1];
            let p01 = s1[x * 2];
            let p11 = s1[x * 2 + 1];
            if (p00 | p10 | p01 | p11) == 0 {
                continue;
            }
            #[cfg(target_endian = "little")]
            if ((p00 & p10 & p01 & p11) >> 24) == 0xFF {
                let rb = ((p00 & 0x00FF_00FF)
                    + (p10 & 0x00FF_00FF)
                    + (p01 & 0x00FF_00FF)
                    + (p11 & 0x00FF_00FF)
                    + 0x0002_0002)
                    >> 2;
                let g = (((p00 >> 8) & 0x00FF)
                    + ((p10 >> 8) & 0x00FF)
                    + ((p01 >> 8) & 0x00FF)
                    + ((p11 >> 8) & 0x00FF)
                    + 2)
                    >> 2;
                let px = (rb & 0x00FF_00FF) | (g << 8) | 0xFF00_0000;
                *chunk = px.to_le_bytes();
                continue;
            }
            let b00 = p00.to_ne_bytes();
            let b10 = p10.to_ne_bytes();
            let b01 = p01.to_ne_bytes();
            let b11 = p11.to_ne_bytes();
            let a = u32::from(b00[3]) + u32::from(b10[3]) + u32::from(b01[3]) + u32::from(b11[3]);
            if a == 0 {
                continue;
            }
            let r = u32::from(b00[0]) + u32::from(b10[0]) + u32::from(b01[0]) + u32::from(b11[0]);
            let g = u32::from(b00[1]) + u32::from(b10[1]) + u32::from(b01[1]) + u32::from(b11[1]);
            let b = u32::from(b00[2]) + u32::from(b10[2]) + u32::from(b01[2]) + u32::from(b11[2]);
            if a == 1020 {
                chunk[0] = ((r + 2) >> 2) as u8;
                chunk[1] = ((g + 2) >> 2) as u8;
                chunk[2] = ((b + 2) >> 2) as u8;
                chunk[3] = 255;
            } else {
                let half = a / 2;
                chunk[0] = ((r * 255 + half) / a).min(255) as u8;
                chunk[1] = ((g * 255 + half) / a).min(255) as u8;
                chunk[2] = ((b * 255 + half) / a).min(255) as u8;
                chunk[3] = ((a + 2) >> 2) as u8;
            }
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn setup_index_range(
    vertices: &[Vertex],
    indices: &[u32],
    layer: u8,
    half: f32,
    samples: u32,
    tex_w_f: f32,
    tex_h_f: f32,
    tile_s: usize,
    tiles_x: usize,
    prims: &mut Vec<PrimSetup>,
    grads: &mut Vec<ColorGrad>,
    tile_counts: &mut [u32],
    total_binned: &mut usize,
    cancel: &AtomicBool,
) -> Result<()> {
    let tris = indices.as_chunks::<3>().0;
    let mut i = 0usize;
    let mut emit = |mut setup: PrimSetup, grad: Option<ColorGrad>| {
        if let Some(g) = grad {
            setup.grad_idx = grads.len() as u32;
            grads.push(g);
        }
        let tx0 = setup.min_x as usize / tile_s;
        let tx1 = (setup.max_x as usize - 1) / tile_s;
        let ty0 = setup.min_y as usize / tile_s;
        let ty1 = (setup.max_y as usize - 1) / tile_s;
        for ty in ty0..=ty1 {
            let row = ty * tiles_x;
            for tx in tx0..=tx1 {
                tile_counts[row + tx] += 1;
                *total_binned += 1;
            }
        }
        prims.push(setup);
    };

    while i < tris.len() {
        if i & 1023 == 0 {
            check(cancel)?;
        }
        // Fast path: pair `[a, b, c]` + `[a, c, d]` into a single convex planar quad primitive.
        if i + 1 < tris.len() {
            let t0 = tris[i];
            let t1 = tris[i + 1];
            if t0[0] == t1[0] && t0[2] == t1[1] {
                if let Some((setup, grad)) = try_build_quad(
                    &vertices[t0[0] as usize],
                    &vertices[t0[1] as usize],
                    &vertices[t0[2] as usize],
                    &vertices[t1[2] as usize],
                    half,
                    samples,
                    tex_w_f,
                    tex_h_f,
                    layer,
                ) {
                    emit(setup, grad);
                    i += 2;
                    continue;
                }
            }
        }
        let t = tris[i];
        if let Some((setup, grad)) = build_tri(
            &vertices[t[0] as usize],
            &vertices[t[1] as usize],
            &vertices[t[2] as usize],
            half,
            samples,
            tex_w_f,
            tex_h_f,
            layer,
        ) {
            emit(setup, grad);
        }
        i += 1;
    }
    Ok(())
}

fn draw_tiled(
    mesh: &Mesh,
    assets: &Assets,
    pool_cell: Option<&OnceLock<WorkerPool>>,
    size: u32,
    scale: u32,
    unpremultiply: bool,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let out_len = (size as usize) * (size as usize) * 4;
    let mut out = vec![0u8; out_len];
    if mesh.indices.is_empty() {
        return Ok(out);
    }

    let samples = size * scale;
    let half = samples as f32 * 0.5;
    let tex_h = assets.pixels.len() / (4 * WIDTH);
    let tex_h_m1 = tex_h - 1;
    let tex_w_f = WIDTH as f32;
    let tex_h_f = tex_h as f32;

    let tile_s = TILE_OUT * scale as usize;
    let tiles_x = (size as usize).div_ceil(TILE_OUT);
    let tiles_y = (size as usize).div_ceil(TILE_OUT);
    let num_tiles = tiles_x * tiles_y;

    let solid_end = (mesh.solid_indices as usize).min(mesh.indices.len());
    let opaque_end = (mesh.opaque_indices as usize).min(mesh.indices.len());
    let total_tris = mesh.indices.len() / 3;
    let est_prims = (mesh.indices.len() / 6).max(1);

    // Lazily start the worker pool only when the frame has enough work to amortize thread creation,
    // or reuse it immediately if already warm from an earlier render on this Renderer.
    let pool: Option<&WorkerPool> = pool_cell.and_then(|cell| {
        if let Some(existing) = cell.get() {
            Some(existing)
        } else if samples >= 256 || total_tris >= 2048 {
            Some(cell.get_or_init(WorkerPool::new))
        } else {
            None
        }
    });

    let mut prims = Vec::with_capacity(est_prims);
    let mut grads: Vec<ColorGrad> = Vec::new();
    let mut tile_counts = vec![0u32; num_tiles];
    let mut total_binned = 0usize;

    let ranges = [
        (0..solid_end, LAYER_SOLID),
        (solid_end..opaque_end, LAYER_CUTOUT),
        (opaque_end..mesh.indices.len(), LAYER_BLEND),
    ];

    // Parallel primitive setup when using a worker pool on larger meshes.
    if let Some(p) = pool.filter(|p| p.max_threads() > 1 && total_tris >= 4096) {
        let workers = p.max_threads().min(8);
        for (range, layer) in ranges {
            if range.is_empty() {
                continue;
            }
            let slice = &mesh.indices[range];
            if slice.len() < 6 * 512 {
                setup_index_range(
                    &mesh.vertices,
                    slice,
                    layer,
                    half,
                    samples,
                    tex_w_f,
                    tex_h_f,
                    tile_s,
                    tiles_x,
                    &mut prims,
                    &mut grads,
                    &mut tile_counts,
                    &mut total_binned,
                    cancel,
                )?;
                continue;
            }
            // Split along 6-index (quad) boundaries so quad pairing stays intact across chunks.
            let num_quads = slice.len() / 6;
            let chunk_quads = num_quads.div_ceil(workers);
            let active = num_quads.div_ceil(chunk_quads).min(workers);
            type SetupChunk = (Vec<PrimSetup>, Vec<ColorGrad>, Vec<u32>, usize);
            let slots: Vec<Mutex<Option<SetupChunk>>> =
                (0..active).map(|_| Mutex::new(None)).collect();
            p.run(active, &|wid| {
                let q0 = wid * chunk_quads;
                let idx0 = q0 * 6;
                let idx1 = if wid + 1 == active {
                    slice.len()
                } else {
                    ((q0 + chunk_quads) * 6).min(slice.len())
                };
                if idx0 >= idx1 {
                    return;
                }
                let sub = &slice[idx0..idx1];
                let mut lp = Vec::with_capacity(sub.len() / 6 + 1);
                let mut lg = Vec::new();
                let mut lc = vec![0u32; num_tiles];
                let mut lb = 0usize;
                let _ = setup_index_range(
                    &mesh.vertices,
                    sub,
                    layer,
                    half,
                    samples,
                    tex_w_f,
                    tex_h_f,
                    tile_s,
                    tiles_x,
                    &mut lp,
                    &mut lg,
                    &mut lc,
                    &mut lb,
                    cancel,
                );
                *slots[wid].lock().unwrap_or_else(|e| e.into_inner()) = Some((lp, lg, lc, lb));
            });
            check(cancel)?;
            for slot in slots {
                if let Some((mut lp, lg, lc, lb)) =
                    slot.into_inner().unwrap_or_else(|e| e.into_inner())
                {
                    let grad_off = grads.len() as u32;
                    if grad_off > 0 && !lg.is_empty() {
                        for pr in &mut lp {
                            if pr.grad_idx != u32::MAX {
                                pr.grad_idx += grad_off;
                            }
                        }
                    }
                    grads.extend(lg);
                    prims.extend(lp);
                    for (dst, src) in tile_counts.iter_mut().zip(lc) {
                        *dst += src;
                    }
                    total_binned += lb;
                }
            }
        }
    } else {
        for (range, layer) in ranges {
            if !range.is_empty() {
                setup_index_range(
                    &mesh.vertices,
                    &mesh.indices[range],
                    layer,
                    half,
                    samples,
                    tex_w_f,
                    tex_h_f,
                    tile_s,
                    tiles_x,
                    &mut prims,
                    &mut grads,
                    &mut tile_counts,
                    &mut total_binned,
                    cancel,
                )?;
            }
        }
    }

    if prims.is_empty() {
        return Ok(out);
    }

    let mut tile_offsets = Vec::with_capacity(num_tiles + 1);
    let mut acc = 0usize;
    for &c in &tile_counts {
        tile_offsets.push(acc);
        acc += c as usize;
    }
    tile_offsets.push(acc);

    let mut tile_cursor = tile_offsets[..num_tiles].to_vec();
    let mut binned = vec![0u32; total_binned];
    for (prim_idx, setup) in prims.iter().enumerate() {
        let tx0 = setup.min_x as usize / tile_s;
        let tx1 = (setup.max_x as usize - 1) / tile_s;
        let ty0 = setup.min_y as usize / tile_s;
        let ty1 = (setup.max_y as usize - 1) / tile_s;
        let id = prim_idx as u32;
        for ty in ty0..=ty1 {
            let row = ty * tiles_x;
            for tx in tx0..=tx1 {
                let slot = &mut tile_cursor[row + tx];
                binned[*slot] = id;
                *slot += 1;
            }
        }
    }

    #[cfg(target_arch = "x86_64")]
    let use_avx2 = std::arch::is_x86_feature_detected!("avx2");
    #[cfg(not(target_arch = "x86_64"))]
    let use_avx2 = false;

    let size_u = size as usize;
    let scale_u = scale as usize;
    let tex_pixels: &[u8] = &assets.pixels;
    let band_bytes = size_u * TILE_OUT * 4;

    let process_band =
        |ty: usize, band: &mut [u8], tile_color: &mut Vec<u32>, tile_depth: &mut Vec<f32>| {
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let out_y0 = ty * TILE_OUT;
            let out_h = (size_u - out_y0).min(TILE_OUT);
            let sy0 = out_y0 * scale_u;
            let sh = out_h * scale_u;
            let row = ty * tiles_x;

            for tx in 0..tiles_x {
                let tid = row + tx;
                let start = tile_offsets[tid];
                let end = tile_offsets[tid + 1];
                if start == end {
                    continue;
                }
                let out_x0 = tx * TILE_OUT;
                let out_w = (size_u - out_x0).min(TILE_OUT);
                let sx0 = out_x0 * scale_u;
                let sw = out_w * scale_u;
                let pixels = sw * sh;
                tile_color.clear();
                tile_color.resize(pixels, 0);
                tile_depth.clear();
                tile_depth.resize(pixels, 1.0);

                for &prim_idx in &binned[start..end] {
                    rasterize_prim_in_tile(
                        &prims[prim_idx as usize],
                        &grads,
                        sx0,
                        sy0,
                        sw,
                        sh,
                        tile_color,
                        tile_depth,
                        tex_pixels,
                        tex_h_m1,
                        use_avx2,
                    );
                }

                flush_tile(
                    tile_color,
                    out_x0,
                    out_w,
                    out_h,
                    scale_u,
                    unpremultiply,
                    band,
                    size_u,
                );
            }
        };

    if let Some(pool) = pool.filter(|p| p.max_threads() > 1 && tiles_y > 1 && total_binned >= 256) {
        let workers = pool.max_threads().min(tiles_y);
        let next_ty = AtomicUsize::new(0);
        let total_out_len = out.len();
        struct OutBuf(*mut u8, usize, usize);
        // SAFETY: Each `ty` in `0..tiles_y` is claimed at most once via `fetch_add(1)`,
        // giving each worker exclusive mutable access to `[ty * band_bytes .. end]`.
        unsafe impl Sync for OutBuf {}
        impl OutBuf {
            #[allow(clippy::mut_from_ref)]
            unsafe fn band(&self, ty: usize) -> &mut [u8] {
                let start = ty * self.2;
                let len = (self.1 - start).min(self.2);
                std::slice::from_raw_parts_mut(self.0.add(start), len)
            }
        }
        let out_buf = OutBuf(out.as_mut_ptr(), total_out_len, band_bytes);
        pool.run(workers, &|_worker_id| {
            let mut tile_color = Vec::with_capacity(tile_s * tile_s);
            let mut tile_depth = Vec::with_capacity(tile_s * tile_s);
            loop {
                let ty = next_ty.fetch_add(1, Ordering::Relaxed);
                if ty >= tiles_y {
                    break;
                }
                let band = unsafe { out_buf.band(ty) };
                process_band(ty, band, &mut tile_color, &mut tile_depth);
            }
        });
    } else {
        let mut tile_color = Vec::with_capacity(tile_s * tile_s);
        let mut tile_depth = Vec::with_capacity(tile_s * tile_s);
        for (ty, band) in out.chunks_mut(band_bytes).enumerate() {
            check(cancel)?;
            process_band(ty, band, &mut tile_color, &mut tile_depth);
        }
    }

    check(cancel)?;
    Ok(out)
}

/// Draw raw premultiplied RGBA at exact `size x size` (used by unit tests).
#[cfg(test)]
pub(crate) fn draw(
    mesh: &Mesh,
    assets: &Assets,
    size: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    draw_tiled(mesh, assets, None, size, 1, false, cancel)
}

/// Draw and resolve (`scale = 1` or `2`) directly into straight-alpha `size x size` RGBA.
pub(crate) fn draw_resolved(
    mesh: &Mesh,
    assets: &Assets,
    pool: &OnceLock<WorkerPool>,
    size: u32,
    scale: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    draw_tiled(mesh, assets, Some(pool), size, scale, true, cancel)
}
