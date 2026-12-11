//! Exercise the built DLL through GetProcAddress and COM, without registration.
#[cfg(not(windows))]
fn main() {
    eprintln!("The shell smoke harness requires Windows x64.");
}
#[cfg(windows)]
fn main() -> windows::core::Result<()> {
    unsafe { smoke::run() }
}

#[cfg(windows)]
mod smoke {
    use std::ffi::c_void;
    use std::ptr::null_mut;
    use std::time::{Duration, Instant};
    use windows::core::*;
    use windows::Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::{Com::*, LibraryLoader::*, Ole::*},
        UI::{
            Input::KeyboardAndMouse::{GetCapture, VK_NEXT, VK_R},
            Shell::{PropertiesSystem::*, *},
            WindowsAndMessaging::*,
        },
    };

    type FactoryFn =
        unsafe extern "system" fn(*const GUID, *const GUID, *mut *mut c_void) -> HRESULT;
    type UnloadFn = unsafe extern "system" fn() -> HRESULT;
    const THUMB: GUID = GUID::from_u128(0x42f71b69_0d5e_48de_95a4_35eaf6068401);
    const PREVIEW: GUID = GUID::from_u128(0x42f71b69_0d5e_48de_95a4_35eaf6068402);

    #[implement(IPreviewHandlerFrame, Agile = false)]
    struct HostFrame;
    #[allow(non_snake_case)]
    impl IPreviewHandlerFrame_Impl for HostFrame_Impl {
        fn GetWindowContext(&self) -> Result<PREVIEWHANDLERFRAMEINFO> {
            Err(E_NOTIMPL.into())
        }
        fn TranslateAccelerator(&self, msg: *const MSG) -> Result<()> {
            if unsafe { (*msg).wParam } == WPARAM(9) {
                Ok(())
            } else {
                Err(S_FALSE.into())
            }
        }
    }

    pub unsafe fn run() -> Result<()> {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        assert_eq!(
            args.len(),
            2,
            "usage: shell-smoke <dll path> <fixture path>"
        );
        let path = std::fs::canonicalize(&args[0]).unwrap();
        let data = std::fs::read(&args[1]).unwrap();
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok()?;
        let path = HSTRING::from(path.as_os_str());
        for pass in 0..3 {
            exercise(&path, &data, pass)?;
            println!(
                "Completed DLL load/activate/render/unload cycle {}",
                pass + 1
            );
        }
        CoUninitialize();
        Ok(())
    }
    unsafe fn exercise(path: &HSTRING, data: &[u8], pass: i32) -> Result<()> {
        let module = LoadLibraryW(path)?;
        let factory: FactoryFn =
            std::mem::transmute(GetProcAddress(module, s!("DllGetClassObject")).unwrap());
        let unload: UnloadFn =
            std::mem::transmute(GetProcAddress(module, s!("DllCanUnloadNow")).unwrap());
        assert_eq!(unload(), S_OK);
        let mut raw = null_mut();
        assert_eq!(
            factory(&GUID::zeroed(), &IClassFactory::IID, &mut raw),
            CLASS_E_CLASSNOTAVAILABLE
        );
        assert!(raw.is_null());

        factory(&THUMB, &IClassFactory::IID, &mut raw).ok()?;
        let class = IClassFactory::from_raw(raw);
        assert_eq!(unload(), S_FALSE);
        class.LockServer(true)?;
        drop(class);
        assert_eq!(unload(), S_FALSE);
        factory(&THUMB, &IClassFactory::IID, &mut raw).ok()?;
        let class = IClassFactory::from_raw(raw);
        class.LockServer(false)?;
        let source: IInitializeWithStream = class.CreateInstance(None)?;
        drop(class);
        assert_eq!(unload(), S_FALSE);
        // The server exposes classic COM only. Detached WinRT weak-reference
        // objects could otherwise retain vtables after DllCanUnloadNow succeeds.
        let weak_source = GUID::from_u128(0x00000038_0000_0000_c000_000000000046);
        assert_eq!(source.query(&weak_source, &mut raw), E_NOINTERFACE);
        assert!(raw.is_null());
        let stream = SHCreateMemStream(Some(data)).unwrap();
        source.Initialize(&stream, 0)?;
        assert_eq!(
            source.Initialize(&stream, 0).unwrap_err().code(),
            ERROR_ALREADY_INITIALIZED.to_hresult()
        );
        drop(stream);
        let thumb = source.cast::<IThumbnailProvider>()?;
        assert!(source.cast::<IPreviewHandler>().is_err());
        drop(source);
        let mut bitmap = HBITMAP::default();
        let mut alpha = WTSAT_UNKNOWN;
        let side = 127 + pass;
        thumb.GetThumbnail(side as u32, &mut bitmap, &mut alpha)?;
        assert_eq!(alpha, WTSAT_ARGB);
        let mut section = DIBSECTION::default();
        let len = size_of::<DIBSECTION>() as i32;
        assert_eq!(
            GetObjectW(
                bitmap.into(),
                len,
                Some((&mut section as *mut DIBSECTION).cast())
            ),
            len
        );
        let bits = section.dsBm;
        assert_eq!(bits.bmBitsPixel, 32);
        assert!((1..=side).contains(&bits.bmWidth) && (1..=side).contains(&bits.bmHeight));
        assert_eq!(bits.bmWidth.max(bits.bmHeight), side);
        assert!(!bits.bmBits.is_null());
        let rgba = std::slice::from_raw_parts(
            bits.bmBits as *const u8,
            (bits.bmWidthBytes * bits.bmHeight) as usize,
        );
        assert!(rgba
            .as_chunks::<4>()
            .0
            .iter()
            .any(|x| x[3] > 0 && x[..3].iter().any(|c| *c > 0)));
        // Straight (non-premultiplied) BGRA: fully transparent pixels stay white so a
        // thumbcache tier that drops alpha shows white rather than a black square.
        assert!(rgba
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|x| x[3] == 0)
            .all(|x| *x == [255, 255, 255, 0]));
        assert!(rgba.as_chunks::<4>().0.iter().any(|x| x[3] == 0));
        assert!(DeleteObject(bitmap.into()).as_bool());
        drop(thumb);
        println!("Thumbnail DIB, refcounts and class factories passed");

        factory(&PREVIEW, &IClassFactory::IID, &mut raw).ok()?;
        let class = IClassFactory::from_raw(raw);
        let source: IInitializeWithStream = class.CreateInstance(None)?;
        drop(class);
        let preview = source.cast::<IPreviewHandler>()?;
        let ole = source.cast::<IOleWindow>()?;
        let site = source.cast::<IObjectWithSite>()?;
        let frame: IPreviewHandlerFrame = HostFrame.into();
        site.SetSite(&frame)?;
        assert_eq!(site.GetSite::<IPreviewHandlerFrame>()?, frame);
        let accelerator = preview.vtable().TranslateAccelerator;
        let mut msg = MSG {
            message: WM_KEYDOWN,
            wParam: WPARAM(9),
            ..Default::default()
        };
        assert_eq!(accelerator(preview.as_raw(), &msg), S_OK);
        msg.wParam = WPARAM(32);
        assert_eq!(accelerator(preview.as_raw(), &msg), S_FALSE);
        site.SetSite(None)?;
        msg.wParam = WPARAM(9);
        assert_eq!(accelerator(preview.as_raw(), &msg), S_FALSE);
        let host = CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            w!("STATIC"),
            w!("Smoke host"),
            WS_POPUP,
            0,
            0,
            500,
            500,
            None,
            None,
            None,
            None,
        )?;
        let mut rect = RECT {
            left: 8,
            top: 14,
            right: 424 + pass,
            bottom: 430,
        };
        preview.SetWindow(host, &rect)?;
        for _ in 0..4 {
            init(&source, data)?;
            preview.DoPreview()?;
            let child = ole.GetWindow()?;
            preview.Unload()?;
            assert!(!IsWindow(Some(child)).as_bool());
        }
        // Change the source after cancelling in-flight jobs. This selection
        // cannot produce an image, so any Fast or Detailed paint is stale.
        init(&source, b"invalid")?;
        preview.DoPreview()?;
        let invalid_child = ole.GetWindow()?;
        let timeout = Instant::now() + Duration::from_secs(30);
        loop {
            pump_one();
            match title(invalid_child).as_str() {
                "Preview unavailable" => break,
                "Litematic Preview" => {}
                other => panic!("previous selection painted into invalid preview: {other}"),
            }
            assert!(Instant::now() < timeout, "malformed input remained pending");
            std::thread::sleep(Duration::from_millis(2));
        }
        preview.Unload()?;
        init(&source, data)?;
        preview.DoPreview()?;
        rect.right -= 28;
        preview.SetRect(&rect)?;
        let child = ole.GetWindow()?;
        let mut actual = RECT::default();
        GetClientRect(child, &mut actual)?;
        assert_eq!(actual.right, rect.right - rect.left);
        assert_eq!(actual.bottom, rect.bottom - rect.top);
        let deadline = Instant::now() + Duration::from_secs(90);
        let mut quick = None;
        let initial = loop {
            // Handle a single timer dispatch before sampling so a cached detail
            // finishing immediately after Fast still exposes both painted states.
            pump_one();
            match title(child).as_str() {
                "Quick schematic preview" if quick.is_none() => {
                    quick = Some(painted(child, actual)?)
                }
                "Interactive schematic preview" => {
                    let detailed = painted(child, actual)?;
                    assert!(
                        quick.as_deref().expect("missing quick repaint") != detailed.as_slice(),
                        "detail and quick paints are identical"
                    );
                    break detailed;
                }
                "Preview unavailable" => panic!("preview render failed"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "no detailed repaint within 90s");
            std::thread::sleep(Duration::from_millis(2));
        };
        // Exercise mouse capture, camera input routing and the actual GDI output.
        let pos =
            |x: i16, y: i16| LPARAM(((u32::from(y as u16) << 16) | u32::from(x as u16)) as isize);
        let drag = |down, up, x, y| {
            SendMessageW(child, down, None, Some(pos(80, 80)));
            assert_eq!(GetCapture(), child);
            SendMessageW(child, WM_MOUSEMOVE, None, Some(pos(x, y)));
            SendMessageW(child, up, None, Some(pos(x, y)));
            assert_ne!(GetCapture(), child);
        };
        drag(WM_LBUTTONDOWN, WM_LBUTTONUP, 213, 97);
        wait_paint(child, actual, |p| p != initial)?;
        preview.SetFocus()?;
        msg.hwnd = child;
        msg.wParam = WPARAM(VK_R.0.into());
        assert_eq!(accelerator(preview.as_raw(), &msg), S_OK);
        wait_paint(child, actual, |p| p == initial)?;
        SendMessageW(child, WM_MOUSEWHEEL, Some(WPARAM(120 << 16)), None);
        wait_paint(child, actual, |p| p != initial)?;
        SendMessageW(child, WM_KEYDOWN, Some(msg.wParam), None);
        wait_paint(child, actual, |p| p == initial)?;
        drag(WM_RBUTTONDOWN, WM_RBUTTONUP, 110, 62);
        wait_paint(child, actual, |p| p != initial)?;
        SendMessageW(child, WM_LBUTTONDBLCLK, None, None);
        wait_paint(child, actual, |p| p == initial)?;
        // Slice with the right-edge slider: grab it mid-track and pull it to
        // the bottom, then double-click it to show every layer again.
        let (w, h) = (actual.right as i16, actual.bottom as i16);
        SendMessageW(child, WM_LBUTTONDOWN, None, Some(pos(w - 20, h / 2)));
        assert_eq!(GetCapture(), child);
        SendMessageW(child, WM_MOUSEMOVE, None, Some(pos(w - 20, h - 40)));
        wait_paint(child, actual, |p| p != initial)?;
        SendMessageW(child, WM_LBUTTONUP, None, Some(pos(w - 20, h - 40)));
        assert_ne!(GetCapture(), child);
        let top = settled(child, actual)?;
        assert!(top != initial, "the top slider did not slice the build");
        SendMessageW(child, WM_LBUTTONDBLCLK, None, Some(pos(w - 20, h / 2)));
        wait_paint(child, actual, |p| p == initial)?;
        // Pressing the thumb off-centre leaves the slice as it was.
        SendMessageW(child, WM_LBUTTONDOWN, None, Some(pos(w - 21, 21 + 6)));
        SendMessageW(child, WM_LBUTTONUP, None, Some(pos(w - 21, 21 + 6)));
        SendMessageW(child, 0x02A3 /* WM_MOUSELEAVE */, None, None);
        assert!(
            settled(child, actual)? == initial,
            "grabbing the thumb moved it"
        );
        // Slice with the bottom-edge slider by clicking its track, then reset.
        SendMessageW(child, WM_LBUTTONDOWN, None, Some(pos(w / 3, h - 20)));
        SendMessageW(child, WM_LBUTTONUP, None, Some(pos(w / 3, h - 20)));
        let side = settled(child, actual)?;
        assert!(
            side != initial && side != top,
            "the side slider did not slice the build"
        );
        SendMessageW(child, WM_KEYDOWN, Some(WPARAM(VK_R.0.into())), None);
        wait_paint(child, actual, |p| p == initial)?;
        // Page Down removes the top layer.
        SendMessageW(child, WM_KEYDOWN, Some(WPARAM(VK_NEXT.0.into())), None);
        wait_paint(child, actual, |p| p != initial)?;
        SendMessageW(child, WM_KEYDOWN, Some(WPARAM(VK_R.0.into())), None);
        wait_paint(child, actual, |p| p == initial)?;
        // Tear down with another camera repaint in flight.
        SendMessageW(child, WM_MOUSEWHEEL, Some(WPARAM(120 << 16)), None);
        DestroyWindow(host)?; // Simulate the host tearing down its subtree first.
        assert!(ole.GetWindow().is_err());
        preview.Unload()?;
        drop((source, preview, ole, site));
        while unload() != S_OK {
            assert!(Instant::now() < deadline, "DLL still busy");
            std::thread::sleep(Duration::from_millis(10));
        }
        FreeLibrary(module)?;
        let unloaded_by = Instant::now() + Duration::from_secs(2);
        while GetModuleHandleW(path).is_ok() {
            assert!(
                Instant::now() < unloaded_by,
                "DLL remained mapped after last loader reference"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        // Give asynchronous backend teardown a chance to fault while this
        // surrogate-like host is still alive and the DLL has been unloaded.
        std::thread::sleep(Duration::from_millis(200));
        println!(
            "Orbit, pan, zoom, slice, reset, resize, progressive paints and DLL unload passed"
        );
        Ok(())
    }
    unsafe fn pump_one() {
        let mut msg = MSG::default();
        if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    unsafe fn wait_paint(hwnd: HWND, rect: RECT, condition: impl Fn(&[u8]) -> bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            pump_one();
            if condition(&painted(hwnd, rect)?) {
                return Ok(());
            }
            assert!(
                Instant::now() < deadline,
                "camera input did not produce the expected paint"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    /// The paint once the detailed frame for the latest input has arrived.
    unsafe fn settled(hwnd: HWND, rect: RECT) -> Result<Vec<u8>> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut last = painted(hwnd, rect)?;
        let mut since = Instant::now();
        while since.elapsed() < Duration::from_millis(400) {
            assert!(Instant::now() < deadline, "the preview did not settle");
            pump_one();
            std::thread::sleep(Duration::from_millis(5));
            let next = painted(hwnd, rect)?;
            if next != last {
                (last, since) = (next, Instant::now());
            }
        }
        Ok(last)
    }
    unsafe fn title(hwnd: HWND) -> String {
        let mut buf = [0; 64];
        let n = GetWindowTextW(hwnd, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
    unsafe fn init(source: &IInitializeWithStream, data: &[u8]) -> Result<()> {
        let stream = SHCreateMemStream(Some(data)).unwrap();
        source.Initialize(&stream, 0)
    }
    unsafe fn painted(hwnd: HWND, rect: RECT) -> Result<Vec<u8>> {
        let dc = CreateCompatibleDC(None);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: rect.right,
                biHeight: -rect.bottom,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = null_mut();
        let bmp = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0)?;
        let old = SelectObject(dc, bmp.into());
        SendMessageW(
            hwnd,
            WM_PRINTCLIENT,
            Some(WPARAM(dc.0 as usize)),
            Some(LPARAM(PRF_CLIENT as isize)),
        );
        let _ = GdiFlush();
        let frame = std::slice::from_raw_parts(
            pixels as *const u8,
            (rect.right * rect.bottom * 4) as usize,
        )
        .to_owned();
        assert!(
            frame
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|x| x[..3] != frame[..3])
                .count()
                > 512,
            "empty paint"
        );
        SelectObject(dc, old);
        assert!(DeleteObject(bmp.into()).as_bool());
        assert!(DeleteDC(dc).as_bool());
        Ok(frame)
    }
}
