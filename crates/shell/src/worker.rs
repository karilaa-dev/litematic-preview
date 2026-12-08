use super::*;
use crate::bitmap::Frame;
use windows::Win32::System::{LibraryLoader::*, Threading::*};

const MAX_JOBS: usize = 2;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
pub(crate) struct Mailbox {
    pub quick: Option<Frame>,
    pub detailed: Option<Frame>,
    pub finished: bool,
}
#[derive(Default)]
pub(crate) struct Request {
    pub cancel: AtomicBool,
    pub mailbox: Mutex<Mailbox>,
}

struct Work {
    request: Arc<Request>,
    bytes: Arc<[u8]>,
    size: u32,
    background: u32,
    module: HMODULE,
    _lease: Lease,
}

impl Drop for Work {
    fn drop(&mut self) {
        self.request
            .mailbox
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .finished = true;
        ACTIVE.fetch_sub(1, SeqCst);
    }
}

// Owners retry on a window timer when both slots are busy. Queued stale work
// never accumulates during rapid navigation. No HWND or COM interface crosses
// the apartment boundary.
pub(crate) fn submit(
    request: Arc<Request>,
    bytes: Arc<[u8]>,
    size: u32,
    background: u32,
) -> Result<bool> {
    #[allow(deprecated)] // fetch_update also supports older stable toolchains.
    if ACTIVE
        .fetch_update(SeqCst, SeqCst, |n| (n < MAX_JOBS).then_some(n + 1))
        .is_err()
    {
        return Ok(false);
    }
    let mut module = HMODULE::default();
    unsafe {
        if let Err(e) = GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
            PCWSTR(callback as *const () as _),
            &mut module,
        ) {
            ACTIVE.fetch_sub(1, SeqCst);
            return Err(e);
        }
        let ctx = Box::into_raw(Box::new(Work {
            request,
            bytes,
            size,
            background,
            module,
            _lease: Lease::default(),
        }));
        if let Err(e) = TrySubmitThreadpoolCallback(Some(callback), Some(ctx.cast()), None) {
            drop(Box::from_raw(ctx));
            FreeLibrary(module)?;
            return Err(e);
        }
    }
    Ok(true)
}

unsafe extern "system" fn callback(instance: PTP_CALLBACK_INSTANCE, data: *mut c_void) {
    let job = Box::from_raw(data.cast::<Work>());
    // The last COM object can disappear during this callback. Windows releases
    // this loader reference after the callback epilogue returns to the OS.
    FreeLibraryWhenCallbackReturns(instance, job.module);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&job)));
}

fn run(job: &Work) {
    let req = &job.request;
    if req.cancel.load(SeqCst) {
        return;
    }
    let engine = engine();
    if let Ok(image) = engine.quick(&job.bytes, job.size.min(256), &req.cancel) {
        if !req.cancel.load(SeqCst) {
            req.mailbox.lock().unwrap_or_else(|e| e.into_inner()).quick =
                Frame::new(&image, job.background).ok();
        }
    }
    if req.cancel.load(SeqCst) {
        return;
    }
    if let Ok(image) = engine.render(&job.bytes, job.size, Quality::Detailed, &req.cancel) {
        if !req.cancel.load(SeqCst) {
            let frame = Frame::new(&image, job.background).ok();
            req.mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .detailed = frame;
        }
    }
}
