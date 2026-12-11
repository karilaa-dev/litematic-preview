use super::*;
use litematic_engine::{Image, SceneStats, FRAME_FILL};
use windows::Win32::Graphics::Gdi::*;

pub(crate) fn info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    }
}

fn dimensions(image: &Image) -> Result<(i32, i32)> {
    if !(1..=2048).contains(&image.width)
        || !(1..=2048).contains(&image.height)
        || image.rgba.len() != (image.width * image.height * 4) as usize
    {
        return Err(E_INVALIDARG.into());
    }
    Ok((image.width as i32, image.height as i32))
}

// Preview backdrop compositing takes premultiplied BGRA with top-down rows.
fn convert(src: &[u8], dst: &mut [u8]) {
    for (r, w) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
    {
        let a = u32::from(r[3]);
        if a == 255 {
            w[0] = r[2];
            w[1] = r[1];
            w[2] = r[0];
            w[3] = 255;
        } else if a == 0 {
            *w = [0; 4];
        } else {
            for i in 0..3 {
                let v = u32::from(r[2 - i]) * a + 128;
                w[i] = ((v + (v >> 8)) >> 8) as u8;
            }
            w[3] = r[3];
        }
    }
}

// IThumbnailProvider::GetThumbnail with WTSAT_ARGB matches Windows' native PNG
// thumbnail provider: top-down straight (non-premultiplied) BGRA. Filling fully
// transparent pixels with white (255, 255, 255, 0) keeps them transparent when
// alpha is preserved (PNG/BMP thumbcache) and prevents black squares if Windows
// 11's thumbcache drops alpha while downscaling a larger cached tier to JPEG.
fn convert_thumbnail(src: &[u8], dst: &mut [u8]) {
    for (r, w) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
    {
        if r[3] == 0 {
            *w = [255, 255, 255, 0];
        } else {
            w[0] = r[2];
            w[1] = r[1];
            w[2] = r[0];
            w[3] = r[3];
        }
    }
}

pub(crate) fn thumbnail(image: &Image) -> Result<HBITMAP> {
    let (width, height) = dimensions(image)?;
    let mut ptr = null_mut();
    unsafe {
        let bitmap = CreateDIBSection(
            None,
            &info(width, height),
            DIB_RGB_COLORS,
            &mut ptr,
            None,
            0,
        )?;
        convert_thumbnail(
            &image.rgba,
            std::slice::from_raw_parts_mut(ptr.cast(), image.rgba.len()),
        );
        Ok(bitmap)
    }
}

pub(crate) struct Frame {
    pub width: i32,
    pub height: i32,
    pub pixels: Vec<u8>,
}
impl Frame {
    // Keep the complete viewport, including its empty space. Cropping this DIB
    // to visible pixels would undo camera panning and zooming at paint time.
    pub fn viewport(image: &Image) -> Result<Self> {
        let (width, height) = dimensions(image)?;
        let mut pixels = vec![0; image.rgba.len()];
        convert(&image.rgba, &mut pixels);
        Ok(Self {
            width,
            height,
            pixels,
        })
    }

    pub fn new(image: &Image) -> Result<Self> {
        let (width, height) = dimensions(image)?;
        let stride = width as usize * 4;
        let (mut left, mut right, mut top, mut bottom) = (width as usize, 0, height as usize, 0);
        for (y, row) in image.rgba.chunks_exact(stride).enumerate() {
            let row = row.as_chunks::<4>().0;
            if let Some(x) = row.iter().position(|p| p[3] != 0) {
                left = left.min(x);
                right = right.max(row.iter().rposition(|p| p[3] != 0).unwrap() + 1);
                top = top.min(y);
                bottom = y + 1;
            }
        }
        // Keep an empty schematic paintable as a single background pixel.
        if bottom == 0 {
            (left, right, top, bottom) = (0, 1, 0, 1);
        }
        let row_bytes = (right - left) * 4;
        let mut pixels = vec![0; (bottom - top) * row_bytes];
        for (src, dst) in image.rgba[top * stride..bottom * stride]
            .chunks_exact(stride)
            .zip(pixels.chunks_exact_mut(row_bytes))
        {
            convert(&src[left * 4..right * 4], dst);
        }
        Ok(Self {
            width: (right - left) as i32,
            height: (bottom - top) as i32,
            pixels,
        })
    }

    pub fn display_size(&self, w: i32, h: i32) -> (i32, i32) {
        let scale = (f64::from(w) / f64::from(self.width))
            .min(f64::from(h) / f64::from(self.height))
            * f64::from(FRAME_FILL);
        let fit = |n| (f64::from(n) * scale).round() as i32;
        (
            fit(self.width).max(1).min(w),
            fit(self.height).max(1).min(h),
        )
    }
}

/// Neutral medium-gray preview backdrop (`#606060`), matching light and dark
/// blocks consistently across Windows themes.
pub(crate) const BG_GRAY: u8 = 96;
pub(crate) const LABEL_COLOR: u32 = 0x00F0F0F0;

/// Paint a `width` × `height` BGRA canvas into `out` (reusing its allocation):
/// flat medium gray, then `frame` composited into `dst` = (x, y, w, h).
pub(crate) fn backdrop_into(
    out: &mut Vec<u8>,
    width: i32,
    height: i32,
    frame: Option<(&Frame, [i32; 4])>,
) {
    let (cw, ch) = (width.max(1) as usize, height.max(1) as usize);
    let len = cw * ch * 4;
    out.resize(len, 0);
    let bg = [BG_GRAY, BG_GRAY, BG_GRAY, 255];
    let bg_u32 = u32::from(BG_GRAY);

    // 1:1 fast path for full-viewport interactive frames: single linear pass,
    // zero per-pixel coordinate division or temporary index table allocation.
    if let Some((f, [0, 0, w, h])) = frame {
        if w as usize == cw && h as usize == ch && f.width == w && f.height == h {
            for (s, px) in f
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .zip(out.as_chunks_mut::<4>().0)
            {
                let a = s[3];
                if a == 255 {
                    *px = [s[0], s[1], s[2], 255];
                } else if a == 0 {
                    *px = bg;
                } else {
                    let inv = 255 - u32::from(a);
                    let v = bg_u32 * inv + 128;
                    let bg_contrib = (v + (v >> 8)) >> 8;
                    *px = [
                        (u32::from(s[0]) + bg_contrib).min(255) as u8,
                        (u32::from(s[1]) + bg_contrib).min(255) as u8,
                        (u32::from(s[2]) + bg_contrib).min(255) as u8,
                        255,
                    ];
                }
            }
            return;
        }
    }

    for px in out.as_chunks_mut::<4>().0 {
        *px = bg;
    }
    let Some((f, [x0, y0, w, h])) =
        frame.filter(|(f, [_, _, w, h])| *w > 0 && *h > 0 && f.width > 0 && f.height > 0)
    else {
        return;
    };
    let x_start = x0.max(0).min(cw as i32) as usize;
    let x_end = (x0 + w).max(0).min(cw as i32) as usize;
    let y_start = y0.max(0).min(ch as i32) as usize;
    let y_end = (y0 + h).max(0).min(ch as i32) as usize;
    if x_start >= x_end || y_start >= y_end {
        return;
    }
    let src_x: Vec<usize> = (x_start..x_end)
        .map(|x| ((x as i64 - x0 as i64) * f.width as i64 / w as i64) as usize)
        .collect();
    for y in y_start..y_end {
        let sy = ((y as i64 - y0 as i64) * f.height as i64 / h as i64) as usize;
        let src_row = &f.pixels[sy * f.width as usize * 4..(sy + 1) * f.width as usize * 4];
        let dst_row = &mut out[y * cw * 4..][x_start * 4..x_end * 4];
        for (&sx, px) in src_x.iter().zip(dst_row.as_chunks_mut::<4>().0) {
            let s = &src_row[sx * 4..sx * 4 + 4];
            let a = s[3];
            if a == 255 {
                *px = [s[0], s[1], s[2], 255];
            } else if a != 0 {
                let inv = 255 - u32::from(a);
                let bg_contrib = {
                    let v = bg_u32 * inv + 128;
                    (v + (v >> 8)) >> 8
                };
                *px = [
                    (u32::from(s[0]) + bg_contrib).min(255) as u8,
                    (u32::from(s[1]) + bg_contrib).min(255) as u8,
                    (u32::from(s[2]) + bg_contrib).min(255) as u8,
                    255,
                ];
            }
        }
    }
}

/// Paint a `width` × `height` BGRA canvas: flat medium gray, then `frame`
/// scaled (nearest) into `dst` = (x, y, w, h).
#[cfg(test)]
pub(crate) fn backdrop(width: i32, height: i32, frame: Option<(&Frame, [i32; 4])>) -> Vec<u8> {
    let mut out = Vec::new();
    backdrop_into(&mut out, width, height, frame);
    out
}

/// Alpha-blend an antialiased translucent rounded badge into a BGRA canvas.
/// Dark neutral charcoal (BGR) and its opacity for overlays on the backdrop
/// (~#484B4B over #606060).
pub(crate) const PILL_FILL: [u8; 3] = [42, 42, 38];
pub(crate) const PILL_ALPHA: f32 = 0.42;

/// An antialiased rounded rectangle blended over the opaque canvas.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Shape {
    pub rect: [i32; 4],
    pub radius: f32,
    /// BGR.
    pub color: [u8; 3],
    pub alpha: f32,
}

impl Shape {
    pub fn new(rect: [i32; 4], radius: f32, color: [u8; 3], alpha: f32) -> Self {
        Self {
            rect,
            radius,
            color,
            alpha,
        }
    }
}

pub(crate) fn fill_rounded(canvas: &mut [u8], width: i32, height: i32, shape: &Shape) {
    let [rx, ry, rw, rh] = shape.rect;
    if width <= 0 || height <= 0 || rw <= 0 || rh <= 0 {
        return;
    }
    let x0 = rx.max(0).min(width);
    let y0 = ry.max(0).min(height);
    let x1 = (rx + rw).max(0).min(width);
    let y1 = (ry + rh).max(0).min(height);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let cx = rx as f32 + rw as f32 * 0.5;
    let cy = ry as f32 + rh as f32 * 0.5;
    let hx = rw as f32 * 0.5;
    let hy = rh as f32 * 0.5;
    let r = shape.radius.clamp(0.0, hx.min(hy));
    let fill = shape.color.map(f32::from);
    let fill_alpha = shape.alpha.clamp(0.0, 1.0);
    let stride = width as usize * 4;
    for y in y0..y1 {
        let dy = (y as f32 + 0.5 - cy).abs() - (hy - r);
        let row = &mut canvas[y as usize * stride..];
        for x in x0..x1 {
            let dx = (x as f32 + 0.5 - cx).abs() - (hx - r);
            let dist = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - r;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let a = cov * fill_alpha;
            let inv = 1.0 - a;
            let off = x as usize * 4;
            for c in 0..3 {
                row[off + c] = (f32::from(row[off + c]) * inv + fill[c] * a)
                    .round()
                    .clamp(0.0, 255.0) as u8;
            }
            row[off + 3] = 255;
        }
    }
}

pub(crate) fn format_stats(stats: SceneStats) -> String {
    let digits = stats.blocks.to_string();
    let mut grouped = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        let left = digits.len() - i;
        if i > 0 && left.is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(ch);
    }
    let unit = if stats.blocks == 1 { "block" } else { "blocks" };
    let [w, h, l] = stats.size;
    format!("{grouped} {unit} \u{00B7} {w} \u{00D7} {h} \u{00D7} {l}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pane_fits_visible_pixels_in_portrait_and_landscape() {
        let mut image = Image {
            width: 40,
            height: 40,
            rgba: vec![0; 40 * 40 * 4],
        };
        let empty = Frame::new(&image).unwrap();
        assert_eq!((empty.width, empty.height), (1, 1));
        assert_eq!(empty.pixels, [0, 0, 0, 0]);
        for (x, y) in [(7, 2), (11, 31)] {
            image.rgba[(y * 40 + x) * 4 + 3] = 1;
        }
        let portrait = Frame::new(&image).unwrap();
        assert_eq!((portrait.width, portrait.height), (5, 30));
        assert_eq!(portrait.pixels[3], 1);
        assert_eq!(portrait.pixels.last(), Some(&1));
        assert_eq!(portrait.display_size(128, 320), (52, 310));
        assert_eq!(portrait.display_size(320, 128), (21, 124));
        assert_eq!(portrait.display_size(0, 0), (0, 0));
    }

    #[test]
    fn backdrop_is_medium_gray_under_the_frame_and_pill() {
        let image = Image {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 0],
        };
        let frame = Frame::viewport(&image).unwrap();
        let mut canvas = backdrop(24, 24, Some((&frame, [0, 2, 4, 2])));
        fn px(buf: &[u8], x: usize, y: usize) -> &[u8] {
            &buf[(y * 24 + x) * 4..(y * 24 + x) * 4 + 4]
        }
        assert!(canvas.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        // Opaque red covers the left half of the placed rows.
        assert_eq!(px(&canvas, 0, 2), [0, 0, 255, 255]);
        assert_eq!(px(&canvas, 1, 3), [0, 0, 255, 255]);
        // Transparent pixels show flat medium gray.
        assert_eq!(px(&canvas, 2, 2), [BG_GRAY, BG_GRAY, BG_GRAY, 255]);
        assert_eq!(px(&canvas, 20, 20), [BG_GRAY, BG_GRAY, BG_GRAY, 255]);
        // Rounded pill darkens its interior while leaving the rounded corner outside untouched.
        fill_rounded(
            &mut canvas,
            24,
            24,
            &Shape::new([4, 8, 16, 12], 5.0, PILL_FILL, PILL_ALPHA),
        );
        assert!(px(&canvas, 12, 14)[0] < BG_GRAY - 10);
        assert_eq!(px(&canvas, 4, 8), [BG_GRAY, BG_GRAY, BG_GRAY, 255]);
    }

    #[test]
    fn formats_block_count_and_dimensions_like_hud() {
        assert_eq!(
            format_stats(SceneStats {
                blocks: 17_825,
                size: [60, 18, 50],
            }),
            "17,825 blocks \u{00B7} 60 \u{00D7} 18 \u{00D7} 50"
        );
        assert_eq!(
            format_stats(SceneStats {
                blocks: 1,
                size: [1, 1, 1],
            }),
            "1 block \u{00B7} 1 \u{00D7} 1 \u{00D7} 1"
        );
        assert_eq!(
            format_stats(SceneStats {
                blocks: 1_234_567,
                size: [151, 84, 151],
            }),
            "1,234,567 blocks \u{00B7} 151 \u{00D7} 84 \u{00D7} 151"
        );
    }

    #[test]
    fn dib_rows_are_top_down_and_thumbnail_uses_straight_bgra() {
        let image = Image {
            width: 1,
            height: 3,
            rgba: vec![255, 128, 32, 128, 12, 34, 56, 255, 230, 54, 79, 0],
        };
        let bitmap = thumbnail(&image).unwrap();
        unsafe {
            let mut dib = DIBSECTION::default();
            let size = size_of::<DIBSECTION>() as i32;
            assert_eq!(
                GetObjectW(
                    bitmap.into(),
                    size,
                    Some((&mut dib as *mut DIBSECTION).cast())
                ),
                size
            );
            assert_eq!(dib.dsBm.bmBitsPixel, 32);
            let pixels = std::slice::from_raw_parts(dib.dsBm.bmBits as *const u8, 12);
            assert_eq!(
                pixels,
                [32, 128, 255, 128, 56, 34, 12, 255, 255, 255, 255, 0]
            );
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bitmap.into());
            // COLORREF is 0x00bbggrr. Sample the rows with GDI's logical coordinates.
            assert_eq!(GetPixel(dc, 0, 0), COLORREF(0x002080ff));
            assert_eq!(GetPixel(dc, 0, 1), COLORREF(0x0038220c));
            SelectObject(dc, old);
            let _ = DeleteDC(dc);
            assert!(DeleteObject(bitmap.into()).as_bool());
        }
    }
}
