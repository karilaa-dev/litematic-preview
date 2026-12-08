use super::*;
use litematic_engine::Image;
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
    for (r, w) in src
        .as_chunks::<4>()
        .0
        .iter()
        .zip(dst.as_chunks_mut::<4>().0)
    {
        let a = r[3] as u32;
        for i in 0..3 {
            w[i] = ((r[2 - i] as u32 * a + background[i] as u32 * (255 - a) + 127) / 255) as u8;
        }
        w[3] = r[3];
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
        let [r, g, b, _] = colorref.to_le_bytes();
        let mut pixels = vec![0; image.rgba.len()];
        convert(&image.rgba, &mut pixels, [b, g, r]);
        Ok(Self {
            width,
            height,
            pixels,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
