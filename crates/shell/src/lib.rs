//! Explorer in-process server. COM owns all UI objects on their creating STA.
#![cfg(windows)]
#![allow(non_snake_case)] // Native COM method names.

mod bitmap;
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
    let factory: IClassFactory = Factory {
        thumb: *clsid == CLSID_THUMBNAIL,
        _lease: Lease::default(),
    }
    .into();
    factory.query(iid, out)
}

#[implement(IClassFactory, Agile = false)]
struct Factory {
    thumb: bool,
    _lease: Lease,
}
impl IClassFactory_Impl for Factory_Impl {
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
            let object: IInitializeWithStream = if self.thumb {
                Thumbnail::default().into()
            } else {
                preview::Preview::default().into()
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
    bytes: RefCell<Option<Arc<[u8]>>>,
    reading: Cell<bool>,
}
impl Source {
    fn init(&self, stream: Ref<IStream>) -> Result<()> {
        let stream = stream.ok()?;
        if self.bytes.borrow().is_some() || self.reading.replace(true) {
            return Err(ERROR_ALREADY_INITIALIZED.to_hresult().into());
        }
        let result = read_stream(stream);
        self.reading.set(false);
        self.bytes.replace(Some(result?));
        Ok(())
    }
    fn bytes(&self) -> Result<Arc<[u8]>> {
        self.bytes
            .borrow()
            .clone()
            .ok_or_else(|| E_UNEXPECTED.into())
    }
}

fn read_stream(stream: &IStream) -> Result<Arc<[u8]>> {
    const LIMIT: usize = litematic_engine::MAX_INPUT;
    let mut bytes = Vec::new();
    let mut chunk = [0; 32768];
    loop {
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

#[implement(IInitializeWithStream, IThumbnailProvider, Agile = false)]
#[derive(Default)]
struct Thumbnail {
    source: Source,
    _lease: Lease,
}

impl IInitializeWithStream_Impl for Thumbnail_Impl {
    fn Initialize(&self, stream: Ref<IStream>, _: u32) -> Result<()> {
        self.source.init(stream)
    }
}
impl IThumbnailProvider_Impl for Thumbnail_Impl {
    fn GetThumbnail(&self, cx: u32, out: *mut HBITMAP, alpha: *mut WTS_ALPHATYPE) -> Result<()> {
        if out.is_null() || alpha.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = HBITMAP::default();
            *alpha = WTSAT_UNKNOWN;
        }
        if cx == 0 {
            return Err(E_INVALIDARG.into());
        }
        let bytes = self.source.bytes()?;
        let image = engine()
            .render(&bytes, cx.min(2048), Quality::Fast, &AtomicBool::new(false))
            .map_err(|_| Error::from_hresult(E_FAIL))?;
        let bitmap = bitmap::thumbnail(&image)?;
        unsafe {
            *out = bitmap;
            *alpha = WTSAT_ARGB;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[implement(IStream, Agile = false)]
    struct ChunkStream(Cell<u8>);
    impl ISequentialStream_Impl for ChunkStream_Impl {
        fn Read(&self, pv: *mut c_void, cb: u32, count: *mut u32) -> HRESULT {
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
        let stream: IStream = ChunkStream(Cell::new(0)).into();
        assert_eq!(read_stream(&stream).unwrap().as_ref(), b"abc");
    }
}
