use super::*;
use crate::bitmap::{info, Frame};
use crate::worker::{self, Request};
use std::rc::Rc;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Ole::*;
use windows::Win32::UI::{Input::KeyboardAndMouse, WindowsAndMessaging::*};

const TIMER: usize = 1;

#[derive(Default)]
pub(crate) struct Preview {
    source: Source,
    parent: Cell<HWND>,
    rect: Cell<RECT>,
    site: RefCell<Option<IUnknown>>,
    frame: RefCell<Option<IPreviewHandlerFrame>>,
    pane: RefCell<Option<Rc<Pane>>>,
}
impl Interfaces<4> for Preview {
    const TABLES: [(GUID, *const c_void); 4] = [
        (
            IInitializeWithStream::IID,
            &IInitializeWithStream_Vtbl::new::<Object<Self, 4>, 0>() as *const _ as _,
        ),
        (
            IPreviewHandler::IID,
            &IPreviewHandler_Vtbl::new::<Object<Self, 4>, -1>() as *const _ as _,
        ),
        (
            IObjectWithSite::IID,
            &IObjectWithSite_Vtbl::new::<Object<Self, 4>, -2>() as *const _ as _,
        ),
        (
            IOleWindow::IID,
            &IOleWindow_Vtbl::new::<Object<Self, 4>, -3>() as *const _ as _,
        ),
    ];
}

impl Preview {
    fn close(&self) {
        let old = self.pane.take();
        if let Some(pane) = old {
            pane.input.cancelled.store(true, SeqCst);
            pane.cancel();
            let hwnd = pane.hwnd.get();
            if !hwnd.is_invalid() {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
    fn hwnd(&self) -> Result<HWND> {
        self.pane
            .borrow()
            .as_ref()
            .map(|p| p.hwnd.get())
            .filter(|h| !h.is_invalid())
            .ok_or_else(|| E_UNEXPECTED.into())
    }
    fn layout(&self, rect: RECT) -> Result<()> {
        let (w, h) = extent(rect)?;
        self.rect.set(rect);
        let pane = self.pane.borrow().clone();
        if let Some(pane) = pane {
            let hwnd = pane.hwnd.get();
            if !hwnd.is_invalid() {
                unsafe {
                    SetWindowPos(
                        hwnd,
                        None,
                        rect.left,
                        rect.top,
                        w,
                        h,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    )?;
                }
                let size = w.min(h).clamp(1, 2048) as u32;
                if size != pane.size.replace(size) {
                    pane.restart()?;
                }
            }
        }
        Ok(())
    }
}
impl Drop for Preview {
    fn drop(&mut self) {
        self.close();
    }
}
fn extent(r: RECT) -> Result<(i32, i32)> {
    let w = r.right.checked_sub(r.left).filter(|n| *n >= 0);
    let h = r.bottom.checked_sub(r.top).filter(|n| *n >= 0);
    w.zip(h).ok_or_else(|| E_INVALIDARG.into())
}
impl IInitializeWithStream_Impl for Object<Preview, 4> {
    fn Initialize(&self, stream: Ref<IStream>, _: u32) -> Result<()> {
        self.source.init(stream)
    }
}
impl IPreviewHandler_Impl for Object<Preview, 4> {
    fn SetWindow(&self, parent: HWND, rect: *const RECT) -> Result<()> {
        let rect =
            unsafe { rect.as_ref().copied() }.ok_or_else(|| Error::from_hresult(E_POINTER))?;
        extent(rect)?;
        if parent.is_invalid() {
            return Err(E_INVALIDARG.into());
        }
        if self.parent.get() != parent {
            if let Ok(child) = self.hwnd() {
                unsafe {
                    SetParent(child, Some(parent))?;
                }
            }
            self.parent.set(parent);
        }
        self.layout(rect)
    }
    fn SetRect(&self, rect: *const RECT) -> Result<()> {
        self.layout(
            unsafe { rect.as_ref().copied() }.ok_or_else(|| Error::from_hresult(E_POINTER))?,
        )
    }
    fn DoPreview(&self) -> Result<()> {
        let stream = self.source.get()?;
        if self.parent.get().is_invalid() || self.hwnd().is_ok() {
            return Err(E_UNEXPECTED.into());
        }
        let pane = Pane::open(
            worker::Input::new(&stream)?,
            self.parent.get(),
            self.rect.get(),
        )?;
        self.pane.replace(Some(pane));
        Ok(())
    }
    fn Unload(&self) -> Result<()> {
        self.close();
        self.source.stream.take();
        Ok(())
    }
    fn SetFocus(&self) -> Result<()> {
        // SetFocus can return NULL on success when there was no previous focus.
        let hwnd = self.hwnd()?;
        unsafe {
            let _ = KeyboardAndMouse::SetFocus(Some(hwnd));
            if KeyboardAndMouse::GetFocus() == hwnd {
                Ok(())
            } else {
                Err(E_FAIL.into())
            }
        }
    }
    fn QueryFocus(&self) -> Result<HWND> {
        Ok(unsafe { KeyboardAndMouse::GetFocus() })
    }
    fn TranslateAccelerator(&self, msg: *const MSG) -> Result<()> {
        if msg.is_null() {
            return Err(E_POINTER.into());
        }
        let frame = self.frame.borrow().clone();
        let hr = match frame {
            Some(frame) => unsafe { (frame.vtable().TranslateAccelerator)(frame.as_raw(), msg) },
            None => S_FALSE,
        };
        // Result::ok would collapse S_FALSE (unhandled keystroke) into S_OK.
        if hr == S_OK {
            Ok(())
        } else {
            Err(Error::from_hresult(hr))
        }
    }
}
impl IObjectWithSite_Impl for Object<Preview, 4> {
    fn SetSite(&self, site: Ref<IUnknown>) -> Result<()> {
        let frame = site.as_ref().and_then(|s| s.cast().ok());
        self.frame.replace(frame);
        self.site.replace(site.as_ref().cloned());
        Ok(())
    }
    fn GetSite(&self, iid: *const GUID, out: *mut *mut c_void) -> Result<()> {
        if out.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *out = null_mut();
        }
        if iid.is_null() {
            return Err(E_POINTER.into());
        }
        let site = self
            .site
            .borrow()
            .clone()
            .ok_or_else(|| Error::from_hresult(E_FAIL))?;
        unsafe { site.query(iid, out).ok() }
    }
}
impl IOleWindow_Impl for Object<Preview, 4> {
    fn GetWindow(&self) -> Result<HWND> {
        self.hwnd()
    }
    fn ContextSensitiveHelp(&self, _: BOOL) -> Result<()> {
        Err(E_NOTIMPL.into())
    }
}

// Each request Arc is a distinct selection/size generation. A worker can only
// write to its own mailbox, even if the OS subsequently recycles the child HWND.
struct Pane {
    hwnd: Cell<HWND>,
    input: Arc<worker::Input>,
    size: Cell<u32>,
    generation: RefCell<Arc<Request>>,
    submitted: Cell<bool>,
    image: RefCell<Option<Rc<Frame>>>,
    failed: Cell<bool>,
    _lease: Lease,
}
impl Pane {
    fn open(input: Arc<worker::Input>, parent: HWND, rect: RECT) -> Result<Rc<Self>> {
        let (w, h) = extent(rect)?;
        unsafe {
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                w!("Litematic Preview"),
                WS_CHILD | WS_CLIPSIBLINGS,
                rect.left,
                rect.top,
                w,
                h,
                Some(parent),
                None,
                None,
                None,
            )?;
            let pane = Rc::new(Self {
                hwnd: Cell::new(hwnd),
                input,
                size: Cell::new(w.min(h).clamp(1, 2048) as u32),
                generation: RefCell::default(),
                submitted: Cell::new(false),
                image: RefCell::default(),
                failed: Cell::new(false),
                _lease: Lease::default(),
            });
            let raw = Rc::into_raw(pane.clone());
            if !SetWindowSubclass(hwnd, Some(proc), 1, raw as usize).as_bool() {
                drop(Rc::from_raw(raw));
                let _ = DestroyWindow(hwnd);
                return Err(E_FAIL.into());
            }
            if let Err(e) = pane.restart() {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            Ok(pane)
        }
    }
    fn cancel(&self) {
        self.generation.borrow().cancel.store(true, SeqCst);
    }
    fn restart(&self) -> Result<()> {
        self.cancel();
        self.generation.replace(Arc::default());
        self.submitted.set(false);
        self.failed.set(false);
        if unsafe { SetTimer(Some(self.hwnd.get()), TIMER, 20, None) } == 0 {
            return Err(Error::from_hresult(E_FAIL));
        }
        self.tick();
        Ok(())
    }
    fn tick(&self) {
        let hwnd = self.hwnd.get();
        let req = self.generation.borrow().clone();
        if req.cancel.load(SeqCst) {
            return;
        }
        if !self.submitted.get() {
            match worker::submit(req.clone(), self.input.clone(), self.size.get(), unsafe {
                GetSysColor(COLOR_WINDOW)
            }) {
                Ok(submitted) => self.submitted.set(submitted),
                Err(_) => {
                    self.failed.set(true);
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER);
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                    return;
                }
            }
        }
        if let Ok(mut mail) = req.mailbox.try_lock() {
            let quick = mail.quick.is_some();
            let frame = mail.quick.take().or_else(|| mail.detailed.take());
            let done = mail.finished && mail.detailed.is_none();
            drop(mail);
            let changed = frame.is_some();
            if let Some(frame) = frame {
                self.image.replace(Some(Rc::new(frame)));
            }
            unsafe {
                if done {
                    let _ = KillTimer(Some(hwnd), TIMER);
                    self.failed.set(self.image.borrow().is_none());
                }
                if changed {
                    let _ = SetWindowTextW(
                        hwnd,
                        if quick {
                            w!("Quick schematic preview")
                        } else {
                            w!("Detailed schematic preview")
                        },
                    );
                } else if self.failed.get() {
                    let _ = SetWindowTextW(hwnd, w!("Preview unavailable"));
                }
                if changed || done {
                    let _ = InvalidateRect(Some(hwnd), None, false);
                    let _ = UpdateWindow(hwnd);
                }
            }
        };
    }
    unsafe fn draw(&self, hwnd: HWND, dc: HDC) {
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_ok() {
            FillRect(dc, &rect, GetSysColorBrush(COLOR_WINDOW));
            let image = self.image.borrow().clone();
            if let Some(i) = image {
                let scale =
                    (rect.right as f64 / i.width as f64).min(rect.bottom as f64 / i.height as f64);
                let (w, h) = (
                    (i.width as f64 * scale).round() as i32,
                    (i.height as f64 * scale).round() as i32,
                );
                StretchDIBits(
                    dc,
                    (rect.right - w) / 2,
                    (rect.bottom - h) / 2,
                    w,
                    h,
                    0,
                    0,
                    i.width,
                    i.height,
                    Some(i.pixels.as_ptr().cast()),
                    &info(i.width, i.height),
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
            } else {
                let label = if self.failed.get() {
                    "Preview unavailable"
                } else {
                    "Rendering preview…"
                };
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(GetSysColor(COLOR_WINDOWTEXT)));
                DrawTextW(
                    dc,
                    &mut label.encode_utf16().collect::<Vec<_>>(),
                    &mut rect,
                    DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                );
            }
        }
    }
}
unsafe extern "system" fn proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    data: usize,
) -> LRESULT {
    let raw = data as *const Pane;
    // Hold a dispatch reference across any reentrant window messages.
    Rc::increment_strong_count(raw);
    let pane = Rc::from_raw(raw);
    match msg {
        WM_NCDESTROY => {
            pane.input.cancelled.store(true, SeqCst);
            pane.cancel();
            pane.hwnd.set(HWND::default());
            let _ = RemoveWindowSubclass(hwnd, Some(proc), id);
            drop(Rc::from_raw(raw)); // reference transferred by SetWindowSubclass
            DefSubclassProc(hwnd, msg, w, l)
        }
        WM_TIMER if w.0 == TIMER => {
            pane.tick();
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PRINTCLIENT => {
            pane.draw(hwnd, HDC(w.0 as _));
            LRESULT(0)
        }
        WM_PAINT => {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut paint);
            pane.draw(hwnd, dc);
            let _ = EndPaint(hwnd, &paint);
            LRESULT(0)
        }
        _ => DefSubclassProc(hwnd, msg, w, l),
    }
}
