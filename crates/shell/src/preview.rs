use super::*;
use crate::bitmap::{backdrop_into, draw_pill, format_stats, info, Frame, LABEL_COLOR};
use crate::worker::{self, Request, View};
use litematic_engine::Camera;
use std::rc::Rc;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::Ole::*;
use windows::Win32::UI::{Controls::*, Input::KeyboardAndMouse, WindowsAndMessaging::*};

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
            pane.request.cancel.store(true, SeqCst);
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
                pane.resize(w, h)?;
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, false);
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
        let pane = Pane::open(Request::new(&stream)?, self.parent.get(), self.rect.get())?;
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
        let message = unsafe { &*msg };
        if message.message == WM_KEYDOWN {
            let pane = self.pane.borrow().clone();
            if let Some(pane) = pane {
                let hwnd = pane.hwnd.get();
                if !hwnd.is_invalid()
                    && unsafe { KeyboardAndMouse::GetFocus() } == hwnd
                    && pane.key(message.wParam)
                {
                    return Ok(());
                }
            }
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

#[derive(Clone, Copy)]
enum Drag {
    Orbit,
    Pan,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Status {
    Loading,
    Quick,
    Interactive,
    Unavailable,
}

impl Status {
    fn title(self) -> PCWSTR {
        match self {
            Self::Loading => w!("Litematic Preview"),
            Self::Quick => w!("Quick schematic preview"),
            Self::Interactive => w!("Interactive schematic preview"),
            Self::Unavailable => w!("Preview unavailable"),
        }
    }
}

/// Monotonic frame sequence (0 for empty/loading/error), client width/height, and optional HUD pill rect.
type CanvasKey = (u64, i32, i32, Option<[i32; 4]>);

struct Pane {
    hwnd: Cell<HWND>,
    request: Arc<Request>,
    tooltip: Cell<HWND>,
    view: Cell<View>,
    submitted: Cell<Option<View>>,
    running: Cell<bool>,
    timer: Cell<bool>,
    drag: Cell<Option<(Drag, u32, i32, i32)>>,
    image: RefCell<Option<Rc<Frame>>>,
    frame_id: Cell<u64>,
    /// Composited client-area pixels, keyed by frame sequence and client size.
    canvas: RefCell<Option<(CanvasKey, Vec<u8>)>>,
    status: Cell<Status>,
    interactive: Cell<bool>,
    failed: Cell<bool>,
    _lease: Lease,
}

// Preserve aspect ratio when a high-DPI pane exceeds the raster target limit.
fn viewport(w: i32, h: i32) -> [u32; 2] {
    let scale = (2048. / f64::from(w.max(h).max(1))).min(1.);
    [w, h].map(|n| (f64::from(n) * scale).round().max(1.) as u32)
}

impl Pane {
    fn open(request: Arc<Request>, parent: HWND, rect: RECT) -> Result<Rc<Self>> {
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
                request,
                tooltip: Cell::default(),
                view: Cell::new(View {
                    camera: Camera::default(),
                    size: viewport(w, h),
                    quality: Quality::Detailed,
                }),
                submitted: Cell::new(None),
                running: Cell::new(false),
                timer: Cell::new(false),
                drag: Cell::new(None),
                image: RefCell::default(),
                frame_id: Cell::new(0),
                canvas: RefCell::default(),
                status: Cell::new(Status::Loading),
                interactive: Cell::new(false),
                failed: Cell::new(false),
                _lease: Lease::default(),
            });
            let raw = Rc::into_raw(pane.clone());
            if !SetWindowSubclass(hwnd, Some(proc), 1, raw as usize).as_bool() {
                drop(Rc::from_raw(raw));
                let _ = DestroyWindow(hwnd);
                return Err(E_FAIL.into());
            }
            if let Err(e) = pane.schedule() {
                let _ = DestroyWindow(hwnd);
                return Err(e);
            }
            pane.tooltip.set(controls_tip(hwnd));
            let _ = ShowWindow(hwnd, SW_SHOWNA);
            Ok(pane)
        }
    }
    fn resize(&self, w: i32, h: i32) -> Result<()> {
        let mut view = self.view.get();
        view.size = viewport(w, h);
        if self.view.replace(view) != view {
            self.schedule()?;
        }
        Ok(())
    }

    fn schedule(&self) -> Result<()> {
        if (self.failed.get() && !self.request.scene_ready()) || self.request.cancel.load(SeqCst) {
            return Ok(());
        }
        self.failed.set(false);
        if !self.timer.get() {
            if unsafe { SetTimer(Some(self.hwnd.get()), TIMER, 16, None) } == 0 {
                return Err(E_FAIL.into());
            }
            self.timer.set(true);
        }
        self.submit_pending()
    }

    fn submit_pending(&self) -> Result<()> {
        let view = self.view.get();
        if !self.running.get()
            && self.submitted.get() != Some(view)
            && worker::submit(self.request.clone(), view)?
        {
            self.submitted.set(Some(view));
            self.running.set(true);
        }
        Ok(())
    }

    fn set_status(&self, hwnd: HWND, status: Status) {
        if self.status.replace(status) != status {
            unsafe {
                let _ = SetWindowTextW(hwnd, status.title());
            }
        }
    }

    fn tick(&self) {
        let hwnd = self.hwnd.get();
        if self.request.cancel.load(SeqCst) {
            return;
        }
        let Ok(mut mail) = self.request.mailbox.try_lock() else {
            return;
        };
        let quick = mail.quick.is_some();
        // Show a quick result for one paint even if scene preparation has finished.
        let done = !quick && std::mem::take(&mut mail.finished);
        let frame = if done {
            mail.detailed.take()
        } else {
            mail.quick.take()
        };
        drop(mail);
        if done {
            self.running.set(false);
            self.failed.set(
                frame.is_none()
                    && (self.submitted.get() == Some(self.view.get())
                        || !self.request.scene_ready()),
            );
            if frame.is_none() {
                // Let a retry submit this same view again.
                self.submitted.set(None);
            }
        }
        if let Some(frame) = frame.filter(|_| {
            quick
                || self
                    .submitted
                    .get()
                    .is_some_and(|v| v.size == self.view.get().size)
        }) {
            self.image.replace(Some(Rc::new(frame)));
            self.frame_id.set(self.frame_id.get() + 1);
            self.interactive.set(!quick);
            self.set_status(
                hwnd,
                if quick {
                    Status::Quick
                } else {
                    Status::Interactive
                },
            );
            unsafe {
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = UpdateWindow(hwnd);
            }
        }
        if self.request.cancel.load(SeqCst) {
            return;
        }
        if !self.failed.get() && self.submit_pending().is_err() {
            self.failed.set(true);
        }
        if self.failed.get()
            || (!self.running.get() && self.submitted.get() == Some(self.view.get()))
        {
            unsafe {
                let _ = KillTimer(Some(hwnd), TIMER);
                self.timer.set(false);
                // A quick image stays useful when the 3D scene cannot be prepared.
                if self.failed.get()
                    && (self.request.scene_ready() || self.image.borrow().is_none())
                {
                    self.set_status(hwnd, Status::Unavailable);
                    let _ = InvalidateRect(Some(hwnd), None, false);
                }
            }
        }
    }

    fn camera(&self, change: impl FnOnce(&mut Camera)) {
        let mut view = self.view.get();
        change(&mut view.camera);
        view.quality = if self.drag.get().is_some() {
            Quality::Fast
        } else {
            Quality::Detailed
        };
        // Any camera input retries a failed view, even when it does not move.
        if self.view.replace(view) != view || self.failed.get() {
            let _ = self.schedule();
        }
    }

    fn key(&self, key: WPARAM) -> bool {
        use KeyboardAndMouse::*;
        if [VK_CONTROL, VK_MENU]
            .iter()
            .any(|k| unsafe { GetKeyState(i32::from(k.0)) } < 0)
        {
            return false;
        }
        match VIRTUAL_KEY(key.0 as u16) {
            VK_LEFT => self.camera(|c| c.orbit(-12., 0.)),
            VK_RIGHT => self.camera(|c| c.orbit(12., 0.)),
            VK_UP => self.camera(|c| c.orbit(0., -12.)),
            VK_DOWN => self.camera(|c| c.orbit(0., 12.)),
            VK_ADD | VK_OEM_PLUS => self.camera(|c| c.zoom(1.)),
            VK_SUBTRACT | VK_OEM_MINUS => self.camera(|c| c.zoom(-1.)),
            VK_R | VK_0 | VK_NUMPAD0 => self.camera(|c| *c = Camera::default()),
            _ => return false,
        }
        true
    }

    fn drag_to(&self, x: i32, y: i32) {
        let Some((mode, release, prev_x, prev_y)) = self.drag.get() else {
            return;
        };
        self.drag.set(Some((mode, release, x, y)));
        let (dx, dy) = ((x - prev_x) as f32, (y - prev_y) as f32);
        match mode {
            Drag::Orbit => self.camera(|c| c.orbit(dx, dy)),
            Drag::Pan => {
                let mut r = RECT::default();
                if unsafe { GetClientRect(self.hwnd.get(), &mut r) }.is_ok() {
                    self.camera(|c| c.pan(dx / r.right.max(1) as f32, dy / r.bottom.max(1) as f32));
                }
            }
        }
    }

    fn end_drag(&self) {
        if self.drag.take().is_some() {
            self.camera(|_| {});
        }
    }

    unsafe fn draw(&self, hwnd: HWND, dc: HDC) {
        let mut rect = RECT::default();
        if GetClientRect(hwnd, &mut rect).is_err() || rect.right <= 0 || rect.bottom <= 0 {
            return;
        }
        let (cw, ch) = (rect.right, rect.bottom);
        let dpi = GetDeviceCaps(Some(dc), LOGPIXELSY).max(96);
        let scale = f64::from(dpi) / 96.0;
        // The status changes only when a frame arrives, so a retry keeps the
        // error label up instead of flashing the frame that preceded it.
        let unavailable = self.status.get() == Status::Unavailable;
        let image = self.image.borrow().clone().filter(|_| !unavailable);
        let badge = image
            .as_ref()
            .and_then(|_| self.request.stats())
            .map(format_stats);
        let ui_font = CreateFontW(
            -(14.0 * scale).round() as i32,
            0,
            0,
            0,
            FW_SEMIBOLD.0 as i32,
            0,
            0,
            0,
            FONT_CHARSET(DEFAULT_CHARSET.0),
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            u32::from(DEFAULT_PITCH.0 | FF_DONTCARE.0),
            w!("Segoe UI"),
        );
        let font_handle = if !ui_font.is_invalid() {
            HGDIOBJ(ui_font.0)
        } else {
            GetStockObject(DEFAULT_GUI_FONT)
        };
        let old_font = SelectObject(dc, font_handle);
        let pill = badge.as_deref().and_then(|text| {
            let wide: Vec<u16> = text.encode_utf16().collect();
            let mut ext = SIZE::default();
            if !GetTextExtentPoint32W(dc, &wide, &mut ext).as_bool() {
                return None;
            }
            let margin = (14.0 * scale).round() as i32;
            let pad_x = (12.0 * scale).round() as i32;
            let pad_y = (7.0 * scale).round() as i32;
            let pw = ext.cx + pad_x * 2;
            let ph = ext.cy + pad_y * 2;
            let px = margin;
            let py = ch - margin - ph;
            if px >= 0 && py >= 0 && px + pw <= cw && py + ph <= ch {
                Some(([px, py, pw, ph], wide))
            } else {
                None
            }
        });
        let pill_rect = pill.as_ref().map(|(r, _)| *r);
        let key = (
            if image.is_some() {
                self.frame_id.get()
            } else {
                0
            },
            cw,
            ch,
            pill_rect,
        );
        let mut canvas = self.canvas.borrow_mut();
        if canvas.as_ref().is_none_or(|(k, _)| *k != key) {
            let placed = image.as_ref().map(|i| {
                let (w, h) = if self.interactive.get() {
                    let scale = (f64::from(cw) / f64::from(i.width))
                        .min(f64::from(ch) / f64::from(i.height));
                    (
                        (f64::from(i.width) * scale).round().max(1.) as i32,
                        (f64::from(i.height) * scale).round().max(1.) as i32,
                    )
                } else {
                    i.display_size(cw, ch)
                };
                let (w, h) = (w.min(cw), h.min(ch));
                (&**i, [(cw - w) / 2, (ch - h) / 2, w, h])
            });
            let mut buf = canvas.take().map_or_else(Vec::new, |(_, b)| b);
            backdrop_into(&mut buf, cw, ch, placed);
            if let Some(pr) = pill_rect {
                draw_pill(&mut buf, cw, ch, pr, (7.0 * scale) as f32);
            }
            *canvas = Some((key, buf));
        }
        let pixels = &canvas.as_ref().unwrap().1;
        StretchDIBits(
            dc,
            0,
            0,
            cw,
            ch,
            0,
            0,
            cw,
            ch,
            Some(pixels.as_ptr().cast()),
            &info(cw, ch),
            DIB_RGB_COLORS,
            SRCCOPY,
        );
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(LABEL_COLOR));
        if let Some(([px, py, pw, ph], mut wide)) = pill {
            let mut pr = RECT {
                left: px,
                top: py,
                right: px + pw,
                bottom: py + ph,
            };
            DrawTextW(
                dc,
                &mut wide,
                &mut pr,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        } else if image.is_none() {
            let label = if unavailable && self.request.scene_ready() {
                "Unable to draw this view. Double-click or press R to reset."
            } else if unavailable {
                "Preview unavailable"
            } else {
                "Rendering preview…"
            };
            DrawTextW(
                dc,
                &mut label.encode_utf16().collect::<Vec<_>>(),
                &mut rect,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            );
        }
        if !old_font.is_invalid() {
            SelectObject(dc, old_font);
        }
        if !ui_font.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(ui_font.0));
        }
    }
}

unsafe fn controls_tip(hwnd: HWND) -> HWND {
    let Ok(tip) = CreateWindowExW(
        WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
        TOOLTIPS_CLASSW,
        None,
        WS_POPUP | WINDOW_STYLE(TTS_ALWAYSTIP),
        0,
        0,
        0,
        0,
        Some(hwnd),
        None,
        None,
        None,
    ) else {
        return HWND::default();
    };
    let info = TTTOOLINFOW {
        cbSize: size_of::<TTTOOLINFOW>() as u32,
        uFlags: TTF_IDISHWND | TTF_SUBCLASS | TTF_TRANSPARENT,
        hwnd,
        uId: hwnd.0 as usize,
        lpszText: PWSTR(
            w!("Drag to orbit. Right-drag to pan. Scroll to zoom. Press R to reset.")
                .as_ptr()
                .cast_mut(),
        ),
        ..Default::default()
    };
    SendMessageW(
        tip,
        TTM_ADDTOOLW,
        None,
        Some(LPARAM(&info as *const _ as isize)),
    );
    tip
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
        WM_DESTROY => DefSubclassProc(hwnd, msg, w, l),
        WM_NCDESTROY => {
            pane.request.cancel.store(true, SeqCst);
            pane.hwnd.set(HWND::default());
            let tip = pane.tooltip.take();
            if !tip.is_invalid() {
                let _ = DestroyWindow(tip);
            }
            let _ = RemoveWindowSubclass(hwnd, Some(proc), id);
            drop(Rc::from_raw(raw)); // reference transferred by SetWindowSubclass
            DefSubclassProc(hwnd, msg, w, l)
        }
        WM_NCHITTEST => LRESULT(HTCLIENT as isize),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN => {
            let tip = pane.tooltip.get();
            if !tip.is_invalid() {
                SendMessageW(tip, TTM_POP, None, None);
            }
            if pane.drag.get().is_none() {
                let _ = KeyboardAndMouse::SetFocus(Some(hwnd));
                KeyboardAndMouse::SetCapture(hwnd);
                let (x, y) = mouse_point(l);
                let (mode, release) = match msg {
                    WM_LBUTTONDOWN => (Drag::Orbit, WM_LBUTTONUP),
                    WM_RBUTTONDOWN => (Drag::Pan, WM_RBUTTONUP),
                    _ => (Drag::Pan, WM_MBUTTONUP),
                };
                pane.drag.set(Some((mode, release, x, y)));
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE if pane.drag.get().is_some() => {
            let (x, y) = mouse_point(l);
            pane.drag_to(x, y);
            LRESULT(0)
        }
        WM_LBUTTONUP | WM_RBUTTONUP | WM_MBUTTONUP
            if pane
                .drag
                .get()
                .is_some_and(|(_, release, _, _)| release == msg) =>
        {
            let (x, y) = mouse_point(l);
            pane.drag_to(x, y);
            pane.end_drag();
            if KeyboardAndMouse::GetCapture() == hwnd {
                let _ = KeyboardAndMouse::ReleaseCapture();
            }
            LRESULT(0)
        }
        WM_CAPTURECHANGED | WM_CANCELMODE => {
            pane.end_drag();
            DefWindowProcW(hwnd, msg, w, l)
        }
        WM_MOUSEWHEEL => {
            let steps = (w.0 >> 16) as i16 as f32 / WHEEL_DELTA as f32;
            pane.camera(|c| c.zoom(steps));
            LRESULT(0)
        }
        WM_LBUTTONDBLCLK => {
            // Take focus so R also works after only hovering and scrolling.
            let _ = KeyboardAndMouse::SetFocus(Some(hwnd));
            pane.camera(|c| *c = Camera::default());
            LRESULT(0)
        }
        WM_KEYDOWN if pane.key(w) => LRESULT(0),
        WM_GETDLGCODE => LRESULT(DLGC_WANTARROWS as isize),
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
        // Bypass the underlying STATIC control's WndProc so messages like
        // WM_SETTEXT, WM_ENABLE, WM_SETFONT, and WM_UPDATEUISTATE cannot
        // directly repaint the window text via GetDC over the rendered frame.
        _ => DefWindowProcW(hwnd, msg, w, l),
    }
}

fn mouse_point(l: LPARAM) -> (i32, i32) {
    (i32::from(l.0 as i16), i32::from((l.0 >> 16) as i16))
}
