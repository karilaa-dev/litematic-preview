use super::*;
use litematic_engine::{Image, FRAME_FILL};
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

// Explorer expects premultiplied BGRA. The preview uses SRCCOPY after compositing
// onto the host's window background. Both DIBs retain the input's top-down rows.
fn convert(src: &[u8], dst: &mut [u8], background: [u8; 3]) {
    let bg = [
        u32::from(background[0]),
        u32::from(background[1]),
        u32::from(background[2]),
    ];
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
            w[0] = background[0];
            w[1] = background[1];
            w[2] = background[2];
            w[3] = 0;
        } else {
            let inv = 255 - a;
            for i in 0..3 {
                let v = u32::from(r[2 - i]) * a + bg[i] * inv + 128;
                w[i] = ((v + (v >> 8)) >> 8) as u8;
            }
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
        convert(
            &image.rgba,
            std::slice::from_raw_parts_mut(ptr.cast(), image.rgba.len()),
            [0; 3],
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
    pub fn new(image: &Image, colorref: u32) -> Result<Self> {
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
        let [r, g, b, _] = colorref.to_le_bytes();
        let row_bytes = (right - left) * 4;
        let mut pixels = vec![0; (bottom - top) * row_bytes];
        for (src, dst) in image.rgba[top * stride..bottom * stride]
            .chunks_exact(stride)
            .zip(pixels.chunks_exact_mut(row_bytes))
        {
            convert(&src[left * 4..right * 4], dst, [b, g, r]);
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
        let empty = Frame::new(&image, 0x00806040).unwrap();
        assert_eq!((empty.width, empty.height), (1, 1));
        assert_eq!(empty.pixels, [128, 96, 64, 0]);
        for (x, y) in [(7, 2), (11, 31)] {
            image.rgba[(y * 40 + x) * 4 + 3] = 1;
        }
        let portrait = Frame::new(&image, 0).unwrap();
        assert_eq!((portrait.width, portrait.height), (5, 30));
        assert_eq!(portrait.pixels[3], 1);
        assert_eq!(portrait.pixels.last(), Some(&1));
        assert_eq!(portrait.display_size(128, 320), (52, 310));
        assert_eq!(portrait.display_size(320, 128), (21, 124));
        assert_eq!(portrait.display_size(0, 0), (0, 0));
    }

    #[test]
    fn dib_rows_are_top_down_and_alpha_is_premultiplied() {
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
            assert_eq!(pixels, [16, 64, 128, 128, 56, 34, 12, 255, 0, 0, 0, 0]);
            let dc = CreateCompatibleDC(None);
            let old = SelectObject(dc, bitmap.into());
            // COLORREF is 0x00bbggrr. Sample the rows with GDI's logical coordinates.
            assert_eq!(GetPixel(dc, 0, 0), COLORREF(0x00104080));
            assert_eq!(GetPixel(dc, 0, 1), COLORREF(0x0038220c));
            SelectObject(dc, old);
            let _ = DeleteDC(dc);
            assert!(DeleteObject(bitmap.into()).as_bool());
        }
    }
}
