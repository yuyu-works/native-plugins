//! The panel thread owns every HWND and bitmap. It starts on the first
//! request and stays independent of the input thread and DXGI capture.
#[path = "windows_cover_art.rs"]
mod art;
#[path = "windows_cover_input.rs"]
pub(super) mod input;

use super::{cover_supported, ensure_mta_com, enumerate_dxgi_displays, foreground_access};
use crate::platform::{
    windows_cover_rules::{
        covered_ids, overlaps, panel_plan, partition_panels, reminder, reorder, same_layout,
        Activity, Layer, LayoutRetry, Limiter, Obstruction, PanelPhase,
    },
    CoverResult,
};
use crate::uipi::ForegroundAccess;
use art::{Artwork, Canvas};
use input::Input;
use rd_protocol::{
    stdio::{CoverRequest, CoverState, LocalInputKind},
    PluginStdioMessage,
};
use std::cell::Cell;
use std::mem::size_of;
use std::sync::{atomic::Ordering, mpsc, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use windows::core::{w, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, BOOL, COLORREF, HWND, LPARAM, LRESULT, RECT, TRUE, WPARAM,
};
use windows::Win32::Graphics::{
    Dwm::{DwmFlush, DwmGetWindowAttribute, DWMWA_CLOAKED},
    Gdi::*,
};
use windows::Win32::System::{Diagnostics::ToolHelp::*, LibraryLoader::GetModuleHandleW};
use windows::Win32::UI::{
    HiDpi::{SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2},
    WindowsAndMessaging::*,
};

type Events = tokio::sync::mpsc::UnboundedSender<PluginStdioMessage>;
type Command = (Option<CoverRequest>, mpsc::Sender<CoverResult>);
#[derive(Default)]
pub(super) struct Cover(OnceLock<mpsc::Sender<Command>>);
impl Cover {
    pub fn subscribe(&self, events: Events, elevated: bool) {
        if !cover_supported() || self.0.get().is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        if thread::Builder::new()
            .name("rd-cover-panels".into())
            .spawn(move || run(rx, events, elevated))
            .is_ok()
        {
            let _ = self.0.set(tx);
        }
    }
    pub fn apply(&self, req: Option<&CoverRequest>) -> CoverResult {
        let Some(sender) = self.0.get() else {
            return CoverResult {
                state: CoverState {
                    ok: req.is_none(),
                    ..Default::default()
                },
                ..Default::default()
            };
        };
        let (tx, rx) = mpsc::channel();
        if sender.send((req.cloned(), tx)).is_err() {
            return CoverResult::default();
        }
        rx.recv().unwrap_or_default()
    }
}

fn wait_messages(ms: u32) {
    unsafe {
        let _ = MsgWaitForMultipleObjectsEx(None, ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
    }
}
fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            DispatchMessageW(&msg);
        }
    }
}

thread_local! {
    static LAYOUT:Cell<bool>=const {Cell::new(false)};
    static PRESSED:Cell<bool>=const {Cell::new(false)};
}
const CLASS: PCWSTR = w!("YuyuRemoteDesktopCover");
unsafe extern "system" fn window(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    match msg {
        WM_DISPLAYCHANGE | WM_DPICHANGED => LAYOUT.set(true),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN | WM_MOUSEWHEEL
        | WM_MOUSEHWHEEL => PRESSED.set(true),
        WM_MOUSEMOVE if w.0 & 0x73 != 0 => PRESSED.set(true),
        WM_CLOSE => {}
        WM_ERASEBKGND => return LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let src = HDC(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as _);
            let r = ps.rcPaint;
            if !src.0.is_null() {
                let _ = BitBlt(
                    dc,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    src,
                    r.left,
                    r.top,
                    SRCCOPY,
                );
            }
            let _ = EndPaint(hwnd, &ps);
        }
        _ => return DefWindowProcW(hwnd, msg, w, l),
    }
    LRESULT(0)
}

fn parent_pid() -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut read = Process32FirstW(snap, &mut entry);
        let mut pid = None;
        while read.is_ok() {
            if entry.th32ProcessID == std::process::id() {
                pid = Some(entry.th32ParentProcessID);
                break;
            }
            read = Process32NextW(snap, &mut entry);
        }
        let _ = CloseHandle(snap);
        pid
    }
}

pub(super) fn windows_in_order() -> Vec<HWND> {
    unsafe extern "system" fn collect(hwnd: HWND, p: LPARAM) -> BOOL {
        (*(p.0 as *mut Vec<HWND>)).push(hwnd);
        TRUE
    }
    let mut list = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut list as *mut Vec<HWND> as isize));
    }
    list
}

struct Panel {
    hwnd: HWND,
    rect: RECT,
    art: Artwork,
    current: Option<Canvas>,
    next: Option<Canvas>,
    mix: Option<Canvas>,
    opaque: bool,
    obstruction: Obstruction,
}
impl Drop for Panel {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

impl Panel {
    fn create(rect: RECT) -> Option<Self> {
        unsafe {
            let instance = GetModuleHandleW(None).ok()?;
            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                CLASS,
                w!(""),
                WS_POPUP,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                None,
                None,
                instance,
                None,
            )
            .ok()?;
            let panel = Self {
                hwnd,
                rect,
                art: Default::default(),
                current: None,
                next: None,
                mix: None,
                opaque: false,
                obstruction: Default::default(),
            };
            panel.alpha(0)?;
            SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).ok()?;
            panel.excluded().then_some(panel)
        }
    }

    fn excluded(&self) -> bool {
        let mut value = 0;
        unsafe { GetWindowDisplayAffinity(self.hwnd, &mut value) }.is_ok()
            && value == WDA_EXCLUDEFROMCAPTURE.0
    }

    fn alpha(&self, value: u8) -> Option<()> {
        unsafe { SetLayeredWindowAttributes(self.hwnd, COLORREF(0), value, LWA_ALPHA) }.ok()
    }

    fn passthrough(&self, enabled: bool) {
        unsafe {
            let style = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;
            let wanted = if enabled {
                style | WS_EX_TRANSPARENT.0
            } else {
                style & !WS_EX_TRANSPARENT.0
            };
            if wanted != style {
                SetWindowLongW(self.hwnd, GWL_EXSTYLE, wanted as i32);
            }
        }
    }

    fn order(
        &mut self,
        parent: Option<u32>,
        windows: &[HWND],
        request: &CoverRequest,
        sample: bool,
    ) {
        let mut layers = Vec::new();
        let mut handles = Vec::new();
        unsafe {
            for &hwnd in windows {
                if hwnd == self.hwnd {
                    layers.push(Layer::Panel);
                } else {
                    let mut other = RECT::default();
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid == std::process::id()
                        || !IsWindowVisible(hwnd).as_bool()
                        || IsIconic(hwnd).as_bool()
                        || GetWindowRect(hwnd, &mut other).is_err()
                        || !overlaps(bounds(self.rect), bounds(other))
                    {
                        continue;
                    }
                    let mut cloaked = 0u32;
                    if DwmGetWindowAttribute(
                        hwnd,
                        DWMWA_CLOAKED,
                        (&mut cloaked as *mut u32).cast(),
                        4,
                    )
                    .is_ok()
                        && cloaked != 0
                    {
                        continue;
                    }
                    let bar = Some(pid) == parent
                        && reminder(
                            bounds(other),
                            request
                                .pass_rects
                                .iter()
                                .map(|r| [r.x, r.y, r.width, r.height]),
                        );
                    layers.push(if bar { Layer::Owner } else { Layer::Other });
                }
                handles.push(hwnd);
            }
            if sample {
                self.obstruction.observe(&layers);
            }
            if let Some(last) = reorder(&layers) {
                let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
                let _ = SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, flags);
                if let Some(last) = last {
                    for i in (0..=last).rev() {
                        if layers[i] == Layer::Owner {
                            let _ = SetWindowPos(
                                handles[i],
                                HWND_TOPMOST,
                                0,
                                0,
                                0,
                                0,
                                flags | SWP_ASYNCWINDOWPOS,
                            );
                        }
                    }
                }
            }
        }
    }

    fn draw(&self, canvas: &Canvas) -> Option<()> {
        unsafe {
            let r = self.rect;
            let dc = GetDC(self.hwnd);
            let result = BitBlt(
                dc,
                0,
                0,
                r.right - r.left,
                r.bottom - r.top,
                canvas.dc,
                0,
                0,
                SRCCOPY,
            );
            let _ = ReleaseDC(self.hwnd, dc);
            result.ok()?;
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, canvas.dc.0 as isize);
        }
        Some(())
    }

    // Complete all geometry changes before touching WIC. A replacement
    // panel starts with black at full opacity, never an incoming fade.
    fn cover_black(&mut self, rect: RECT) -> Option<()> {
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let black = Canvas::new(w, h)?;
        black.black();
        unsafe {
            SetWindowPos(
                self.hwnd,
                None,
                rect.left,
                rect.top,
                w,
                h,
                SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
            )
            .ok()?;
        }
        self.rect = rect;
        self.draw(&black)?;
        self.current = Some(black);
        self.alpha(255)?;
        self.opaque = self.covers(rect);
        self.opaque.then_some(())
    }

    fn covers(&self, rect: RECT) -> bool {
        self.in_position(rect) && self.excluded()
    }

    fn in_position(&self, rect: RECT) -> bool {
        let mut actual = RECT::default();
        unsafe {
            GetWindowRect(self.hwnd, &mut actual).is_ok()
                && actual == rect
                && IsWindowVisible(self.hwnd).as_bool()
        }
    }

    fn prepare(
        &mut self,
        request: &CoverRequest,
        offset: (f64, f64),
        changed: bool,
    ) -> Option<bool> {
        let rect = self.rect;
        let (w, h) = (rect.right - rect.left, rect.bottom - rect.top);
        let image = Canvas::new(w, h)?;
        let failed = image.paint(&mut self.art, request, offset);
        if self.current.is_some() && changed {
            self.mix = Canvas::new(w, h);
        }
        self.next = Some(image);
        Some(failed)
    }

    fn frame(&mut self, alpha: u8) -> Option<()> {
        let Some(new) = &self.next else {
            return Some(());
        };
        if !self.opaque {
            if !unsafe { IsWindowVisible(self.hwnd) }.as_bool() {
                unsafe {
                    // Keep the position already chosen below the host's reminder.
                    SetWindowPos(
                        self.hwnd,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                    )
                    .ok()?;
                }
                self.draw(new)?;
            }
            self.alpha(alpha)?;
        } else if alpha < 255 {
            if let (Some(old), Some(mix)) = (&self.current, &self.mix) {
                if mix.blend(old, new, alpha) {
                    self.draw(mix)?;
                }
            }
        }
        if alpha == 255 {
            self.draw(new)?;
            self.alpha(255)?;
            self.current = self.next.take();
            self.mix = None;
            self.opaque = self.covers(self.rect);
            if !self.opaque {
                return None;
            }
        }
        Some(())
    }
}

fn fade(animated: bool, mut draw: impl FnMut(u8)) {
    let animate = animated
        && super::super::windows_saver::system_flag(SPI_GETCLIENTAREAANIMATION) == Some(true);
    let start = Instant::now();
    loop {
        let alpha = if animate {
            (start.elapsed().as_secs_f64() * 255. / 0.16).min(255.) as u8
        } else {
            255
        };
        draw(alpha);
        pump();
        if alpha == 255 {
            break;
        }
        wait_messages(12);
    }
    unsafe {
        let _ = DwmFlush();
    }
}

fn bounds(rect: RECT) -> [i32; 4] {
    [rect.left, rect.top, rect.right, rect.bottom]
}

fn rectangle([left, top, right, bottom]: [i32; 4]) -> RECT {
    RECT {
        left,
        top,
        right,
        bottom,
    }
}

pub(super) fn monitor_bounds() -> Vec<[i32; 4]> {
    unsafe extern "system" fn collect(_: HMONITOR, _: HDC, rect: *mut RECT, data: LPARAM) -> BOOL {
        (*(data.0 as *mut Vec<[i32; 4]>)).push(bounds(*rect));
        TRUE
    }
    let mut monitors = Vec::<[i32; 4]>::new();
    if !unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut Vec<[i32; 4]> as isize),
        )
    }
    .as_bool()
    {
        return Vec::new();
    }
    monitors.sort_unstable();
    monitors.dedup();
    monitors
}

struct Desktop {
    // Keep unmatched opaque windows until all destinations are covered.
    retiring: Vec<Panel>,
    panels: Vec<Panel>,
    settings: Option<CoverRequest>,
    input: Input,
    parent: Option<u32>,
    elevated: bool,
    state: CoverState,
    retry: LayoutRetry,
    offset: (f64, f64),
    limiter: Limiter,
    start: Instant,
}
impl Desktop {
    fn blocked(&self) -> bool {
        self.input.status.installed.load(Ordering::Acquire)
            && foreground_access(self.elevated) != ForegroundAccess::Blocked
    }

    fn order(&mut self, request: &CoverRequest, sample: bool) {
        let list = windows_in_order();
        for p in self.panels.iter_mut() {
            p.order(self.parent, &list, request, sample);
        }
    }

    fn ok(&self) -> bool {
        self.retry.complete() && !self.panels.iter().any(|p| p.obstruction.persistent())
    }

    // WM_DISPLAYCHANGE may precede DXGI. Never size a window from a
    // capture output or shrink it before the other monitors are protected.
    fn position(&mut self, monitors: &[[i32; 4]], first: bool) {
        let (usable, retiring) = partition_panels(
            self.panels.drain(..).chain(self.retiring.drain(..)),
            PanelPhase::Assign,
            |p| (p.excluded(), p.opaque),
        );
        self.retiring = retiring;
        let positions: Vec<_> = usable.iter().map(|p| bounds(p.rect)).collect();
        let mut old: Vec<_> = usable.into_iter().map(Some).collect();
        let mut placed = Vec::new();
        for ((index, area), &target) in panel_plan(&positions, monitors).into_iter().zip(monitors) {
            let rect = rectangle(area);
            let Some(mut panel) = index
                .and_then(|i| old[i].take())
                .or_else(|| Panel::create(rect))
            else {
                continue;
            };
            if !first
                && !(panel.opaque && panel.rect == rect && panel.covers(rect))
                && panel.cover_black(rect).is_none()
            {
                self.retiring.push(panel);
                continue;
            }
            placed.push((panel, rectangle(target)));
        }
        self.retiring.extend(old.into_iter().flatten());
        let complete = placed.len() == monitors.len();
        if complete && placed.iter().any(|(p, target)| p.rect != *target) {
            // Commit adjacent replacements before shrinking a spanning window.
            unsafe {
                let _ = DwmFlush();
            }
        }
        for (mut panel, target) in placed {
            if panel.rect != target && (!complete || panel.cover_black(target).is_none()) {
                self.retiring.push(panel);
            } else {
                self.panels.push(panel);
            }
        }
    }

    fn show(
        &mut self,
        request: CoverRequest,
        monitors: Vec<[i32; 4]>,
        sample: bool,
    ) -> CoverResult {
        let first = self.settings.is_none();
        self.position(&monitors, first);
        let displays = enumerate_dxgi_displays();
        let changed = self.settings.as_ref().map(|s| &s.image) != Some(&request.image);
        if self
            .settings
            .as_ref()
            .and_then(|s| s.clock.as_ref())
            .map(|c| &c.time)
            != request.clock.as_ref().map(|c| &c.time)
        {
            let angle = self.start.elapsed().as_micros() as f64;
            self.offset = (12. * angle.cos(), 12. * angle.sin());
        }
        let mut failed = false;
        let mut prepared = 0;
        for panel in self.panels.iter_mut() {
            if let Some(bad) = panel.prepare(&request, self.offset, changed) {
                failed |= bad;
                prepared += 1;
            }
        }
        if first && prepared == 0 {
            self.panels.clear();
            return CoverResult::default();
        }
        self.input.configure(&request);
        let blocked = self.blocked();
        for panel in self.panels.iter() {
            panel.passthrough(blocked);
        }
        self.order(&request, sample);
        fade(changed, |alpha| {
            for panel in self.panels.iter_mut() {
                if panel.frame(alpha).is_none() && alpha == 255 {
                    panel.opaque = false;
                }
            }
        });
        if first {
            self.order(&request, false);
        }
        let (covered, displaced) =
            partition_panels(std::mem::take(&mut self.panels), PanelPhase::Report, |p| {
                (p.excluded(), p.opaque && p.in_position(p.rect))
            });
        self.panels.extend(covered);
        self.retiring.extend(displaced);
        if first && self.panels.is_empty() {
            self.retiring.clear();
            self.input = Input::default();
            return CoverResult::default();
        }
        let current = monitor_bounds();
        let positions: Vec<_> = self.panels.iter().map(|p| bounds(p.rect)).collect();
        let ids = covered_ids(
            &current,
            &positions,
            displays.iter().map(|d| (d.info.id, bounds(d.rect))),
        );
        let ok = !current.is_empty()
            && prepared == current.len()
            && same_layout(current.clone(), positions)
            && same_layout(current, displays.iter().map(|d| bounds(d.rect)).collect());
        if ok {
            self.retiring.clear();
        }
        self.retry.record(monitors, ok);
        self.settings = Some(request);
        self.state = CoverState {
            ok: self.ok(),
            displays: ids,
            input_blocked: blocked,
        };
        CoverResult {
            state: self.state.clone(),
            image_failed: failed,
        }
    }

    fn remove(&mut self) -> CoverResult {
        fade(!self.panels.is_empty(), |alpha| {
            for p in self.panels.iter().chain(&self.retiring) {
                let _ = p.alpha(255 - alpha);
            }
        });
        self.panels.clear();
        self.retiring.clear();
        self.input = Input::default();
        self.settings = None;
        self.limiter = Limiter::default();
        PRESSED.set(false);
        self.state = CoverState::default();
        CoverResult {
            state: CoverState {
                ok: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn activity(&mut self, events: &Events) {
        let mut bits = self.input.status.activity.swap(0, Ordering::Relaxed);
        if PRESSED.replace(false) {
            bits |= 1 << Activity::Press as u8;
        }
        for (event, kind) in [
            (Activity::Move, LocalInputKind::Move),
            (Activity::Press, LocalInputKind::Press),
        ] {
            if bits & (1 << event as u8) != 0
                && self
                    .limiter
                    .accept(event, self.start.elapsed().as_millis() as u64)
            {
                let _ = events.send(PluginStdioMessage::RdLocalInput { kind });
            }
        }
    }
}

fn run(rx: mpsc::Receiver<Command>, events: Events, elevated: bool) {
    ensure_mta_com();
    unsafe {
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let Ok(instance) = GetModuleHandleW(None) else {
            return;
        };
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(window),
            lpszClassName: CLASS,
            hInstance: instance.into(),
            ..Default::default()
        });
    }
    let mut desktop = Desktop {
        retiring: Vec::new(),
        panels: Default::default(),
        settings: None,
        input: Default::default(),
        parent: parent_pid(),
        elevated,
        state: Default::default(),
        retry: Default::default(),
        offset: (0., 0.),
        limiter: Default::default(),
        start: Instant::now(),
    };
    let mut check = Instant::now();
    let mut last_draw = check;
    loop {
        pump();
        let next = if desktop.settings.is_none() {
            rx.recv().map_err(|_| mpsc::TryRecvError::Disconnected)
        } else {
            rx.try_recv()
        };
        match next {
            Ok((req, reply)) => {
                desktop.retry = LayoutRetry::default();
                let result = match req {
                    Some(req) => desktop.show(req, monitor_bounds(), false),
                    None => desktop.remove(),
                };
                let _ = reply.send(result);
                last_draw = Instant::now();
                check = last_draw;
            }
            Err(mpsc::TryRecvError::Disconnected) => break,
            Err(_) => {}
        }
        let Some(request) = desktop.settings.as_ref() else {
            continue;
        };
        let notified = LAYOUT.replace(false);
        if notified || check.elapsed() >= Duration::from_millis(250) {
            let previous = desktop.state.clone();
            let monitors = monitor_bounds();
            let in_position = desktop.panels.iter().all(|p| p.covers(p.rect));
            let elapsed_ms = last_draw.elapsed().as_millis() as u64;
            let changed = notified || desktop.retry.due(&monitors, elapsed_ms, in_position);
            if changed {
                desktop.show(request.clone(), monitors, !notified);
                last_draw = Instant::now();
            } else {
                desktop.order(&request.clone(), true);
                desktop.state.ok = desktop.ok();
                let blocked = desktop.blocked();
                if blocked != previous.input_blocked {
                    for panel in desktop.panels.iter() {
                        panel.passthrough(blocked);
                    }
                    desktop.state.input_blocked = blocked;
                }
            }
            if notified || (changed && previous.ok) || desktop.state != previous {
                let _ = events.send(PluginStdioMessage::RdCoverState {
                    state: desktop.state.clone(),
                });
            }
            check = Instant::now();
        }
        desktop.activity(&events);
        wait_messages(16);
    }
}
