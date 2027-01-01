//! Exercise the viewer's click counts against User32 and a standard text control.
use super::*;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::UI::WindowsAndMessaging::*;

// WinUser.h messages for the built-in EDIT class. The plugin doesn't link UI::Controls.
const EM_GETSEL: u32 = 0x00b0;
const EM_POSFROMCHAR: u32 = 0x00d6;
const MK_LBUTTON: usize = 1;

struct Window {
    hwnd: HWND,
    edit: HWND,
    display: u32,
    rect: RECT,
    backend: WindowsBackend,
    gap: Duration,
    deadline: Instant,
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

#[derive(Default, Debug)]
struct Received {
    buttons: Vec<(&'static str, i32)>,
    drag_x: Vec<i32>,
    cursor: (i32, i32),
    selection: Option<(usize, usize)>,
}

impl Received {
    fn record(&mut self, msg: &MSG) {
        let x = msg.lParam.0 as i16 as i32;
        let name = match msg.message {
            WM_LBUTTONDOWN => "down",
            WM_LBUTTONDBLCLK => "double",
            WM_LBUTTONUP => "up",
            WM_RBUTTONDOWN => "right-down",
            WM_RBUTTONDBLCLK => "right-double",
            WM_RBUTTONUP => "right-up",
            WM_MOUSEMOVE if msg.wParam.0 & MK_LBUTTON != 0 => {
                self.drag_x.push(x);
                return;
            }
            _ => return,
        };
        self.buttons.push((name, x));
    }
}

impl Window {
    unsafe fn open() -> Self {
        let deadline = Instant::now() + Duration::from_secs(55);
        let backend = WindowsBackend::new();
        let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let d = enumerate_dxgi_displays()
            .into_iter()
            .next()
            .expect("no attached desktop");
        let rect = d.rect;
        let width = rect.right - rect.left;
        let instance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap();
        let class = w!("RemoteDesktopClickWindow");
        unsafe extern "system" fn window_proc(
            hwnd: HWND,
            msg: u32,
            w: WPARAM,
            l: LPARAM,
        ) -> LRESULT {
            DefWindowProcW(hwnd, msg, w, l)
        }
        assert_ne!(
            RegisterClassW(&WNDCLASSW {
                style: CS_DBLCLKS,
                lpfnWndProc: Some(window_proc),
                lpszClassName: class,
                hInstance: instance.into(),
                ..Default::default()
            }),
            0
        );
        // A borderless strip includes both edge pixels in its client area.
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST,
            class,
            w!("Click test"),
            WS_POPUP | WS_VISIBLE,
            rect.left,
            (rect.top + rect.bottom) / 2 - 80,
            width,
            160,
            None,
            None,
            instance,
            None,
        )
        .unwrap();
        let edit = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            w!("one two three"),
            WS_CHILD | WS_VISIBLE,
            width / 2 - 150,
            95,
            300,
            40,
            hwnd,
            None,
            instance,
            None,
        )
        .unwrap();
        let _ = SetForegroundWindow(hwnd);
        let window = Self {
            hwnd,
            edit,
            display: d.info.id,
            rect,
            backend,
            deadline,
            gap: Duration::from_millis(u64::from(GetDoubleClickTime()) + 200),
        };
        window.pump(
            hwnd,
            &mut Received::default(),
            Duration::from_secs(2),
            |_| GetForegroundWindow() == hwnd,
        );
        assert_eq!(GetForegroundWindow(), hwnd, "click target must be in front");
        window
    }

    // Record before dispatch so that EDIT still handles its own clicks and drags.
    fn pump(
        &self,
        target: HWND,
        seen: &mut Received,
        timeout: Duration,
        done: impl Fn(&Received) -> bool,
    ) {
        let until = Instant::now() + timeout;
        unsafe {
            let mut msg = MSG::default();
            loop {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.hwnd == target {
                        seen.record(&msg);
                    }
                    DispatchMessageW(&msg);
                }
                let now = Instant::now();
                assert!(now < self.deadline, "click test timed out: {seen:?}");
                if done(seen) || now >= until {
                    return;
                }
                let ms = (until - now).as_millis() as u32;
                MsgWaitForMultipleObjectsEx(None, ms.max(1), QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }
    }

    fn point(&self, target: HWND, x: i32) -> POINT {
        let mut pt = POINT { x, y: 40 };
        if target == self.edit {
            // Use the actual positions of character boundaries in the control's font.
            let pos =
                unsafe { SendMessageW(target, EM_POSFROMCHAR, WPARAM(x as usize), LPARAM(0)) };
            assert_ne!(pos.0, -1);
            pt.x = pos.0 as i16 as i32;
            pt.y = (pos.0 >> 16) as i16 as i32 + 6;
        }
        assert!(unsafe { ClientToScreen(target, &mut pt) }.as_bool());
        pt
    }

    fn normalized(&self, pt: POINT) -> (f64, f64) {
        let r = self.rect;
        (
            f64::from(pt.x - r.left) / f64::from(r.right - r.left - 1),
            f64::from(pt.y - r.top) / f64::from(r.bottom - r.top - 1),
        )
    }

    fn send(&self, event: RemoteDesktopInputEvent) {
        match self
            .backend
            .inject_input(self.display, &event, false, false)
        {
            InputResult::Ok(_) => {}
            InputResult::UipiBlocked(reason) | InputResult::PermissionDenied(reason) => {
                panic!("{reason}")
            }
        }
    }

    fn button(
        &self,
        pt: POINT,
        button: MouseButton,
        action: MouseButtonAction,
        clicks: Option<u8>,
    ) {
        let (x, y) = self.normalized(pt);
        self.send(RemoteDesktopInputEvent::MouseButton {
            button,
            action,
            x: Some(x),
            y: Some(y),
            modifiers: vec![],
            clicks,
        });
    }

    fn click(&self, pt: POINT, count: u8) {
        self.button(pt, MouseButton::Left, MouseButtonAction::Click, Some(count));
    }

    fn drag(&self, target: HWND, start: POINT, end: POINT) -> Received {
        let mut seen = Received::default();
        self.click(start, 1);
        self.button(start, MouseButton::Left, MouseButtonAction::Down, Some(1));
        for step in 1..=3 {
            let px = start.x + (end.x - start.x) * step / 3;
            let (x, y) = self.normalized(POINT { x: px, y: start.y });
            self.send(RemoteDesktopInputEvent::MouseMove { x, y });
            if target == self.hwnd {
                self.pump(target, &mut seen, Duration::from_millis(400), |r| {
                    r.drag_x.contains(&(px - self.rect.left))
                });
            }
        }
        // An up with a position would send its own move, masking missing drag events.
        self.send(RemoteDesktopInputEvent::MouseButton {
            button: MouseButton::Left,
            action: MouseButtonAction::Up,
            x: None,
            y: None,
            modifiers: vec![],
            clicks: None,
        });
        self.finish(target, seen, 4)
    }

    fn receive(&self, target: HWND, seen: &mut Received, count: usize) {
        self.pump(target, seen, Duration::from_secs(2), |r| {
            r.buttons.len() >= count
        });
    }

    fn finish(&self, target: HWND, mut seen: Received, count: usize) -> Received {
        self.receive(target, &mut seen, count);
        // Also catch any extra presses while waiting for Windows' click history to expire.
        self.pump(target, &mut seen, self.gap, |_| false);
        let mut cursor = POINT::default();
        unsafe { GetCursorPos(&mut cursor) }.unwrap();
        seen.cursor = (cursor.x, cursor.y);
        if target == self.edit {
            let sel = unsafe { SendMessageW(target, EM_GETSEL, WPARAM(0), LPARAM(0)) }.0 as usize;
            seen.selection = Some((sel & 0xffff, (sel >> 16) & 0xffff));
        }
        seen
    }
}

#[test]
fn live_windows_clicks() {
    use MouseButton::{Left, Right};
    use MouseButtonAction::{Click, DoubleClick, Down, Up};

    for (name, value) in [
        ("KETTU_RD_LIVE_CLICKS", "1"),
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "github-hosted"),
    ] {
        if std::env::var(name).as_deref() != Ok(value) {
            println!("SKIP live Windows clicks (requires an opted-in hosted runner)");
            return;
        }
    }
    assert_ne!(
        windows_saver::session_locked(),
        Some(true),
        "Windows is locked, the click window cannot receive input"
    );
    let w = unsafe { Window::open() };
    let width = w.rect.right - w.rect.left;
    let center = width / 2;
    let p = w.point(w.hwnd, center);
    let max_offset = unsafe { GetSystemMetrics(SM_CXDOUBLECLK) } / 2 + 2;
    println!(
        "Display width {width}, reset gap {:?}, max offset {max_offset}",
        w.gap
    );

    let single = ["down", "up"];
    let double = ["down", "up", "double", "up"];
    let singles = ["down", "up", "down", "up"];
    let triple = ["down", "up", "double", "up", "down", "up"];
    let mut failures = Vec::new();
    let mut check = |label: &str, seen: &Received, expected: &[&str], extra: bool| {
        println!("{label}: {seen:?}");
        if !seen
            .buttons
            .iter()
            .map(|b| b.0)
            .eq(expected.iter().copied())
            || !extra
        {
            failures.push(label.to_owned());
        }
    };
    let receive = |count| w.finish(w.hwnd, Received::default(), count);

    w.click(p, 1);
    w.click(p, 2);
    check("click 1,2", &receive(4), &double, true);

    let mut first = Received::default();
    w.click(p, 1);
    w.receive(w.hwnd, &mut first, 2);
    w.pump(w.hwnd, &mut first, w.gap, |_| false);
    let single_first = first.buttons.iter().map(|b| b.0).eq(single);
    w.click(p, 2);
    check(
        "click 1, late click 2",
        &w.finish(w.hwnd, first, 6),
        &["down", "up", "down", "up", "double", "up"],
        single_first,
    );

    for (label, x, dx) in [
        ("click 1,1 same", center, 0),
        ("click 1,1 nearby", center, 1),
        ("click 1,1 left edge", 0, 0),
        ("click 1,1 right edge", width - 1, 0),
    ] {
        let target = w.point(w.hwnd, x + dx);
        w.click(w.point(w.hwnd, x), 1);
        w.click(target, 1);
        let seen = receive(4);
        let close = seen.buttons.len() == 4
            && seen.buttons.iter().all(|&(_, px)| (0..width).contains(&px))
            && seen.buttons[0].1 == x
            && (seen.buttons[2].1 - x).abs() <= max_offset
            && seen.cursor == (target.x, target.y);
        check(label, &seen, &singles, close);
    }

    let seen = w.drag(w.hwnd, p, w.point(w.hwnd, center + 60));
    check(
        "click 1, down 1, drag, up",
        &seen,
        &singles,
        seen.drag_x.iter().any(|&x| x > center + max_offset),
    );

    for n in [3, 1] {
        w.click(p, 1);
        w.click(p, 2);
        w.click(p, n);
        check(&format!("click 1,2,{n}"), &receive(6), &triple, true);
    }

    w.click(p, 1);
    w.button(p, Right, Click, Some(1));
    check(
        "left 1, right 1",
        &receive(4),
        &["down", "up", "right-down", "right-up"],
        true,
    );

    w.button(p, Left, DoubleClick, None);
    check("doubleClick", &receive(4), &double, true);

    for action in [Down, Up, Down, Up] {
        w.button(p, Left, action, None);
    }
    check("legacy down, up, down, up", &receive(4), &double, true);

    // "one two three": double-click the last word to avoid a trailing space.
    let edit = |count| w.finish(w.edit, Received::default(), count);
    let word = w.point(w.edit, 10);
    w.click(word, 1);
    let seen = edit(2);
    check(
        "EDIT click 1",
        &seen,
        &single,
        seen.selection == Some((10, 10)),
    );

    w.click(word, 1);
    w.click(word, 2);
    let seen = edit(4);
    check(
        "EDIT click 1,2",
        &seen,
        &double,
        seen.selection == Some((8, 13)),
    );

    // The shifted press may move the anchor one character within "two".
    let seen = w.drag(w.edit, w.point(w.edit, 5), word);
    check(
        "EDIT click 1, down 1, drag, up",
        &seen,
        &singles,
        matches!(seen.selection, Some((5..=6, 10))),
    );

    assert!(
        failures.is_empty(),
        "unexpected Windows input: {failures:?}"
    );
}
