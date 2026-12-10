//! Headless Windows hosts may not expose a graphics adapter. Use the same prepared
//! triangles/quads, linear orthographic interpolation, depth test and premultiplied blend.
//! Uses L1-cache tiling, watertight convex quad & triangle scanline walking, no-gather AVX2
//! solid/gradient shading, and a reusable worker pool joined cleanly on drop.
use crate::{
    assets::{Assets, WIDTH},
    camera::Projection,
    check,
    mesh::{Mesh, Vertex},
};
use anyhow::{ensure, Result};
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Condvar, Mutex, OnceLock,
};

const LAYER_SOLID: u8 = 0;
const LAYER_CUTOUT: u8 = 1;
const LAYER_BLEND: u8 = 2;

/// Output tile edge in final pixels (32 -> 64x64 sample tile at scale=2 = 32 KiB color+depth in L1).
const TILE_OUT: usize = 32;
// Zoomed-in overlapping faces can each cover every tile in the viewport.
const MAX_TILE_REFERENCES: usize = 8 * 1024 * 1024;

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
    /// Serializes `run` so concurrent renders never share one job slot.
    run_lock: Mutex<()>,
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
        for _ in 0..bg {
            // IDs stay contiguous after a failed spawn so every ID up to
            // `active_workers` belongs to a live thread.
            let worker_id = handles.len() + 1;
            let s = shared.clone();
            if let Ok(h) = std::thread::Builder::new()
                .name(format!("litematic-raster-{worker_id}"))
                .spawn(move || worker_loop(worker_id, s))
            {
                handles.push(h);
            }
        }
        Self {
            shared,
            handles,
            run_lock: Mutex::new(()),
        }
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
        let _running = self.run_lock.lock().unwrap_or_else(|e| e.into_inner());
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

struct Plane {
    z_0: f32,
    dz_dx: f32,
    dz_dy: f32,
    u_0: f32,
    du_dx: f32,
    du_dy: f32,
    v_0: f32,
    dv_dx: f32,
    dv_dy: f32,
    grad: Option<ColorGrad>,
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

#[derive(Clone, Copy)]
struct ScreenTransform {
    x: [f32; 4],
    y: [f32; 4],
    z: [f32; 4],
}

impl ScreenTransform {
    fn from_projection(proj: &Projection, half: [f32; 2]) -> Self {
        let m = proj.transform.transpose();
        let rx = m.x_axis;
        let ry = m.y_axis;
        let rz = m.z_axis;
        Self {
            x: [
                rx.x * half[0],
                rx.y * half[0],
                rx.z * half[0],
                (rx.w + 1.0) * half[0],
            ],
            y: [
                -ry.x * half[1],
                -ry.y * half[1],
                -ry.z * half[1],
                (1.0 - ry.w) * half[1],
            ],
            z: [rz.x, rz.y, rz.z, rz.w],
        }
    }

    #[inline(always)]
    fn map(&self, p: [f32; 3]) -> [f32; 3] {
        [
            self.x[0] * p[0] + self.x[1] * p[1] + self.x[2] * p[2] + self.x[3],
            self.y[0] * p[0] + self.y[1] * p[1] + self.y[2] * p[2] + self.y[3],
            self.z[0] * p[0] + self.z[1] * p[1] + self.z[2] * p[2] + self.z[3],
        ]
    }
}

struct BinCtx<'a> {
    vertices: &'a [Vertex],
    half: [f32; 2],
    samples: [f32; 2],
    tex_w: f32,
    tex_h: f32,
    tile_s: usize,
    tiles_x: usize,
    transform: Option<ScreenTransform>,
}

impl BinCtx<'_> {
    #[inline(always)]
    fn screen_pos(&self, p: [f32; 3]) -> [f32; 3] {
        match self.transform {
            Some(t) => t.map(p),
            None => [
                (p[0] + 1.0) * self.half[0],
                (1.0 - p[1]) * self.half[1],
                p[2],
            ],
        }
    }
}

struct TileTarget<'a> {
    x0: usize,
    y0: usize,
    w: usize,
    h: usize,
    color: &'a mut [u32],
    depth: &'a mut [f32],
    tex: &'a [u8],
    tex_h_m1: usize,
    use_avx2: bool,
}

struct SpanSlab {
    y_start: f32,
    y_end: f32,
    xl_base: f32,
    yl_anchor: f32,
    xl_slope: f32,
    xr_base: f32,
    yr_anchor: f32,
    xr_slope: f32,
}

#[inline(always)]
fn div255_round(v: u32) -> u8 {
    ((v + 128 + ((v + 128) >> 8)) >> 8) as u8
}

#[inline]
fn build_plane(
    verts: [&Vertex; 3],
    xyz: [[f32; 3]; 3],
    origin_xy: [f32; 2],
    inv_area: f32,
    tex_size: [f32; 2],
    is_flat: bool,
) -> Plane {
    let [[ax, ay, az], [bx, by, bz], [cx, cy, cz]] = xyz;
    let [v0, v1, v2] = verts;
    let de1_dx = (cy - ay) * inv_area;
    let de1_dy = (ax - cx) * inv_area;
    let de2_dx = (ay - by) * inv_area;
    let de2_dy = (bx - ax) * inv_area;

    let ox = (origin_xy[0] + 0.5) - ax;
    let oy = (origin_xy[1] + 0.5) - ay;
    let interp = |f0: f32, f1: f32, f2: f32| -> (f32, f32, f32) {
        let df1 = f1 - f0;
        let df2 = f2 - f0;
        let df_dx = de1_dx * df1 + de2_dx * df2;
        let df_dy = de1_dy * df1 + de2_dy * df2;
        (f0 + df_dx * ox + df_dy * oy, df_dx, df_dy)
    };

    let (z_0, dz_dx, dz_dy) = interp(az, bz, cz);
    let (u_0, du_dx, du_dy) = interp(
        v0.uv[0] * tex_size[0],
        v1.uv[0] * tex_size[0],
        v2.uv[0] * tex_size[0],
    );
    let (v_0, dv_dx, dv_dy) = interp(
        v0.uv[1] * tex_size[1],
        v1.uv[1] * tex_size[1],
        v2.uv[1] * tex_size[1],
    );

    let grad = if is_flat {
        None
    } else {
        let (r_0, dr_dx, dr_dy) = interp(
            f32::from(v0.color[0]),
            f32::from(v1.color[0]),
            f32::from(v2.color[0]),
        );
        let (g_0, dg_dx, dg_dy) = interp(
            f32::from(v0.color[1]),
            f32::from(v1.color[1]),
            f32::from(v2.color[1]),
        );
        let (b_0, db_dx, db_dy) = interp(
            f32::from(v0.color[2]),
            f32::from(v1.color[2]),
            f32::from(v2.color[2]),
        );
        let (a_0, da_dx, da_dy) = interp(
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

    Plane {
        z_0,
        dz_dx,
        dz_dy,
        u_0,
        du_dx,
        du_dy,
        v_0,
        dv_dx,
        dv_dy,
        grad,
    }
}

fn make_prim(
    bounds: [f32; 4],
    pts: [[f32; 2]; 4],
    plane: Plane,
    flat_color: [u8; 4],
    flags: u8,
) -> (PrimSetup, Option<ColorGrad>) {
    (
        PrimSetup {
            min_x: bounds[0] as u16,
            min_y: bounds[1] as u16,
            max_x: bounds[2] as u16,
            max_y: bounds[3] as u16,
            pts,
            z_0: plane.z_0,
            dz_dx: plane.dz_dx,
            dz_dy: plane.dz_dy,
            u_0: plane.u_0,
            du_dx: plane.du_dx,
            du_dy: plane.du_dy,
            v_0: plane.v_0,
            dv_dx: plane.dv_dx,
            dv_dy: plane.dv_dy,
            flat_color,
            grad_idx: u32::MAX,
            flags,
        },
        plane.grad,
    )
}

enum QuadResult {
    Emit(PrimSetup, Option<ColorGrad>),
    Skip,
    Split,
}

/// Try to set up a parallelogram quad `[v0, v1, v2, v3]` as a single primitive.
fn try_build_quad(
    verts: [&Vertex; 4],
    ctx: &BinCtx<'_>,
    layer: u8,
    backface_cull: bool,
) -> QuadResult {
    let [v0, v1, v2, v3] = verts;
    let [ax, ay, az] = ctx.screen_pos(v0.p);
    let [bx, by, bz] = ctx.screen_pos(v1.p);
    let [cx, cy, cz] = ctx.screen_pos(v2.p);
    let [dx, dy, dz] = ctx.screen_pos(v3.p);

    if (ax + cx - bx - dx).abs() > 1e-3 || (ay + cy - by - dy).abs() > 1e-3 {
        return QuadResult::Split;
    }

    let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
    if backface_cull {
        // Screen Y points down, so clip-space front-facing CCW (`perp_dot > 0`) has `area < 0`.
        if area >= -1e-7 {
            return QuadResult::Skip;
        }
    } else if area.abs() < 1e-7 {
        return QuadResult::Skip;
    }

    let min_x = ax.min(bx).min(cx).min(dx).floor().max(0.0);
    let min_y = ay.min(by).min(cy).min(dy).floor().max(0.0);
    let max_x = ax.max(bx).max(cx).max(dx).ceil().min(ctx.samples[0]);
    let max_y = ay.max(by).max(cy).max(dy).ceil().min(ctx.samples[1]);
    if min_x >= max_x || min_y >= max_y {
        return QuadResult::Skip;
    }

    if (az + cz - bz - dz).abs() > 1e-5
        || (v0.uv[0] + v2.uv[0] - v1.uv[0] - v3.uv[0]).abs() > 1e-5
        || (v0.uv[1] + v2.uv[1] - v1.uv[1] - v3.uv[1]).abs() > 1e-5
    {
        return QuadResult::Split;
    }
    for c in 0..4 {
        if i16::from(v0.color[c]) + i16::from(v2.color[c])
            != i16::from(v1.color[c]) + i16::from(v3.color[c])
        {
            return QuadResult::Split;
        }
    }

    let is_flat = v0.color == v1.color && v0.color == v2.color;
    let plane = build_plane(
        [v0, v1, v2],
        [[ax, ay, az], [bx, by, bz], [cx, cy, cz]],
        [min_x, min_y],
        area.recip(),
        [ctx.tex_w, ctx.tex_h],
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

    let (setup, grad) = make_prim(
        [min_x, min_y, max_x, max_y],
        pts,
        plane,
        v0.color,
        layer | 4,
    );
    QuadResult::Emit(setup, grad)
}

fn build_tri(
    verts: [&Vertex; 3],
    ctx: &BinCtx<'_>,
    layer: u8,
    backface_cull: bool,
) -> Option<(PrimSetup, Option<ColorGrad>)> {
    let [v0, v1, v2] = verts;
    let [ax, ay, az] = ctx.screen_pos(v0.p);
    let [bx, by, bz] = ctx.screen_pos(v1.p);
    let [cx, cy, cz] = ctx.screen_pos(v2.p);

    let area = (bx - ax) * (cy - ay) - (by - ay) * (cx - ax);
    if backface_cull {
        if area >= -1e-7 {
            return None;
        }
    } else if area.abs() < 1e-7 {
        return None;
    }

    let min_x = ax.min(bx).min(cx).floor().max(0.0);
    let min_y = ay.min(by).min(cy).floor().max(0.0);
    let max_x = ax.max(bx).max(cx).ceil().min(ctx.samples[0]);
    let max_y = ay.max(by).max(cy).ceil().min(ctx.samples[1]);
    if min_x >= max_x || min_y >= max_y {
        return None;
    }

    let is_flat = v0.color == v1.color && v0.color == v2.color;
    let plane = build_plane(
        verts,
        [[ax, ay, az], [bx, by, bz], [cx, cy, cz]],
        [min_x, min_y],
        area.recip(),
        [ctx.tex_w, ctx.tex_h],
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

    Some(make_prim(
        [min_x, min_y, max_x, max_y],
        [p0, p1, p2, [0.0, 0.0]],
        plane,
        v0.color,
        layer,
    ))
}

// ---------------------------------------------------------------------------
// AVX2 no-gather solid & contact-shadowed span fillers
// ---------------------------------------------------------------------------

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn load_tex8(tex_u32_ptr: *const i32, idx_arr: [i32; 8]) -> std::arch::x86_64::__m256i {
    let load = |idx: i32| std::ptr::read_unaligned(tex_u32_ptr.add(idx as usize));
    std::arch::x86_64::_mm256_setr_epi32(
        load(idx_arr[0]),
        load(idx_arr[1]),
        load(idx_arr[2]),
        load(idx_arr[3]),
        load(idx_arr[4]),
        load(idx_arr[5]),
        load(idx_arr[6]),
        load(idx_arr[7]),
    )
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn mul_div255_opaque(
    tex: std::arch::x86_64::__m256i,
    clo: std::arch::x86_64::__m256i,
    chi: std::arch::x86_64::__m256i,
) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    let zero = _mm256_setzero_si256();
    let c128 = _mm256_set1_epi16(128);
    let alpha_ff = _mm256_set1_epi32(0xFF00_0000_u32 as i32);
    let lo = _mm256_unpacklo_epi8(tex, zero);
    let hi = _mm256_unpackhi_epi8(tex, zero);
    let lo_p = _mm256_add_epi16(_mm256_mullo_epi16(lo, clo), c128);
    let lo_r = _mm256_srli_epi16::<8>(_mm256_add_epi16(lo_p, _mm256_srli_epi16::<8>(lo_p)));
    let hi_p = _mm256_add_epi16(_mm256_mullo_epi16(hi, chi), c128);
    let hi_r = _mm256_srli_epi16::<8>(_mm256_add_epi16(hi_p, _mm256_srli_epi16::<8>(hi_p)));
    _mm256_or_si256(_mm256_packus_epi16(lo_r, hi_r), alpha_ff)
}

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
    rgb: [u32; 3],
    tex_pixels: &[u8],
    tex_h_m1: i32,
) {
    use std::arch::x86_64::*;

    const { assert!(WIDTH == 1024) };
    let [cr, cg, cb] = rgb;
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
        let (cr16, cg16, cb16) = (cr as i16, cg as i16, cb as i16);
        let color16 = _mm256_setr_epi16(
            cr16, cg16, cb16, 255, cr16, cg16, cb16, 255, cr16, cg16, cb16, 255, cr16, cg16, cb16,
            255,
        );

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
                    let tex = load_tex8(tex_u32_ptr, idx_arr);
                    let packed = mul_div255_opaque(tex, color16, color16);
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
    mut rgb: [f32; 3],
    drgb_dx: [f32; 3],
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
            _mm256_set1_ps(rgb[0]),
            _mm256_mul_ps(_mm256_set1_ps(drgb_dx[0]), step_f),
        );
        let dr8 = _mm256_set1_ps(drgb_dx[0] * 8.0);
        let mut g_vec = _mm256_add_ps(
            _mm256_set1_ps(rgb[1]),
            _mm256_mul_ps(_mm256_set1_ps(drgb_dx[1]), step_f),
        );
        let dg8 = _mm256_set1_ps(drgb_dx[1] * 8.0);
        let mut b_vec = _mm256_add_ps(
            _mm256_set1_ps(rgb[2]),
            _mm256_mul_ps(_mm256_set1_ps(drgb_dx[2]), step_f),
        );
        let db8 = _mm256_set1_ps(drgb_dx[2] * 8.0);

        let zero_i = _mm256_setzero_si256();
        let max_u = _mm256_set1_epi32((WIDTH - 1) as i32);
        let max_v = _mm256_set1_epi32(tex_h_m1);
        let max_255 = _mm256_set1_epi32(255);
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
                    let tex = load_tex8(tex_u32_ptr, idx_arr);
                    let col = _mm256_or_si256(
                        _mm256_or_si256(ri, _mm256_slli_epi32::<8>(gi)),
                        _mm256_or_si256(_mm256_slli_epi32::<16>(bi), alpha_ff),
                    );
                    let packed = mul_div255_opaque(
                        tex,
                        _mm256_unpacklo_epi8(col, zero_i),
                        _mm256_unpackhi_epi8(col, zero_i),
                    );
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
        rgb[0] += drgb_dx[0] * fi;
        rgb[1] += drgb_dx[1] * fi;
        rgb[2] += drgb_dx[2] * fi;
    }

    let tex_h_m1_u = tex_h_m1 as usize;
    while i < len {
        if z <= *depth_ptr.add(i) {
            let tx = (u as usize).min(WIDTH - 1);
            let ty = (v as usize).min(tex_h_m1_u);
            let off = ((ty << 10) + tx) * 4;
            let ri = (rgb[0] + 0.5).clamp(0.0, 255.0) as u32;
            let gi = (rgb[1] + 0.5).clamp(0.0, 255.0) as u32;
            let bi = (rgb[2] + 0.5).clamp(0.0, 255.0) as u32;
            let r = div255_round(u32::from(*tex_pixels.get_unchecked(off)) * ri);
            let g = div255_round(u32::from(*tex_pixels.get_unchecked(off + 1)) * gi);
            let b = div255_round(u32::from(*tex_pixels.get_unchecked(off + 2)) * bi);
            *color_ptr.add(i) = u32::from_ne_bytes([r, g, b, 255]);
            *depth_ptr.add(i) = z;
        }
        z += dz_dx;
        u += du_dx;
        v += dv_dx;
        rgb[0] += drgb_dx[0];
        rgb[1] += drgb_dx[1];
        rgb[2] += drgb_dx[2];
        i += 1;
    }
}

// ---------------------------------------------------------------------------
// Scanline span rasterization for trapezoid slabs
// ---------------------------------------------------------------------------

fn rasterize_span_slab(
    prim: &PrimSetup,
    grads: &[ColorGrad],
    slab: SpanSlab,
    tile: &mut TileTarget<'_>,
) {
    let iy0 = ((slab.y_start - 0.5).ceil().max(tile.y0 as f32)) as usize;
    let iy1 = ((slab.y_end - 0.5).ceil().min((tile.y0 + tile.h) as f32)) as usize;
    if iy0 >= iy1 {
        return;
    }

    let layer = prim.flags & 3;
    let min_x_f = prim.min_x as f32;
    let min_y_f = prim.min_y as f32;
    let tx0_f = tile.x0 as f32;
    let tx1_f = (tile.x0 + tile.w) as f32;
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
            let xl = slab.xl_base + (yf - slab.yl_anchor) * slab.xl_slope;
            let xr = slab.xr_base + (yf - slab.yr_anchor) * slab.xr_slope;
            let xs = ((xl - 0.5).ceil().max(tx0_f)) as usize;
            let xe = ((xr - 0.5).ceil().min(tx1_f)) as usize;
            if xs < xe {
                let dxf = xs as f32 - min_x_f;
                let len = xe - xs;
                let mut z = z_y + prim.dz_dx * dxf;
                let mut u = u_y + prim.du_dx * dxf;
                let mut v = v_y + prim.dv_dx * dxf;
                let row_idx = (y - tile.y0) * tile.w + (xs - tile.x0);
                let depth_row = &mut tile.depth[row_idx..row_idx + len];
                let color_row = &mut tile.color[row_idx..row_idx + len];

                #[cfg(target_arch = "x86_64")]
                if tile.use_avx2 && len >= 8 {
                    // SAFETY: `tile.use_avx2` verified AVX2 support; texel coords are clamped.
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
                            [cr, cg, cb],
                            tile.tex,
                            tile.tex_h_m1 as i32,
                        );
                    }
                    z_y += prim.dz_dy;
                    u_y += prim.du_dy;
                    v_y += prim.dv_dy;
                    continue;
                }
                for i in 0..len {
                    if z <= depth_row[i] {
                        let tx = (u as usize).min(WIDTH - 1);
                        let ty = (v as usize).min(tile.tex_h_m1);
                        let off = (ty * WIDTH + tx) * 4;
                        let r = div255_round(u32::from(tile.tex[off]) * cr);
                        let g = div255_round(u32::from(tile.tex[off + 1]) * cg);
                        let b = div255_round(u32::from(tile.tex[off + 2]) * cb);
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
            let xl = slab.xl_base + (yf - slab.yl_anchor) * slab.xl_slope;
            let xr = slab.xr_base + (yf - slab.yr_anchor) * slab.xr_slope;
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
                let row_idx = (y - tile.y0) * tile.w + (xs - tile.x0);
                let depth_row = &mut tile.depth[row_idx..row_idx + len];
                let color_row = &mut tile.color[row_idx..row_idx + len];

                #[cfg(target_arch = "x86_64")]
                if tile.use_avx2 && len >= 8 {
                    // SAFETY: `tile.use_avx2` verified AVX2 support; texel coords are clamped.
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
                            [cr, cg, cb],
                            [g.dr_dx, g.dg_dx, g.db_dx],
                            tile.tex,
                            tile.tex_h_m1 as i32,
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
                for i in 0..len {
                    if z <= depth_row[i] {
                        let tx = (u as usize).min(WIDTH - 1);
                        let ty = (v as usize).min(tile.tex_h_m1);
                        let off = (ty * WIDTH + tx) * 4;
                        let ri = (cr + 0.5).clamp(0.0, 255.0) as u32;
                        let gi = (cg + 0.5).clamp(0.0, 255.0) as u32;
                        let bi = (cb + 0.5).clamp(0.0, 255.0) as u32;
                        let r = div255_round(u32::from(tile.tex[off]) * ri);
                        let g_ = div255_round(u32::from(tile.tex[off + 1]) * gi);
                        let b = div255_round(u32::from(tile.tex[off + 2]) * bi);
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
    let (mut rgba_y, drgba_dx, drgba_dy) = if prim.grad_idx == u32::MAX {
        (prim.flat_color.map(f32::from), [0.0; 4], [0.0; 4])
    } else {
        let g = &grads[prim.grad_idx as usize];
        (
            [
                g.r_0 + g.dr_dy * dy_start,
                g.g_0 + g.dg_dy * dy_start,
                g.b_0 + g.db_dy * dy_start,
                g.a_0 + g.da_dy * dy_start,
            ],
            [g.dr_dx, g.dg_dx, g.db_dx, g.da_dx],
            [g.dr_dy, g.dg_dy, g.db_dy, g.da_dy],
        )
    };

    for y in iy0..iy1 {
        let yf = y as f32 + 0.5;
        let xl = slab.xl_base + (yf - slab.yl_anchor) * slab.xl_slope;
        let xr = slab.xr_base + (yf - slab.yr_anchor) * slab.xr_slope;
        let xs = ((xl - 0.5).ceil().max(tx0_f)) as usize;
        let xe = ((xr - 0.5).ceil().min(tx1_f)) as usize;
        if xs < xe {
            let dxf = xs as f32 - min_x_f;
            let len = xe - xs;
            let mut z = z_y + prim.dz_dx * dxf;
            let mut u = u_y + prim.du_dx * dxf;
            let mut v = v_y + prim.dv_dx * dxf;
            let mut c = [
                rgba_y[0] + drgba_dx[0] * dxf,
                rgba_y[1] + drgba_dx[1] * dxf,
                rgba_y[2] + drgba_dx[2] * dxf,
                rgba_y[3] + drgba_dx[3] * dxf,
            ];
            let row_idx = (y - tile.y0) * tile.w + (xs - tile.x0);
            let depth_row = &mut tile.depth[row_idx..row_idx + len];
            let color_row = &mut tile.color[row_idx..row_idx + len];
            for i in 0..len {
                if z <= depth_row[i] + z_eps {
                    let tx = (u as usize).min(WIDTH - 1);
                    let ty = (v as usize).min(tile.tex_h_m1);
                    let off = (ty * WIDTH + tx) * 4;
                    let ta = tile.tex[off + 3];
                    if ta != 0 {
                        let sa = f32::from(ta) * c[3] * (1.0 / 255.0);
                        let alpha = sa * (1.0 / 255.0);
                        if alpha >= 0.01 {
                            let sr = f32::from(tile.tex[off]) * c[0] * (1.0 / 255.0);
                            let sg = f32::from(tile.tex[off + 1]) * c[1] * (1.0 / 255.0);
                            let sb = f32::from(tile.tex[off + 2]) * c[2] * (1.0 / 255.0);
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
                for ch in 0..4 {
                    c[ch] += drgba_dx[ch];
                }
            }
        }
        z_y += prim.dz_dy;
        u_y += prim.du_dy;
        v_y += prim.dv_dy;
        for ch in 0..4 {
            rgba_y[ch] += drgba_dy[ch];
        }
    }
}

fn rasterize_prim_in_tile(prim: &PrimSetup, grads: &[ColorGrad], tile: &mut TileTarget<'_>) {
    if (prim.flags & 4) != 0 {
        // Convex CW quad with topmost vertex at `pts[0]`.
        let p = &prim.pts;
        let mut li = 0usize;
        let mut ri = 0usize;
        let mut l_next = 3usize;
        let mut r_next = 1usize;
        let mut y_cur = p[0][1];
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
            rasterize_span_slab(
                prim,
                grads,
                SpanSlab {
                    y_start: y_cur,
                    y_end: y_next,
                    xl_base: p[li][0],
                    yl_anchor: p[li][1],
                    xl_slope: (p[l_next][0] - p[li][0]) / (yl_end - p[li][1]),
                    xr_base: p[ri][0],
                    yr_anchor: p[ri][1],
                    xr_slope: (p[r_next][0] - p[ri][0]) / (yr_end - p[ri][1]),
                },
                tile,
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
    let p1_is_left = p1[0] < p0[0] + (p1[1] - p0[1]) * dx_long;

    if p1[1] > p0[1] {
        let dx_top = (p1[0] - p0[0]) / (p1[1] - p0[1]);
        let (xl_slope, xr_slope) = if p1_is_left {
            (dx_top, dx_long)
        } else {
            (dx_long, dx_top)
        };
        rasterize_span_slab(
            prim,
            grads,
            SpanSlab {
                y_start: p0[1],
                y_end: p1[1],
                xl_base: p0[0],
                yl_anchor: p0[1],
                xl_slope,
                xr_base: p0[0],
                yr_anchor: p0[1],
                xr_slope,
            },
            tile,
        );
    }
    if p2[1] > p1[1] {
        let dx_bot = (p2[0] - p1[0]) / (p2[1] - p1[1]);
        let slab = if p1_is_left {
            SpanSlab {
                y_start: p1[1],
                y_end: p2[1],
                xl_base: p1[0],
                yl_anchor: p1[1],
                xl_slope: dx_bot,
                xr_base: p0[0],
                yr_anchor: p0[1],
                xr_slope: dx_long,
            }
        } else {
            SpanSlab {
                y_start: p1[1],
                y_end: p2[1],
                xl_base: p0[0],
                yl_anchor: p0[1],
                xl_slope: dx_long,
                xr_base: p1[0],
                yr_anchor: p1[1],
                xr_slope: dx_bot,
            }
        };
        rasterize_span_slab(prim, grads, slab, tile);
    }
}

/// Write a rendered sample tile into the output band (`premultiplied`, `scale == 1`, or `scale == 2`).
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

struct SetupOut {
    prims: Vec<PrimSetup>,
    grads: Vec<ColorGrad>,
    tile_counts: Vec<u32>,
    total_binned: usize,
}

fn setup_index_range(
    ctx: &BinCtx<'_>,
    indices: &[u32],
    layer: u8,
    backface_cull: bool,
    out: &mut SetupOut,
    cancel: &AtomicBool,
) -> Result<()> {
    let tris = indices.as_chunks::<3>().0;
    let mut i = 0usize;
    let mut emit = |mut setup: PrimSetup, grad: Option<ColorGrad>| -> Result<()> {
        if let Some(g) = grad {
            setup.grad_idx = out.grads.len() as u32;
            out.grads.push(g);
        }
        let tx0 = setup.min_x as usize / ctx.tile_s;
        let tx1 = (setup.max_x as usize - 1) / ctx.tile_s;
        let ty0 = setup.min_y as usize / ctx.tile_s;
        let ty1 = (setup.max_y as usize - 1) / ctx.tile_s;
        out.total_binned += (tx1 - tx0 + 1) * (ty1 - ty0 + 1);
        ensure!(
            out.total_binned <= MAX_TILE_REFERENCES,
            "view exceeds raster budget"
        );
        for ty in ty0..=ty1 {
            let row = ty * ctx.tiles_x;
            for tx in tx0..=tx1 {
                out.tile_counts[row + tx] += 1;
            }
        }
        out.prims.push(setup);
        Ok(())
    };

    while i < tris.len() {
        if i & 1023 == 0 {
            check(cancel)?;
        }
        // Pair `[a, b, c]` + `[a, c, d]` into a single convex planar quad primitive.
        if i + 1 < tris.len() {
            let t0 = tris[i];
            let t1 = tris[i + 1];
            if t0[0] == t1[0] && t0[2] == t1[1] {
                match try_build_quad(
                    [
                        &ctx.vertices[t0[0] as usize],
                        &ctx.vertices[t0[1] as usize],
                        &ctx.vertices[t0[2] as usize],
                        &ctx.vertices[t1[2] as usize],
                    ],
                    ctx,
                    layer,
                    backface_cull,
                ) {
                    QuadResult::Emit(setup, grad) => {
                        emit(setup, grad)?;
                        i += 2;
                        continue;
                    }
                    QuadResult::Skip => {
                        i += 2;
                        continue;
                    }
                    QuadResult::Split => {}
                }
            }
        }
        let t = tris[i];
        if let Some((setup, grad)) = build_tri(
            [
                &ctx.vertices[t[0] as usize],
                &ctx.vertices[t[1] as usize],
                &ctx.vertices[t[2] as usize],
            ],
            ctx,
            layer,
            backface_cull,
        ) {
            emit(setup, grad)?;
        }
        i += 1;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn draw_tiled(
    mesh: &Mesh,
    view: Option<&Projection>,
    assets: &Assets,
    pool_cell: Option<&OnceLock<WorkerPool>>,
    size: [u32; 2],
    scale: u32,
    unpremultiply: bool,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    let [width, height] = size.map(|n| n as usize);
    let out_len = width * height * 4;
    let mut out = vec![0u8; out_len];
    if mesh.indices.is_empty() {
        return Ok(out);
    }

    let samples = size.map(|n| (n * scale) as f32);
    let half = samples.map(|n| n * 0.5);
    let tex_h = assets.atlas_height();
    let tex_h_m1 = tex_h - 1;
    let tile_s = TILE_OUT * scale as usize;
    let tiles_x = width.div_ceil(TILE_OUT);
    let tiles_y = height.div_ceil(TILE_OUT);
    let num_tiles = tiles_x * tiles_y;
    let ctx = BinCtx {
        vertices: &mesh.vertices,
        half,
        samples,
        tex_w: WIDTH as f32,
        tex_h: tex_h as f32,
        tile_s,
        tiles_x,
        transform: view.map(|p| ScreenTransform::from_projection(p, half)),
    };

    let solid_end = (mesh.solid_indices as usize).min(mesh.indices.len());
    let opaque_end = (mesh.opaque_indices as usize).min(mesh.indices.len());

    // Build `(index_slice, layer, backface_cull)` list; for Orbit meshes with
    // direction buckets, only visible face directions enter setup at all.
    let mut batches: Vec<(&[u32], u8, bool)> = Vec::with_capacity(15);
    if let Some(proj) = view {
        if mesh.has_orbit_buckets {
            let vis = proj.visible_buckets();
            for (b, range) in mesh.solid_buckets.iter().enumerate() {
                if vis[b] && !range.is_empty() {
                    let s = &mesh.indices[range.start as usize..range.end as usize];
                    batches.push((s, LAYER_SOLID, b == crate::mesh::BUCKET_OTHER));
                }
            }
            for (b, range) in mesh.cutout_buckets.iter().enumerate() {
                if vis[b] && !range.is_empty() {
                    let s = &mesh.indices[range.start as usize..range.end as usize];
                    batches.push((s, LAYER_CUTOUT, b == crate::mesh::BUCKET_OTHER));
                }
            }
        } else {
            if solid_end > 0 {
                batches.push((&mesh.indices[..solid_end], LAYER_SOLID, true));
            }
            if opaque_end > solid_end {
                batches.push((&mesh.indices[solid_end..opaque_end], LAYER_CUTOUT, true));
            }
        }
        if !proj.glass_indices.is_empty() {
            batches.push((&proj.glass_indices, LAYER_BLEND, true));
        }
    } else {
        if solid_end > 0 {
            batches.push((&mesh.indices[..solid_end], LAYER_SOLID, false));
        }
        if opaque_end > solid_end {
            batches.push((&mesh.indices[solid_end..opaque_end], LAYER_CUTOUT, false));
        }
        if mesh.indices.len() > opaque_end {
            batches.push((&mesh.indices[opaque_end..], LAYER_BLEND, false));
        }
    }

    let total_indices: usize = batches.iter().map(|(s, _, _)| s.len()).sum();
    if total_indices == 0 {
        return Ok(out);
    }
    let total_tris = total_indices / 3;
    let est_prims = (total_indices / 6).max(1);

    let pool: Option<&WorkerPool> = pool_cell.and_then(|cell| {
        if let Some(existing) = cell.get() {
            Some(existing)
        } else if samples[0].max(samples[1]) >= 256. || total_tris >= 2048 {
            Some(cell.get_or_init(WorkerPool::new))
        } else {
            None
        }
    });

    let mut setup = SetupOut {
        prims: Vec::with_capacity(est_prims),
        grads: Vec::new(),
        tile_counts: vec![0u32; num_tiles],
        total_binned: 0,
    };

    if let Some(p) = pool.filter(|p| p.max_threads() > 1 && total_tris >= 4096) {
        let workers = p.max_threads().min(8);
        for (slice, layer, backface_cull) in batches {
            if slice.len() < 6 * 512 {
                setup_index_range(&ctx, slice, layer, backface_cull, &mut setup, cancel)?;
                continue;
            }
            let num_quads = slice.len() / 6;
            let chunk_quads = num_quads.div_ceil(workers);
            let active = num_quads.div_ceil(chunk_quads).min(workers);
            let slots: Vec<Mutex<Option<Result<SetupOut>>>> =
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
                let mut local = SetupOut {
                    prims: Vec::with_capacity(sub.len() / 6 + 1),
                    grads: Vec::new(),
                    tile_counts: vec![0u32; num_tiles],
                    total_binned: 0,
                };
                let result = setup_index_range(&ctx, sub, layer, backface_cull, &mut local, cancel)
                    .map(|()| local);
                *slots[wid].lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
            });
            check(cancel)?;
            for slot in slots {
                if let Some(result) = slot.into_inner().unwrap_or_else(|e| e.into_inner()) {
                    let mut local = result?;
                    ensure!(
                        setup.total_binned + local.total_binned <= MAX_TILE_REFERENCES,
                        "view exceeds raster budget"
                    );
                    let grad_off = setup.grads.len() as u32;
                    if grad_off > 0 && !local.grads.is_empty() {
                        for pr in &mut local.prims {
                            if pr.grad_idx != u32::MAX {
                                pr.grad_idx += grad_off;
                            }
                        }
                    }
                    setup.grads.extend(local.grads);
                    setup.prims.extend(local.prims);
                    for (dst, src) in setup.tile_counts.iter_mut().zip(local.tile_counts) {
                        *dst += src;
                    }
                    setup.total_binned += local.total_binned;
                }
            }
        }
    } else {
        for (slice, layer, backface_cull) in batches {
            setup_index_range(&ctx, slice, layer, backface_cull, &mut setup, cancel)?;
        }
    }

    if setup.prims.is_empty() {
        return Ok(out);
    }

    let mut tile_offsets = Vec::with_capacity(num_tiles + 1);
    let mut acc = 0usize;
    for &c in &setup.tile_counts {
        tile_offsets.push(acc);
        acc += c as usize;
    }
    tile_offsets.push(acc);

    let mut tile_cursor = tile_offsets[..num_tiles].to_vec();
    let mut binned = vec![0u32; setup.total_binned];
    for (prim_idx, p) in setup.prims.iter().enumerate() {
        if prim_idx % 1024 == 0 {
            check(cancel)?;
        }
        let tx0 = p.min_x as usize / tile_s;
        let tx1 = (p.max_x as usize - 1) / tile_s;
        let ty0 = p.min_y as usize / tile_s;
        let ty1 = (p.max_y as usize - 1) / tile_s;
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

    let scale_u = scale as usize;
    let band_bytes = width * TILE_OUT * 4;

    assets.with_pixels(false, |tex_pixels| {
        let process_band =
            |ty: usize, band: &mut [u8], tile_color: &mut Vec<u32>, tile_depth: &mut Vec<f32>| {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let out_y0 = ty * TILE_OUT;
                let out_h = (height - out_y0).min(TILE_OUT);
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
                    let out_w = (width - out_x0).min(TILE_OUT);
                    let sx0 = out_x0 * scale_u;
                    let sw = out_w * scale_u;
                    let pixels = sw * sh;
                    tile_color.clear();
                    tile_color.resize(pixels, 0);
                    tile_depth.clear();
                    tile_depth.resize(pixels, 1.0);

                    let mut target = TileTarget {
                        x0: sx0,
                        y0: sy0,
                        w: sw,
                        h: sh,
                        color: tile_color,
                        depth: tile_depth,
                        tex: tex_pixels,
                        tex_h_m1,
                        use_avx2,
                    };
                    for &prim_idx in &binned[start..end] {
                        rasterize_prim_in_tile(
                            &setup.prims[prim_idx as usize],
                            &setup.grads,
                            &mut target,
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
                        width,
                    );
                }
            };

        if let Some(pool) =
            pool.filter(|p| p.max_threads() > 1 && tiles_y > 1 && setup.total_binned >= 256)
        {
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
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                process_band(ty, band, &mut tile_color, &mut tile_depth);
            }
        }
    });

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
    draw_tiled(mesh, None, assets, None, [size; 2], 1, false, cancel)
}

/// Draw and resolve (`scale = 1` or `2`) directly into straight-alpha `size x size` RGBA,
/// optionally projecting world-space vertices with `view` inside the parallel setup workers.
pub(crate) fn draw_resolved_view(
    mesh: &Mesh,
    view: Option<&Projection>,
    assets: &Assets,
    pool: &OnceLock<WorkerPool>,
    size: [u32; 2],
    scale: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    draw_tiled(mesh, view, assets, Some(pool), size, scale, true, cancel)
}

#[cfg(test)]
pub(crate) fn draw_resolved(
    mesh: &Mesh,
    assets: &Assets,
    pool: &OnceLock<WorkerPool>,
    size: [u32; 2],
    scale: u32,
    cancel: &AtomicBool,
) -> Result<Vec<u8>> {
    draw_resolved_view(mesh, None, assets, pool, size, scale, cancel)
}
