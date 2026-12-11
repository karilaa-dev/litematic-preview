use super::*;
use crate::bitmap::{
    backdrop_into, fill_rounded, format_stats, info, Frame, Shape, LABEL_COLOR, PILL_ALPHA,
    PILL_FILL,
};
use crate::worker::{self, Request, View};
use litematic_engine::{kept_layers, Camera, Slice};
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
    /// A slider, and the grab when the press landed on its thumb.
    Slide(Slider, Option<Grab>),
}

/// A thumb press: the slider's position and the pointer's along-track
/// coordinate at that moment. Dragging moves the slider by the pointer's
/// travel, so pressing the thumb anywhere leaves the slice as it was.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Grab {
    t: f32,
    along: i32,
}

/// The edge sliders: `Top` on the right edge keeps layers from the bottom up,
/// `Side` on the bottom edge keeps layers from the screen's left.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slider {
    Top,
    Side,
}

impl Slider {
    fn get(self, slice: Slice) -> f32 {
        match self {
            Self::Top => slice.top,
            Self::Side => slice.side,
        }
    }
    fn set(self, slice: &mut Slice, t: f32) {
        match self {
            Self::Top => slice.top = t,
            Self::Side => slice.side = t,
        }
    }
}

/// A slider as last painted, in client pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Track {
    slider: Slider,
    /// The across-track coordinate of the centre line (x for `Top`, y for `Side`).
    line: i32,
    /// Along-track coordinates where the slider keeps one layer and every layer.
    one: i32,
    all: i32,
    layers: u32,
    kept: u32,
    /// Pointer distance from the line, and past its ends, that still grabs it.
    reach: i32,
    /// Along-track distance from the thumb's centre that grabs the thumb
    /// rather than jumping to the click.
    thumb_reach: i32,
}

impl Track {
    fn along(&self, x: i32, y: i32) -> (i32, i32) {
        match self.slider {
            Slider::Top => (y, x),
            Slider::Side => (x, y),
        }
    }
    fn hit(&self, x: i32, y: i32) -> bool {
        let (along, across) = self.along(x, y);
        (across - self.line).abs() <= self.reach
            && along >= self.one.min(self.all) - self.reach
            && along <= self.one.max(self.all) + self.reach
    }
    /// A grab of the thumb, when a press at `x`, `y` lands on it.
    fn grab(&self, x: i32, y: i32, t: f32) -> Option<Grab> {
        let along = self.along(x, y).0;
        ((along - self.thumb()).abs() <= self.thumb_reach).then_some(Grab { t, along })
    }
    /// The slider position for the pointer at `x`, `y`: relative to the grab
    /// while dragging the thumb, else under the pointer.
    fn position(&self, x: i32, y: i32, grab: Option<Grab>) -> f32 {
        let along = self.along(x, y).0;
        let span = (self.all - self.one) as f32;
        match grab {
            Some(g) => g.t + (along - g.along) as f32 / span,
            None => (along - self.one) as f32 / span,
        }
        .clamp(0., 1.)
    }
    fn thumb(&self) -> i32 {
        let span = i64::from(self.all - self.one);
        let done = i64::from(self.kept.max(1) - 1);
        self.one + (span * done / i64::from(self.layers.max(2) - 1)) as i32
    }
    /// A rectangle along the track between two along-track coordinates.
    fn span(&self, a: i32, b: i32, thickness: i32) -> [i32; 4] {
        let (lo, len) = (a.min(b), (a - b).abs());
        let across = self.line - thickness / 2;
        match self.slider {
            Slider::Top => [across, lo, thickness, len],
            Slider::Side => [lo, across, len, thickness],
        }
    }
}

/// Overlay spacing in client pixels. Everything sits on one grid: the badge's
/// left edge, and each thumb's outer edge at the end of its track, lie
/// `margin` from the pane's edges, and neighbouring controls are `gap` apart.
#[derive(Clone, Copy)]
struct Metrics {
    margin: i32,
    gap: i32,
    /// Thumb radius at rest; it grows by `grow` while hovered or dragged.
    radius: i32,
    grow: i32,
    thick: i32,
    reach: i32,
}

impl Metrics {
    fn new(scale: f64) -> Self {
        let px = |v: f64| (v * scale).round().max(1.) as i32;
        Self {
            margin: px(14.),
            gap: px(8.),
            radius: px(7.),
            grow: px(1.),
            thick: px(4.),
            reach: px(12.),
        }
    }
    /// Distance from an edge to a track's centre line.
    fn inset(&self) -> i32 {
        self.margin + self.radius
    }
    /// Where each track stops short of the shared corner, so the two thumbs
    /// stay `gap` apart.
    fn corner(&self) -> i32 {
        self.inset() + 2 * self.radius + self.gap
    }
    /// Space the bottom slider takes, for placing the badge above it.
    fn band(&self) -> i32 {
        self.inset() + self.radius + self.gap
    }
}

/// Step a slider by whole layers from its current position.
fn step_slider(t: f32, layers: u32, delta: i32) -> f32 {
    if layers <= 1 {
        return t;
    }
    let kept = (kept_layers(layers, t) as i64 + i64::from(delta)).clamp(1, i64::from(layers));
    (kept - 1) as f32 / (layers - 1) as f32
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

/// Monotonic frame sequence (0 for empty/loading/error), client width/height, and HUD shapes.
type CanvasKey = (u64, i32, i32, Vec<Shape>);

struct Pane {
    hwnd: Cell<HWND>,
    request: Arc<Request>,
    tooltip: Cell<HWND>,
    view: Cell<View>,
    submitted: Cell<Option<View>>,
    running: Cell<bool>,
    timer: Cell<bool>,
    drag: Cell<Option<(Drag, u32, i32, i32)>>,
    /// The sliders as last painted, for hit testing.
    tracks: Cell<[Option<Track>; 2]>,
    /// The slider under the pointer, and whether a leave notification is armed.
    hover: Cell<Option<Slider>>,
    leave: Cell<bool>,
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
                    slice: Slice::default(),
                }),
                submitted: Cell::new(None),
                running: Cell::new(false),
                timer: Cell::new(false),
                drag: Cell::new(None),
                tracks: Cell::new([None; 2]),
                hover: Cell::new(None),
                leave: Cell::new(false),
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
        self.change(|v| change(&mut v.camera));
    }

    fn change(&self, change: impl FnOnce(&mut View)) {
        let mut view = self.view.get();
        let slice = view.slice;
        change(&mut view);
        if view.slice != slice {
            // Move the thumb now; the sliced frame follows when it is ready.
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd.get()), None, false);
            }
        }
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
        let key = VIRTUAL_KEY(key.0 as u16);
        // Shift turns the arrows into slider steps; other keys ignore it, so
        // the main keyboard's Shift+= still zooms in.
        if [VK_LEFT, VK_RIGHT, VK_UP, VK_DOWN].contains(&key)
            && unsafe { GetKeyState(i32::from(VK_SHIFT.0)) } < 0
        {
            match key {
                VK_LEFT => self.step(Slider::Side, -1),
                VK_RIGHT => self.step(Slider::Side, 1),
                VK_UP => self.step(Slider::Top, 1),
                _ => self.step(Slider::Top, -1),
            }
            return true;
        }
        match key {
            VK_PRIOR => self.step(Slider::Top, 1),
            VK_NEXT => self.step(Slider::Top, -1),
            VK_LEFT => self.camera(|c| c.orbit(-12., 0.)),
            VK_RIGHT => self.camera(|c| c.orbit(12., 0.)),
            VK_UP => self.camera(|c| c.orbit(0., -12.)),
            VK_DOWN => self.camera(|c| c.orbit(0., 12.)),
            VK_ADD | VK_OEM_PLUS => self.camera(|c| c.zoom(1.)),
            VK_SUBTRACT | VK_OEM_MINUS => self.camera(|c| c.zoom(-1.)),
            VK_R | VK_0 | VK_NUMPAD0 => self.reset(),
            _ => return false,
        }
        true
    }

    fn reset(&self) {
        self.change(|v| {
            v.camera = Camera::default();
            v.slice = Slice::default();
        });
    }

    /// Move a slider by whole layers, once the scene is ready.
    fn step(&self, slider: Slider, delta: i32) {
        let Some(bounds) = self.request.bounds() else {
            return;
        };
        self.change(|v| {
            let layers = Slice::layers(bounds, v.camera)[slider as usize];
            let t = step_slider(slider.get(v.slice), layers, delta);
            slider.set(&mut v.slice, t);
        });
    }

    /// The slider under a client point, as last painted.
    fn track_at(&self, x: i32, y: i32) -> Option<Track> {
        self.tracks
            .get()
            .into_iter()
            .flatten()
            .find(|t| t.hit(x, y))
    }

    /// Lay out the sliders once the 3D view is up and the build is more than
    /// one layer deep along their axes.
    fn layout_tracks(&self, cw: i32, ch: i32, m: Metrics) -> [Option<Track>; 2] {
        let view = self.view.get();
        let bounds = self.request.bounds();
        let Some(bounds) = bounds.filter(|_| {
            self.interactive.get()
                && self.status.get() == Status::Interactive
                && self.image.borrow().is_some()
        }) else {
            return [None; 2];
        };
        let (inset, corner, shortest) = (m.inset(), m.corner(), 4 * m.corner() / 3);
        let [top, side] = Slice::layers(bounds, view.camera);
        let track = |slider: Slider, layers: u32, line: i32, one: i32, all: i32| {
            (layers > 1 && (one - all).abs() >= shortest).then_some(Track {
                slider,
                line,
                one,
                all,
                layers,
                kept: kept_layers(layers, slider.get(view.slice)),
                reach: m.reach,
                thumb_reach: m.radius + m.grow,
            })
        };
        [
            track(Slider::Top, top, cw - inset, ch - corner, inset),
            track(Slider::Side, side, ch - inset, inset, cw - corner),
        ]
    }

    /// The slider a pointer at client `x`, `y` would grab, highlighted while
    /// the pointer stays over it.
    fn hover_at(&self, hwnd: HWND, x: i32, y: i32) {
        let over = self.track_at(x, y).map(|t| t.slider);
        if !self.leave.get() {
            let mut track = KeyboardAndMouse::TRACKMOUSEEVENT {
                cbSize: size_of::<KeyboardAndMouse::TRACKMOUSEEVENT>() as u32,
                dwFlags: KeyboardAndMouse::TME_LEAVE,
                hwndTrack: hwnd,
                dwHoverTime: 0,
            };
            self.leave
                .set(unsafe { KeyboardAndMouse::TrackMouseEvent(&mut track) }.is_ok());
        }
        self.set_hover(hwnd, over);
    }

    fn set_hover(&self, hwnd: HWND, over: Option<Slider>) {
        let was = self.hover.replace(over);
        if was == over {
            return;
        }
        unsafe {
            // The controls tooltip would cover a slider's layer label.
            let tip = self.tooltip.get();
            if was.is_none() != over.is_none() && !tip.is_invalid() {
                if over.is_some() {
                    SendMessageW(tip, TTM_POP, None, None);
                }
                SendMessageW(tip, TTM_ACTIVATE, Some(WPARAM(over.is_none().into())), None);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }

    /// The slider being dragged, or else the one under the pointer.
    fn focused_slider(&self) -> Option<Slider> {
        match self.drag.get() {
            Some((Drag::Slide(slider, _), ..)) => Some(slider),
            Some(_) => None,
            None => self.hover.get(),
        }
    }

    fn drag_to(&self, x: i32, y: i32) {
        let Some((mode, release, prev_x, prev_y)) = self.drag.get() else {
            return;
        };
        self.drag.set(Some((mode, release, x, y)));
        let (dx, dy) = ((x - prev_x) as f32, (y - prev_y) as f32);
        match mode {
            Drag::Slide(slider, grab) => {
                if let Some(track) = self.tracks.get()[slider as usize] {
                    let t = track.position(x, y, grab);
                    self.change(|v| slider.set(&mut v.slice, t));
                }
            }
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
        if let Some((mode, ..)) = self.drag.take() {
            if matches!(mode, Drag::Slide(..)) {
                // Drop the layer label even when no new frame follows.
                unsafe {
                    let _ = InvalidateRect(Some(self.hwnd.get()), None, false);
                }
            }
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
        let px = |v: f64| (v * scale).round() as i32;
        let m = Metrics::new(scale);
        let tracks = self.layout_tracks(cw, ch, m);
        self.tracks.set(tracks);
        let measure = |text: &str| {
            let wide: Vec<u16> = text.encode_utf16().collect();
            let mut ext = SIZE::default();
            GetTextExtentPoint32W(dc, &wide, &mut ext)
                .as_bool()
                .then(|| (ext.cx + px(12.) * 2, ext.cy + px(7.) * 2, wide))
        };
        let fits = |[x, y, w, h]: [i32; 4]| x >= 0 && y >= 0 && x + w <= cw && y + h <= ch;
        // Text pills: the stats badge above the bottom slider and clear of the
        // right one, and the layer label of a hovered or dragged slider.
        let mut labels: Vec<([i32; 4], Vec<u16>)> = Vec::new();
        if let Some((pw, ph, wide)) = badge.as_deref().and_then(measure) {
            // Reserve the slider band whenever the scene is ready, so the badge
            // does not jump when the sliders appear.
            let bottom = if self.request.scene_ready() {
                m.band()
            } else {
                m.margin
            };
            let right = if tracks[0].is_some() {
                m.corner()
            } else {
                m.margin
            };
            let rect = [m.margin, ch - bottom - ph, pw, ph];
            if fits(rect) && rect[0] + pw <= cw - right {
                labels.push((rect, wide));
            }
        }
        let focused = self
            .focused_slider()
            .and_then(|slider| tracks[slider as usize]);
        if let Some(track) = focused {
            let axis = match track.slider {
                Slider::Top => "Y",
                Slider::Side if self.view.get().camera.screen_right_axis().0 == 0 => "X",
                Slider::Side => "Z",
            };
            let text = format!("{axis} {} / {}", track.kept, track.layers);
            if let Some((pw, ph, wide)) = measure(&text) {
                let thumb = track.thumb();
                let gap = m.radius + m.grow + m.gap;
                let rect = match track.slider {
                    Slider::Top => [track.line - gap - pw, thumb - ph / 2, pw, ph],
                    Slider::Side => [thumb - pw / 2, track.line - gap - ph, pw, ph],
                };
                // Keep the label inside the grid margins.
                let mut rect = [
                    rect[0].clamp(m.margin, (cw - m.margin - pw).max(m.margin)),
                    rect[1].clamp(m.margin, (ch - m.margin - ph).max(m.margin)),
                    pw,
                    ph,
                ];
                // Stack it above the badge rather than over it.
                let overlaps = |a: [i32; 4], b: [i32; 4]| {
                    a[0] < b[0] + b[2]
                        && b[0] < a[0] + a[2]
                        && a[1] < b[1] + b[3]
                        && b[1] < a[1] + a[3]
                };
                if let Some((badge, _)) = labels.first().filter(|(b, _)| overlaps(rect, *b)) {
                    rect[1] = badge[1] - m.gap - ph;
                }
                if fits(rect) {
                    labels.push((rect, wide));
                }
            }
        }
        let mut shapes: Vec<Shape> = labels
            .iter()
            .map(|(rect, _)| Shape::new(*rect, px(7.) as f32, PILL_FILL, PILL_ALPHA))
            .collect();
        for track in tracks.into_iter().flatten() {
            // Quiet at rest, stronger under the pointer or while dragged.
            let lit = focused.is_some_and(|f| f.slider == track.slider);
            let thumb = track.thumb();
            // Fully rounded ends: the radius clamps to half the thickness.
            let groove = track.span(track.one, track.all, m.thick);
            let kept = track.span(track.one, thumb, m.thick);
            shapes.push(Shape::new(
                groove,
                f32::MAX,
                PILL_FILL,
                if lit { 0.55 } else { 0.4 },
            ));
            shapes.push(Shape::new(
                kept,
                f32::MAX,
                [240, 240, 240],
                if lit { 0.95 } else { 0.75 },
            ));
            let r = m.radius + if lit { m.grow } else { 0 };
            let disc = |r: i32| match track.slider {
                Slider::Top => [track.line - r, thumb - r, 2 * r, 2 * r],
                Slider::Side => [thumb - r, track.line - r, 2 * r, 2 * r],
            };
            // A soft two-step shadow lifts the thumb off busy builds.
            for (spread, alpha) in [(2 * m.grow, 0.16), (m.grow, 0.3)] {
                shapes.push(Shape::new(
                    disc(r + spread),
                    (r + spread) as f32,
                    [20, 20, 20],
                    alpha,
                ));
            }
            shapes.push(Shape::new(disc(r), r as f32, [250, 250, 250], 1.));
        }
        let key = (
            if image.is_some() {
                self.frame_id.get()
            } else {
                0
            },
            cw,
            ch,
            shapes,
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
            for shape in &key.3 {
                fill_rounded(&mut buf, cw, ch, shape);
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
        for ([px, py, pw, ph], mut wide) in labels {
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
        }
        if image.is_none() {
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
            w!("Drag to orbit. Right-drag to pan. Scroll to zoom. Drag the edge sliders to slice. Press R to reset.")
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
                let track = pane.track_at(x, y).filter(|_| msg == WM_LBUTTONDOWN);
                let (mode, release) = match msg {
                    _ if track.is_some() => {
                        let track = track.unwrap();
                        let t = track.slider.get(pane.view.get().slice);
                        (Drag::Slide(track.slider, track.grab(x, y, t)), WM_LBUTTONUP)
                    }
                    WM_LBUTTONDOWN => (Drag::Orbit, WM_LBUTTONUP),
                    WM_RBUTTONDOWN => (Drag::Pan, WM_RBUTTONUP),
                    _ => (Drag::Pan, WM_MBUTTONUP),
                };
                pane.drag.set(Some((mode, release, x, y)));
                if track.is_some() {
                    // A click on a slider's track jumps the thumb there; one
                    // on the thumb leaves it in place.
                    pane.drag_to(x, y);
                }
            }
            LRESULT(0)
        }
        WM_MOUSEMOVE if pane.drag.get().is_some() => {
            let (x, y) = mouse_point(l);
            pane.drag_to(x, y);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let (x, y) = mouse_point(l);
            pane.hover_at(hwnd, x, y);
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            pane.leave.set(false);
            pane.set_hover(hwnd, None);
            LRESULT(0)
        }
        WM_SETCURSOR if (l.0 & 0xffff) as u32 == HTCLIENT => {
            let mut at = POINT::default();
            let over = match pane.drag.get() {
                Some((Drag::Slide(slider, _), ..)) => Some(slider),
                Some(_) => None,
                None if GetCursorPos(&mut at).is_ok()
                    && ScreenToClient(hwnd, &mut at).as_bool() =>
                {
                    pane.track_at(at.x, at.y).map(|t| t.slider)
                }
                None => None,
            };
            let shape = match over {
                Some(Slider::Top) => IDC_SIZENS,
                Some(Slider::Side) => IDC_SIZEWE,
                None => IDC_ARROW,
            };
            if let Ok(cursor) = LoadCursorW(None, shape) {
                SetCursor(Some(cursor));
            }
            LRESULT(1)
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
            pane.hover_at(hwnd, x, y);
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
            let (x, y) = mouse_point(l);
            match pane.track_at(x, y) {
                // Double-clicking a slider shows every layer along its axis again.
                Some(track) => pane.change(|v| track.slider.set(&mut v.slice, 1.)),
                None => pane.reset(),
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grabbing_an_interior_thumb_keeps_its_slice() {
        // A short track where a thumb's pixel position is rounded: 100 layers
        // over 136 pixels, keeping 3 layers.
        let layers = 100;
        let t = step_slider(1., layers, -97);
        let track = Track {
            slider: Slider::Side,
            line: 180,
            one: 21,
            all: 157,
            layers,
            kept: kept_layers(layers, t),
            reach: 12,
            thumb_reach: 8,
        };
        assert_eq!(track.kept, 3);
        let y = track.line;
        let x = track.thumb() + 3;
        let grab = track.grab(x, y, t);
        assert!(grab.is_some());
        assert_eq!(kept_layers(layers, track.position(x, y, grab)), 3);
        // Dragging moves it by the pointer's travel.
        assert_eq!(kept_layers(layers, track.position(x + 14, y, grab)), 13);
        // A press on the track beside the thumb jumps there instead.
        let beside = track.thumb() + 30;
        assert_eq!(track.grab(beside, y, t), None);
        assert!(kept_layers(layers, track.position(beside, y, None)) > 3);
    }
}
