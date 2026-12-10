//! Explorer in-process server. COM owns all UI objects on their creating STA.
#![cfg(windows)]
#![allow(non_snake_case)] // Native COM method names.

mod bitmap;
mod com;
use com::{Interfaces, Object};
mod preview;
mod worker;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex};

use litematic_engine::{Engine, Quality};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::HBITMAP;
use windows::Win32::System::Com::*;
use windows::Win32::UI::Shell::PropertiesSystem::*;
use windows::Win32::UI::Shell::*;

pub const CLSID_THUMBNAIL: GUID = GUID::from_u128(0x42f71b69_0d5e_48de_95a4_35eaf6068401);
pub const CLSID_PREVIEW: GUID = GUID::from_u128(0x42f71b69_0d5e_48de_95a4_35eaf6068402);

static LIVE: AtomicUsize = AtomicUsize::new(0);
static LOCKS: AtomicUsize = AtomicUsize::new(0);
static ENGINE: Mutex<Option<Arc<Engine>>> = Mutex::new(None);

fn engine() -> Arc<Engine> {
    ENGINE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(|| Arc::new(Engine::default()))
        .clone()
}
#[derive(Debug)]
struct Lease {
    _private: (),
}
impl Default for Lease {
    fn default() -> Self {
        LIVE.fetch_add(1, SeqCst);
        Self { _private: () }
    }
}
impl Drop for Lease {
    fn drop(&mut self) {
        LIVE.fetch_sub(1, SeqCst);
    }
}

#[no_mangle]
pub extern "system" fn DllCanUnloadNow() -> HRESULT {
    let mut cache = ENGINE.lock().unwrap_or_else(|e| e.into_inner());
    if LIVE.load(SeqCst) == 0 && LOCKS.load(SeqCst) == 0 {
        // Drop the GPU device and cached data while this module is still loaded.
        *cache = None;
        S_OK
    } else {
        S_FALSE
    }
}

/// # Safety
/// The caller must supply readable GUID pointers and writable COM output storage.
#[no_mangle]
pub unsafe extern "system" fn DllGetClassObject(
    clsid: *const GUID,
    iid: *const GUID,
    out: *mut *mut c_void,
) -> HRESULT {
    if out.is_null() {
        return E_POINTER;
    }
    *out = null_mut();
    if iid.is_null() || clsid.is_null() {
        return E_POINTER;
    }
    if *clsid != CLSID_THUMBNAIL && *clsid != CLSID_PREVIEW {
        return CLASS_E_CLASSNOTAVAILABLE;
    }
    let factory = Object::create(Factory {
        thumb: *clsid == CLSID_THUMBNAIL,
    });
    factory.query(iid, out)
}

struct Factory {
    thumb: bool,
}
impl Interfaces<1> for Factory {
    const TABLES: [(GUID, *const c_void); 1] = [(
        IClassFactory::IID,
        &IClassFactory_Vtbl::new::<Object<Self, 1>, 0>() as *const _ as _,
    )];
}
impl IClassFactory_Impl for Object<Factory, 1> {
    fn CreateInstance(
        &self,
        outer: Ref<IUnknown>,
        iid: *const GUID,
        out: *mut *mut c_void,
    ) -> Result<()> {
        unsafe {
            if out.is_null() {
                return Err(E_POINTER.into());
            }
            *out = null_mut();
            if iid.is_null() {
                return Err(E_POINTER.into());
            }
            if !outer.is_null() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            let object = if self.thumb {
                Object::create(Thumbnail::default())
            } else {
                Object::create(preview::Preview::default())
            };
            object.query(iid, out).ok()
        }
    }
    fn LockServer(&self, lock: BOOL) -> Result<()> {
        if lock.as_bool() {
            LOCKS.fetch_add(1, SeqCst);
        } else {
            #[allow(deprecated)] // fetch_update also supports older stable toolchains.
            LOCKS
                .fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1))
                .map_err(|_| Error::from_hresult(E_UNEXPECTED))?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Source {
    stream: RefCell<Option<IStream>>,
}
impl Source {
    fn init(&self, stream: Ref<IStream>) -> Result<()> {
        let stream = stream.ok()?;
        if self.stream.borrow().is_some() {
            return Err(ERROR_ALREADY_INITIALIZED.to_hresult().into());
        }
        self.stream.replace(Some(stream.clone()));
        Ok(())
    }
    fn get(&self) -> Result<IStream> {
        self.stream
            .borrow()
            .clone()
            .ok_or_else(|| E_UNEXPECTED.into())
    }
}

fn read_stream(stream: &IStream, cancel: &AtomicBool) -> Result<Arc<[u8]>> {
    const LIMIT: usize = litematic_engine::MAX_INPUT;
    let mut bytes = Vec::new();
    let mut chunk = [0; 32768];
    loop {
        if cancel.load(SeqCst) {
            return Err(E_ABORT.into());
        }
        let mut count = 0;
        let hr = unsafe {
            stream.Read(
                chunk.as_mut_ptr().cast(),
                chunk.len() as u32,
                Some(&mut count),
            )
        };
        hr.ok()?;
        let count = count as usize;
        if count > chunk.len() || count > LIMIT - bytes.len() {
            return Err(E_INVALIDARG.into());
        }
        bytes
            .try_reserve(count)
            .map_err(|_| Error::from_hresult(E_OUTOFMEMORY))?;
        bytes.extend_from_slice(&chunk[..count]);
        if count == 0 || hr == S_FALSE {
            break;
        }
    }
    Ok(bytes.into())
}

#[derive(Default)]
struct Thumbnail {
    source: Source,
    read: std::cell::OnceCell<Result<Arc<[u8]>>>,
}
impl Interfaces<2> for Thumbnail {
    const TABLES: [(GUID, *const c_void); 2] = [
        (
            IInitializeWithStream::IID,
            &IInitializeWithStream_Vtbl::new::<Object<Self, 2>, 0>() as *const _ as _,
        ),
        (
            IThumbnailProvider::IID,
            &IThumbnailProvider_Vtbl::new::<Object<Self, 2>, -1>() as *const _ as _,
        ),
    ];
}
impl IInitializeWithStream_Impl for Object<Thumbnail, 2> {
    fn Initialize(&self, stream: Ref<IStream>, _: u32) -> Result<()> {
        self.source.init(stream)
    }
}
impl IThumbnailProvider_Impl for Object<Thumbnail, 2> {
    fn GetThumbnail(&self, cx: u32, out: *mut HBITMAP, alpha: *mut WTS_ALPHATYPE) -> Result<()> {
        thumbnail_output(out, alpha, || {
            if cx == 0 {
                return Err(E_INVALIDARG.into());
            }
            let stream = self.source.get()?;
            let cancel = AtomicBool::new(false);
            let bytes = self
                .read
                .get_or_init(|| read_stream(&stream, &cancel))
                .as_ref()
                .map_err(|e| Error::from_hresult(e.code()))?;
            // Cap extracted thumbnails at 256px: matches Explorer's largest icon tier
            // and avoids Windows 11 premultiplying RGB to black when downscaling a
            // larger cached tier (768/1280) into thumbcache_256.db.
            let image = engine()
                .render(bytes, cx.min(256), Quality::Fast, &cancel)
                .map_err(|_| Error::from_hresult(E_FAIL))?;
            bitmap::thumbnail(&image)
        })
    }
}

fn thumbnail_output(
    out: *mut HBITMAP,
    alpha: *mut WTS_ALPHATYPE,
    render: impl FnOnce() -> Result<HBITMAP>,
) -> Result<()> {
    if out.is_null() || alpha.is_null() {
        return Err(E_POINTER.into());
    }
    unsafe {
        *out = HBITMAP::default();
        *alpha = WTSAT_UNKNOWN;
    }
    let bitmap = std::panic::catch_unwind(std::panic::AssertUnwindSafe(render))
        .map_err(|_| Error::from_hresult(E_FAIL))??;
    unsafe {
        *out = bitmap;
        *alpha = WTSAT_ARGB;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panicking_renderer_leaves_empty_bitmap_and_error() {
        let mut bitmap = HBITMAP(42usize as _);
        let mut alpha = WTSAT_ARGB;
        let err = thumbnail_output(&mut bitmap, &mut alpha, || panic!("injected")).unwrap_err();
        assert_eq!(err.code(), E_FAIL);
        assert!(bitmap.is_invalid());
        assert_eq!(alpha, WTSAT_UNKNOWN);
    }

    #[implement(IStream, Agile = false)]
    struct ChunkStream(std::rc::Rc<Cell<u8>>, u32);
    impl ISequentialStream_Impl for ChunkStream_Impl {
        fn Read(&self, pv: *mut c_void, cb: u32, count: *mut u32) -> HRESULT {
            if unsafe { windows::Win32::System::Threading::GetCurrentThreadId() } != self.1 {
                return RPC_E_WRONG_THREAD;
            }
            let i = self.0.get();
            if cb == 0 || pv.is_null() || count.is_null() || i > 2 {
                return E_INVALIDARG;
            }
            unsafe {
                *pv.cast::<u8>() = b'a' + i;
                *count = 1;
            }
            self.0.set(i + 1);
            if i == 2 {
                S_FALSE
            } else {
                S_OK
            }
        }
        fn Write(&self, _: *const c_void, _: u32, _: *mut u32) -> HRESULT {
            E_NOTIMPL
        }
    }
    impl IStream_Impl for ChunkStream_Impl {
        fn Seek(&self, _: i64, _: STREAM_SEEK, _: *mut u64) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn SetSize(&self, _: u64) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn Commit(&self, _: &STGC) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn Revert(&self) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn Stat(&self, _: *mut STATSTG, _: &STATFLAG) -> Result<()> {
            Err(E_NOTIMPL.into())
        }
        fn Clone(&self) -> Result<IStream> {
            Err(E_NOTIMPL.into())
        }
    }
    #[test]
    fn nonseekable_stream_with_successful_short_reads_and_partial_eof() {
        let stream: IStream = ChunkStream(Default::default(), unsafe {
            windows::Win32::System::Threading::GetCurrentThreadId()
        })
        .into();
        assert_eq!(
            read_stream(&stream, &AtomicBool::new(false))
                .unwrap()
                .as_ref(),
            b"abc"
        );
    }
    #[test]
    fn initialize_and_do_preview_return_before_stream_io() {
        use std::time::{Duration, Instant};
        use windows::Win32::UI::WindowsAndMessaging::*;
        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let reads = std::rc::Rc::new(Cell::new(0));
            let stream: IStream = ChunkStream(
                reads.clone(),
                windows::Win32::System::Threading::GetCurrentThreadId(),
            )
            .into();
            let host = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Test host"),
                WS_POPUP,
                0,
                0,
                80,
                80,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let rect = RECT {
                left: 0,
                top: 0,
                right: 64,
                bottom: 64,
            };
            let source = Object::create(preview::Preview::default())
                .cast::<IInitializeWithStream>()
                .unwrap();
            source.Initialize(&stream, 0).unwrap();
            let preview = source.cast::<IPreviewHandler>().unwrap();
            preview.SetWindow(host, &rect).unwrap();
            preview.DoPreview().unwrap();
            assert_eq!(reads.get(), 0);
            let deadline = Instant::now() + Duration::from_secs(10);
            while reads.get() != 3 {
                assert!(
                    Instant::now() < deadline,
                    "worker did not read via the owning STA"
                );
                let mut msg = MSG::default();
                if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            preview.Unload().unwrap();
            drop((preview, stream, source));
            DestroyWindow(host).unwrap();
            while LIVE.load(SeqCst) != 0 {
                assert!(Instant::now() < deadline, "worker did not retire");
                let mut msg = MSG::default();
                if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            CoUninitialize();
        }
    }

    #[test]
    fn static_messages_do_not_trigger_direct_static_repaints() {
        use std::sync::atomic::AtomicUsize;
        use windows::Win32::System::Ole::IOleWindow;
        use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
        use windows::Win32::UI::WindowsAndMessaging::*;

        unsafe extern "system" fn count_ctlcolor(
            hwnd: HWND,
            msg: u32,
            w: WPARAM,
            l: LPARAM,
            id: usize,
            data: usize,
        ) -> LRESULT {
            if msg == WM_CTLCOLORSTATIC {
                (*(data as *const AtomicUsize)).fetch_add(1, SeqCst);
            } else if msg == WM_NCDESTROY {
                let _ = RemoveWindowSubclass(hwnd, Some(count_ctlcolor), id);
            }
            DefSubclassProc(hwnd, msg, w, l)
        }

        unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok().unwrap();
            let ctlcolor_hits = AtomicUsize::new(0);
            let host = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Test host"),
                WS_POPUP | WS_VISIBLE,
                0,
                0,
                240,
                120,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            assert!(SetWindowSubclass(
                host,
                Some(count_ctlcolor),
                7,
                (&raw const ctlcolor_hits) as usize,
            )
            .as_bool());

            let stream: IStream = ChunkStream(
                Default::default(),
                windows::Win32::System::Threading::GetCurrentThreadId(),
            )
            .into();
            let rect = RECT {
                left: 0,
                top: 0,
                right: 240,
                bottom: 120,
            };
            let source = Object::create(preview::Preview::default())
                .cast::<IInitializeWithStream>()
                .unwrap();
            source.Initialize(&stream, 0).unwrap();
            let preview = source.cast::<IPreviewHandler>().unwrap();
            preview.SetWindow(host, &rect).unwrap();
            preview.DoPreview().unwrap();
            let child = preview.cast::<IOleWindow>().unwrap().GetWindow().unwrap();

            ctlcolor_hits.store(0, SeqCst);
            SetWindowTextW(child, w!("Interactive schematic preview")).unwrap();
            let _ = EnableWindow(child, false);
            let _ = EnableWindow(child, true);
            SendMessageW(
                child,
                WM_UPDATEUISTATE,
                Some(WPARAM(
                    ((UISF_HIDEFOCUS | UISF_HIDEACCEL) << 16) as usize | UIS_SET as usize,
                )),
                None,
            );
            assert_eq!(
                ctlcolor_hits.load(SeqCst),
                0,
                "underlying STATIC WndProc must never direct-paint over the preview pane"
            );

            let mut buf = [0u16; 64];
            let len = GetWindowTextW(child, &mut buf) as usize;
            assert_eq!(
                String::from_utf16_lossy(&buf[..len]),
                "Interactive schematic preview"
            );

            preview.Unload().unwrap();
            drop((preview, stream, source));
            DestroyWindow(host).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while LIVE.load(SeqCst) != 0 {
                assert!(std::time::Instant::now() < deadline);
                let mut msg = MSG::default();
                if PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            CoUninitialize();
        }
    }
}
