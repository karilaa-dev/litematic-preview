use super::*;
use crate::bitmap::Frame;
use litematic_engine::{Camera, PreviewScene, SceneStats, Slice};
use std::sync::OnceLock;
use windows::Win32::System::{LibraryLoader::*, Threading::*};

const MAX_JOBS: usize = 2;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

#[derive(Default)]
pub(crate) struct Mailbox {
    pub quick: Option<Frame>,
    pub detailed: Option<Frame>,
    pub finished: bool,
}
#[derive(Clone, Copy, PartialEq)]
pub(crate) struct View {
    pub camera: Camera,
    pub size: [u32; 2],
    pub quality: Quality,
    pub slice: Slice,
}

// One scene and mailbox per selection. Only one callback for this request is
// in flight. A cancelled worker cannot address a replacement pane or HWND.
pub(crate) struct Request {
    stream: AgileReference<IStream>,
    scene: OnceLock<PreviewScene>,
    pub cancel: AtomicBool,
    pub mailbox: Mutex<Mailbox>,
}

impl Request {
    pub fn scene_ready(&self) -> bool {
        self.scene.get().is_some()
    }
    pub fn stats(&self) -> Option<SceneStats> {
        self.scene.get().map(PreviewScene::stats)
    }
    pub fn bounds(&self) -> Option<([i32; 3], [i32; 3])> {
        self.scene.get().and_then(PreviewScene::bounds)
    }
    pub fn new(stream: &IStream) -> Result<Arc<Self>> {
        Ok(Arc::new(Self {
            stream: AgileReference::new(stream)?,
            scene: OnceLock::new(),
            cancel: AtomicBool::new(false),
            mailbox: Mutex::default(),
        }))
    }
}

struct Work {
    request: Arc<Request>,
    view: View,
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
pub(crate) fn submit(request: Arc<Request>, view: View) -> Result<bool> {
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
            view,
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
    let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
    if hr.is_ok() || hr == RPC_E_CHANGED_MODE {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&job)));
    }
    drop(job); // release our agile reference while COM is initialized
    if hr.is_ok() {
        CoUninitialize();
    }
}

fn run(job: &Work) {
    let req = &job.request;
    if req.cancel.load(SeqCst) {
        return;
    }
    if req.scene.get().is_none() {
        let engine = engine();
        let Ok(bytes) = req
            .stream
            .resolve()
            .and_then(|s| read_stream(&s, &req.cancel))
        else {
            return;
        };
        let [w, h] = job.view.size;
        if let Ok(image) = engine.quick(&bytes, w.max(h).clamp(256, 512), &req.cancel) {
            if !req.cancel.load(SeqCst) {
                let frame = Frame::new(&image).ok();
                req.mailbox.lock().unwrap_or_else(|e| e.into_inner()).quick = frame;
            }
        }
        let Ok(scene) = engine.prepare_preview(&bytes, &req.cancel) else {
            return;
        };
        let _ = req.scene.set(scene);
    }
    let view = job.view;
    if let Ok(image) = req.scene.get().unwrap().frame(
        view.camera,
        view.size,
        view.quality,
        view.slice,
        &req.cancel,
    ) {
        if !req.cancel.load(SeqCst) {
            let frame = Frame::viewport(&image).ok();
            req.mailbox
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .detailed = frame;
        }
    }
}
