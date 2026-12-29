//! Destructive desktop tests are opt-in, on a disposable hosted Windows runner only.
use super::*;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc as channel;
use std::thread;
use windows::core::w;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::WindowsAndMessaging::*;

fn input_pair() {
    let (down, up) = mouse_button_inputs(MouseButton::Left);
    let events = [
        key_input(0x77, 0, KEYBD_EVENT_FLAGS(0)),
        key_input(0x77, 0, KEYEVENTF_KEYUP),
        down,
        up,
    ];
    assert_eq!(unsafe { SendInput(&events, size_of::<INPUT>() as i32) }, 4);
}

fn child() {
    let backend = WindowsBackend::new();
    let (tx, mut rx) = mpsc::unbounded_channel();
    thread::spawn(move || {
        while let Some(event) = rx.blocking_recv() {
            if let rd_protocol::PluginStdioMessage::RdCoverState { state } = event {
                println!(
                    "state {} {} {}",
                    state.ok,
                    state.displays.len(),
                    state.input_blocked
                );
            }
        }
    });
    backend.subscribe_cover_events(tx);
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        match line.as_str() {
            "drop-keyboard" => {
                cover::input::DROP_KEYBOARD.store(true, Ordering::Release);
                let start = Instant::now();
                while cover::input::DROP_KEYBOARD.load(Ordering::Acquire) {
                    assert!(start.elapsed() < Duration::from_secs(1));
                    thread::sleep(Duration::from_millis(5));
                }
                thread::spawn(|| {
                    let start = Instant::now();
                    let mut dx = 1;
                    while start.elapsed() < Duration::from_secs(2) {
                        send_inputs(&[mouse_input(dx, 0, 0, MOUSEEVENTF_MOVE)]);
                        dx = -dx;
                        thread::sleep(Duration::from_millis(10));
                    }
                });
            }
            "fail-keyboard" | "restore-keyboard" => {
                cover::input::FAIL_KEYBOARD.store(line == "fail-keyboard", Ordering::Release);
            }
            "drag" | "release" => {
                use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
                let (down, up) = mouse_button_inputs(MouseButton::Left);
                let held = line == "drag";
                send_inputs(&[if held { down } else { up }]);
                let start = Instant::now();
                while (unsafe { GetAsyncKeyState(1) } < 0) != held {
                    assert!(
                        start.elapsed() < Duration::from_secs(1),
                        "viewer button state"
                    );
                    thread::sleep(Duration::from_millis(5));
                }
                assert_eq!(VIEWER_KEYS.lock().unwrap()[1] & 1 != 0, held);
                if !held {
                    assert!(!cover::input::LOCAL_DRAG.load(Ordering::Acquire));
                }
            }
            "send" => {
                input_pair();
                for _ in 0..50 {
                    if cover::input::VIEWER_CLICK.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(10));
                }
                assert!(
                    cover::input::VIEWER_CLICK.load(Ordering::Relaxed),
                    "mouse hook did not recognize viewer tag"
                );
            }
            "off" => assert!(backend.uncover_screen().state.ok),
            _ => {
                let req = serde_json::from_str(&line).unwrap();
                let result = backend.cover_screen(&req);
                assert!(result.state.ok && result.state.input_blocked);
                assert!(!cover::input::LOCAL_DRAG.load(Ordering::Acquire));
                assert_eq!(result.image_failed, line.contains("missing"));
                assert_eq!(result.state.displays.len(), backend.list_displays().len());
            }
        }
        println!("done");
    }
}

struct Helper(Child);
impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn bmp(name: &str, color: [u8; 4]) -> String {
    let path = std::env::temp_dir().join(format!("rd-{name}.bmp"));
    let mut bytes = vec![0; 54];
    bytes[0..2].copy_from_slice(b"BM");
    for (at, v) in [
        (2, 58u32),
        (10, 54),
        (14, 40),
        (18, 1),
        (22, 1),
        (26, 0x00200001),
        (34, 4),
    ] {
        bytes[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }
    bytes.extend(color);
    std::fs::write(&path, bytes).unwrap();
    path.to_str().unwrap().to_owned()
}

struct Scene {
    hwnd: HWND,
    dup: Option<DxgiDupSession>,
    blue: bool,
    pulse: bool,
    input: [usize; 2],
}

impl Scene {
    unsafe fn pump_input(&mut self) {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.hwnd == self.hwnd {
                match msg.message {
                    WM_KEYDOWN => self.input[0] += 1,
                    WM_LBUTTONDOWN => self.input[1] += 1,
                    _ => {}
                }
            }
            DispatchMessageW(&msg);
        }
    }

    unsafe fn tick(&mut self, checking: bool) -> bool {
        self.pump_input();
        self.pulse = !self.pulse;
        let shade = if self.pulse { 255 } else { 220 };
        let brush = CreateSolidBrush(COLORREF(if self.blue { shade << 16 } else { shade << 8 }));
        let dc = GetDC(self.hwnd);
        let mut rect = RECT::default();
        GetClientRect(self.hwnd, &mut rect).unwrap();
        FillRect(dc, &rect, brush);
        let _ = ReleaseDC(self.hwnd, dc);
        let _ = DeleteObject(brush);
        let _ = GdiFlush();
        let Some(dup) = &mut self.dup else {
            thread::sleep(Duration::from_millis(12));
            return true;
        };
        let Some(frame) = dup
            .capture_once(30, 640, 400, capture_clock_us(), Instant::now())
            .unwrap()
            .frame
        else {
            return false;
        };
        frame
            .with_bgra(|data, stride| {
                let i = frame.height as usize / 2 * stride + frame.width as usize / 2 * 4;
                let [b, g, r] = [data[i], data[i + 1], data[i + 2]];
                let valid = r < 40 && b.max(g) > 170;
                assert!(
                    !checking || valid,
                    "cover, black or unexpected pixels in desktop duplication"
                );
                valid && (b > g) == self.blue
            })
            .unwrap()
    }

    unsafe fn settle(&mut self, checking: bool) {
        let until = Instant::now() + Duration::from_secs(4);
        let mut matched = 0;
        while matched < 3 {
            assert!(Instant::now() < until, "desktop stopped updating");
            matched += self.tick(checking) as usize;
        }
    }
}

unsafe fn check_panels(pid: u32, foreground: HWND) {
    assert_eq!(GetForegroundWindow(), foreground);
    let mut expected = enumerate_dxgi_displays();
    for hwnd in cover::windows_in_order() {
        let mut owner = 0;
        GetWindowThreadProcessId(hwnd, Some(&mut owner));
        if owner != pid || !IsWindowVisible(hwnd).as_bool() {
            continue;
        }
        let style = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
        assert!(style.contains(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TRANSPARENT | WS_EX_LAYERED
        ));
        assert!(!style.contains(WS_EX_APPWINDOW));
        let mut opacity = 0;
        GetLayeredWindowAttributes(hwnd, None, Some(&mut opacity), None).unwrap();
        assert_eq!(opacity, 255);
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect).unwrap();
        expected.remove(
            expected
                .iter()
                .position(|d| d.rect == rect)
                .expect("unexpected panel bounds"),
        );
    }
    assert!(expected.is_empty());
}

#[test]
fn live_windows_cover() {
    for (name, value) in [
        ("KETTU_RD_LIVE_COVER", "1"),
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "github-hosted"),
    ] {
        if std::env::var(name).as_deref() != Ok(value) {
            println!("SKIP live Windows cover (requires an opted-in hosted runner)");
            return;
        }
    }
    if std::env::var_os("RD_COVER_CHILD").is_some() {
        child();
        return;
    }
    unsafe {
        run();
    }
}

unsafe fn run() {
    let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    let displays = enumerate_dxgi_displays();
    let Some(d) = displays.first() else {
        println!("::warning::SKIP live Windows cover: no attached desktop");
        return;
    };
    let dup = match DxgiDupSession::open(d.info.id, false) {
        Ok(dup) => Some(dup),
        Err(err) => {
            println!("::warning::SKIP desktop duplication, fades and restart: {err}");
            None
        }
    };
    let x = (d.rect.left + d.rect.right) / 2;
    let y = (d.rect.top + d.rect.bottom) / 2;
    unsafe extern "system" fn scene_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
        DefWindowProcW(hwnd, msg, w, l)
    }
    let instance = windows::Win32::System::LibraryLoader::GetModuleHandleW(None).unwrap();
    let name = w!("RemoteDesktopCoverScene");
    assert_ne!(
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(scene_proc),
            lpszClassName: name,
            hInstance: instance.into(),
            ..Default::default()
        }),
        0
    );
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(0),
        name,
        w!("RD test"),
        WS_POPUP | WS_VISIBLE,
        x - 160,
        y - 120,
        320,
        240,
        None,
        None,
        instance,
        None,
    )
    .unwrap();
    let _ = SetForegroundWindow(hwnd);
    SetCursorPos(x + 60, y + 40).unwrap();
    let mut scene = Scene {
        hwnd,
        dup,
        blue: false,
        pulse: false,
        input: [0; 2],
    };
    scene.settle(false);
    assert_eq!(GetForegroundWindow(), hwnd);
    input_pair();
    scene.settle(true);
    assert_eq!(
        scene.input,
        [1, 1],
        "test window must receive baseline input"
    );
    let mut helper = Helper(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--nocapture",
                "--exact",
                "platform::windows::live::live_windows_cover",
            ])
            .env("RD_COVER_CHILD", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let pid = helper.0.id();
    let stdout = helper.0.stdout.take().unwrap();
    let (tx, rx) = channel::channel();
    let (updates, states) = channel::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if line.starts_with("state ") {
                let _ = updates.send(line);
                continue;
            }
            if line.ends_with("done") && tx.send(()).is_err() {
                break;
            }
        }
    });
    let mut command = |scene: &mut Scene, line: &str| {
        writeln!(helper.0.stdin.as_mut().unwrap(), "{line}").unwrap();
        if line.ends_with("-keyboard") {
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
            scene.pump_input();
            return;
        }
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            scene.tick(true);
            match rx.try_recv() {
                Ok(()) => break,
                Err(channel::TryRecvError::Disconnected) => panic!("cover child stopped"),
                _ => assert!(Instant::now() < until, "cover command timed out"),
            }
        }
        scene.settle(true);
    };
    let red = bmp("red", [0, 0, 255, 255]);
    let white = bmp("white", [255; 4]);
    let image = |path: &str| {
        serde_json::json!({"on":true,"image":path,
        "passRects":[{"x":x-64,"y":d.rect.top,"width":128,"height":32}]})
        .to_string()
    };
    let reminder = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        name,
        w!("Test reminder"),
        WS_POPUP | WS_VISIBLE,
        x - 64,
        d.rect.top,
        128,
        32,
        None,
        None,
        instance,
        None,
    )
    .unwrap();
    command(&mut scene, &image(&red));
    let order = cover::windows_in_order();
    let reminder_index = order.iter().position(|h| *h == reminder).unwrap();
    let primary = order
        .iter()
        .position(|&h| {
            let mut owner = 0;
            GetWindowThreadProcessId(h, Some(&mut owner));
            let mut r = RECT::default();
            owner == pid
                && IsWindowVisible(h).as_bool()
                && GetWindowRect(h, &mut r).is_ok()
                && r == d.rect
        })
        .unwrap();
    assert!(reminder_index < primary, "cover obscured the host reminder");
    let panel = order[primary];
    let main = CreateWindowExW(
        WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        name,
        w!("Test main"),
        WS_POPUP | WS_VISIBLE,
        x - 200,
        d.rect.top,
        400,
        100,
        None,
        None,
        instance,
        None,
    )
    .unwrap();
    let raise = || {
        SetWindowPos(
            main,
            HWND_TOPMOST,
            0,
            0,
            0,
            0,
            SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
        )
        .unwrap()
    };
    let sorted = || {
        let windows = cover::windows_in_order();
        let index = |h| windows.iter().position(|&w| w == h).unwrap();
        index(reminder) < index(panel) && index(panel) < index(main)
    };
    raise();
    let start = Instant::now();
    while !sorted() {
        assert!(
            start.elapsed() < Duration::from_millis(600),
            "host main window above cover"
        );
        scene.tick(true);
    }
    while start.elapsed() < Duration::from_millis(650) {
        scene.tick(true);
    }
    assert!(states.try_iter().all(|s| s.starts_with("state true ")));
    let start = Instant::now();
    loop {
        raise();
        if let Ok(state) = states.try_recv() {
            if state.starts_with("state false ") {
                assert_eq!(state, format!("state false {} true", displays.len()));
                break;
            }
        }
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "missing obstruction state"
        );
        thread::sleep(Duration::from_millis(20));
    }
    let start = Instant::now();
    let mut recovered = false;
    while !recovered || !sorted() {
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "missing order recovery"
        );
        scene.tick(true);
        recovered |= states
            .try_iter()
            .any(|s| s == format!("state true {} true", displays.len()));
    }
    DestroyWindow(main).unwrap();
    DestroyWindow(reminder).unwrap();
    println!("Verified transient and persistent host window obstruction and recovery");
    println!("Verified host reminder above the primary cover");
    check_panels(pid, hwnd);
    scene.blue = true;
    scene.settle(true);
    command(&mut scene, &image(&white));
    if scene.dup.take().is_some() {
        scene.dup = Some(DxgiDupSession::open(d.info.id, false).unwrap());
        scene.settle(true);
    }
    command(&mut scene, "off");
    scene.blue = false;
    scene.settle(true);
    if scene.dup.is_some() {
        println!("Verified desktop duplication, changing colors, replacement, restart and removal");
    }
    let before = scene.input;
    command(&mut scene, "drag");
    assert_eq!(scene.input, [before[0], before[1] + 1]);
    command(&mut scene, &image("missing"));
    command(&mut scene, "release");
    println!("Verified viewer drag excluded from held snapshot through release");
    let baseline = scene.input;
    input_pair();
    scene.settle(true);
    assert_eq!(
        scene.input, baseline,
        "other-process input reached the desktop"
    );
    check_panels(pid, hwnd);
    let mut point = POINT::default();
    GetCursorPos(&mut point).unwrap();
    let mut bounds = RECT::default();
    GetWindowRect(hwnd, &mut bounds).unwrap();
    assert!(
        point.x >= bounds.left
            && point.x < bounds.right
            && point.y >= bounds.top
            && point.y < bounds.bottom,
        "cursor left the input test window"
    );
    command(&mut scene, "send");
    assert_eq!(
        scene.input,
        [baseline[0] + 1, baseline[1] + 1],
        "viewer input did not reach the desktop"
    );
    let probe = |scene: &mut Scene| {
        let before = scene.input[0];
        let keys = [
            key_input(0x77, 0, KEYBD_EVENT_FLAGS(0)),
            key_input(0x77, 0, KEYEVENTF_KEYUP),
        ];
        assert_eq!(SendInput(&keys, size_of::<INPUT>() as i32), 2);
        // Measure window delivery independently of desktop duplication.
        let until = Instant::now() + Duration::from_millis(60);
        while Instant::now() < until {
            scene.pump_input();
            thread::sleep(Duration::from_millis(2));
        }
        scene.pump_input();
        assert_eq!(GetForegroundWindow(), scene.hwnd);
        scene.input[0] != before
    };
    let start = Instant::now();
    command(&mut scene, "drop-keyboard");
    assert!(
        probe(&mut scene),
        "keyboard removal did not reach the test window"
    );
    while probe(&mut scene) {
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "mouse traffic masked keyboard loss"
        );
    }
    assert!(!probe(&mut scene), "keyboard interception was intermittent");
    let elapsed = start.elapsed();
    println!("Verified keyboard interception after hook removal in {elapsed:?}");
    assert!(elapsed < Duration::from_secs(2));
    command(&mut scene, "fail-keyboard");
    let wait_blocked = |scene: &mut Scene, expected: bool| {
        let start = Instant::now();
        let wanted = format!("state true {} {expected}", displays.len());
        while !states.try_iter().any(|s| s == wanted) {
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "missing hook status"
            );
            scene.pump_input();
            thread::sleep(Duration::from_millis(5));
        }
    };
    wait_blocked(&mut scene, false);
    assert!(
        !probe(&mut scene),
        "failed replacement dropped the previous keyboard hook"
    );
    command(&mut scene, "restore-keyboard");
    wait_blocked(&mut scene, true);
    assert!(!probe(&mut scene));
    println!("Verified keyboard hook recovery during viewer motion and retention on replacement failure");
    let before_kill = scene.input;
    helper.0.kill().unwrap();
    helper.0.wait().unwrap();
    input_pair();
    scene.settle(true);
    assert_eq!(
        scene.input,
        [before_kill[0] + 1, before_kill[1] + 1],
        "input failed to recover"
    );
    println!("Verified panel bounds, styles, focus, input sources and forced termination recovery");
    drop(scene);
    DestroyWindow(hwnd).unwrap();
    for file in [red, white] {
        let _ = std::fs::remove_file(file);
    }
    check_shell();
    // Last: locking the session can take away the runner's interactive desktop.
    let mut app = Helper(
        Command::new(std::env::var_os("KETTU_RD_BIN").unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdin = app.0.stdin.take().unwrap();
    writeln!(
        stdin,
        "{}",
        r#"{"type":"rd.cover","id":1,"on":true,"lockIfHostGone":true}"#
    )
    .unwrap();
    let mut line = String::new();
    let mut output = BufReader::new(app.0.stdout.take().unwrap());
    output.read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&line).unwrap()["ok"],
        true
    );
    check_resolution(app.0.id());
    let start = Instant::now();
    drop(stdin);
    while app.0.try_wait().unwrap().is_none() {
        assert!(start.elapsed() < Duration::from_millis(10500));
        thread::sleep(Duration::from_millis(20));
    }
    assert!(app.0.wait().unwrap().success());
    if windows_saver::session_locked() == Some(true) {
        println!("Verified session locked after EOF");
    } else {
        println!("::warning::Session lock unconfirmed, verify on a physical PC");
    }
}

// Only report a relative position for a visible, uncloaked surface that
// intersects the primary display. Shell composition can differ by OS build.
unsafe fn shell_order(label: &str, panel: HWND, matches: impl Fn(HWND, &str) -> bool) {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    let mut screen = RECT::default();
    GetWindowRect(panel, &mut screen).unwrap();
    let mut above = true;
    for hwnd in cover::windows_in_order() {
        if hwnd == panel {
            above = false;
            continue;
        }
        let mut rect = RECT::default();
        if !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || GetWindowRect(hwnd, &mut rect).is_err()
            || rect.right <= screen.left
            || rect.bottom <= screen.top
            || rect.left >= screen.right
            || rect.top >= screen.bottom
            || rect.right <= rect.left
            || rect.bottom <= rect.top
        {
            continue;
        }
        let mut name = [0; 128];
        let n = GetClassNameW(hwnd, &mut name).max(0) as usize;
        if !matches(hwnd, &String::from_utf16_lossy(&name[..n])) {
            continue;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&mut cloaked as *mut u32).cast(), 4).is_err()
            || cloaked != 0
        {
            continue;
        }
        println!(
            "Verified Z-order: {label} {} cover",
            if above { "above" } else { "below" }
        );
        return;
    }
    println!("::warning::SKIP {label} Z-order: no identifiable visible shell window");
}

unsafe fn check_shell() {
    let backend = WindowsBackend::new();
    let (tx, mut rx) = mpsc::unbounded_channel();
    backend.subscribe_cover_events(tx);
    let request = serde_json::from_str(
        r#"{"on":true,"clock":{"date":"Monday","time":"12:46"},"hint":"Preview"}"#,
    )
    .unwrap();
    let result = backend.cover_screen(&request);
    assert!(result.state.ok);
    let panel = cover::windows_in_order()
        .into_iter()
        .find(|&hwnd| {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            let mut r = RECT::default();
            pid == std::process::id()
                && IsWindowVisible(hwnd).as_bool()
                && GetWindowRect(hwnd, &mut r).is_ok()
                && r.left == 0
                && r.top == 0
        })
        .unwrap();
    PostMessageW(panel, WM_DISPLAYCHANGE, WPARAM(0), LPARAM(0)).unwrap();
    let until = Instant::now() + Duration::from_secs(4);
    loop {
        if let Ok(rd_protocol::PluginStdioMessage::RdCoverState { state }) = rx.try_recv() {
            assert!(state.ok);
            assert_eq!(state.displays, result.state.displays);
            break;
        }
        assert!(Instant::now() < until, "no display-change state");
        thread::sleep(Duration::from_millis(20));
    }
    println!("Verified display-change notification and stable display IDs");
    shell_order("taskbar", panel, |_, class| class == "Shell_TrayWnd");
    let shortcut = |key: Option<u16>| {
        let mut batch = vec![key_input(91, 0, KEYEVENTF_EXTENDEDKEY)];
        if let Some(vk) = key {
            batch.push(key_input(vk, 0, KEYBD_EVENT_FLAGS(0)));
            batch.push(key_input(vk, 0, KEYEVENTF_KEYUP));
        }
        batch.push(key_input(91, 0, KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP));
        send_inputs(&batch);
        thread::sleep(Duration::from_millis(1200));
    };
    let dismiss = || {
        send_inputs(&[
            key_input(27, 0, KEYBD_EVENT_FLAGS(0)),
            key_input(27, 0, KEYEVENTF_KEYUP),
        ]);
        thread::sleep(Duration::from_millis(500));
    };
    shortcut(None);
    shell_order("Start", panel, |hwnd, _| {
        windows_saver::program_of(hwnd).is_some_and(|path| {
            path.to_ascii_lowercase()
                .ends_with("\\startmenuexperiencehost.exe")
        })
    });
    dismiss();
    shortcut(Some(9));
    shell_order("Task View", panel, |_, class| {
        matches!(class, "MultitaskingViewFrame" | "TaskSwitcherWnd")
    });
    dismiss();
    shortcut(Some(0x4e));
    shell_order("Notification Center", panel, |hwnd, _| {
        hwnd == GetForegroundWindow()
            && windows_saver::program_of(hwnd).is_some_and(|path| {
                path.to_ascii_lowercase()
                    .ends_with("\\shellexperiencehost.exe")
            })
    });
    dismiss();
    assert!(backend.uncover_screen().state.ok);
}

unsafe fn check_resolution(pid: u32) {
    use windows::core::PCWSTR;
    fn mode() -> DEVMODEW {
        DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        }
    }
    let mut original = mode();
    if !EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut original).as_bool() {
        println!("::warning::SKIP resolution change: no current mode");
        return;
    }
    let mut candidate = None;
    for i in 0..1024 {
        let mut m = mode();
        if !EnumDisplaySettingsW(PCWSTR::null(), ENUM_DISPLAY_SETTINGS_MODE(i), &mut m).as_bool() {
            break;
        }
        if m.dmBitsPerPel != original.dmBitsPerPel
            || m.dmPelsWidth < 800
            || m.dmPelsHeight < 600
            || (m.dmPelsWidth, m.dmPelsHeight) == (original.dmPelsWidth, original.dmPelsHeight)
        {
            continue;
        }
        m.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT;
        if ChangeDisplaySettingsExW(PCWSTR::null(), Some(&m), None, CDS_TEST, None)
            == DISP_CHANGE_SUCCESSFUL
        {
            candidate = Some(m);
            break;
        }
    }
    let Some(candidate) = candidate else {
        println!("::warning::SKIP resolution change: no alternate mode passed CDS_TEST");
        return;
    };
    struct Restore(Option<DEVMODEW>);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Some(mode) = &self.0 {
                unsafe {
                    let _ = ChangeDisplaySettingsExW(
                        PCWSTR::null(),
                        Some(mode),
                        None,
                        CDS_TYPE(0),
                        None,
                    );
                }
            }
        }
    }
    let panel = cover::windows_in_order()
        .into_iter()
        .find(|&h| {
            let mut owner = 0;
            let mut rect = RECT::default();
            GetWindowThreadProcessId(h, Some(&mut owner));
            owner == pid
                && IsWindowVisible(h).as_bool()
                && GetWindowRect(h, &mut rect).is_ok()
                && rect.left == 0
                && rect.top == 0
        })
        .unwrap();
    let mut longest = Duration::ZERO;
    let mut change = |target: DEVMODEW| {
        let w = target.dmPelsWidth;
        let h = target.dmPelsHeight;
        let worker = thread::spawn(move || {
            ChangeDisplaySettingsExW(PCWSTR::null(), Some(&target), None, CDS_TYPE(0), None)
                == DISP_CHANGE_SUCCESSFUL
        });
        let start = Instant::now();
        let mut stable = None;
        let mut uncovered = None;
        loop {
            let mut opacity = 0;
            GetLayeredWindowAttributes(panel, None, Some(&mut opacity), None)
                .expect("original panel disappeared");
            assert!(
                IsWindowVisible(panel).as_bool() && opacity == 255,
                "panel lost opacity during mode switch"
            );
            let mut rect = RECT::default();
            GetWindowRect(panel, &mut rect).unwrap();
            let monitors = cover::monitor_bounds();
            assert!(!monitors.is_empty(), "could not sample monitor bounds");
            let full = monitors.iter().all(|&[l, t, r, b]| {
                cover::windows_in_order().into_iter().any(|hwnd| {
                    let mut owner = 0;
                    GetWindowThreadProcessId(hwnd, Some(&mut owner));
                    let mut area = RECT::default();
                    let mut alpha = 0;
                    owner == pid
                        && IsWindowVisible(hwnd).as_bool()
                        && GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), None).is_ok()
                        && alpha == 255
                        && GetWindowRect(hwnd, &mut area).is_ok()
                        && area.left <= l
                        && area.top <= t
                        && area.right >= r
                        && area.bottom >= b
                })
            });
            if !full {
                uncovered.get_or_insert_with(Instant::now);
            }
            if let Some(since) = uncovered {
                longest = longest.max(since.elapsed());
            }
            if full {
                uncovered = None;
            }
            if worker.is_finished()
                && full
                && rect
                    == (RECT {
                        left: 0,
                        top: 0,
                        right: w as i32,
                        bottom: h as i32,
                    })
            {
                if stable.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(500) {
                    break;
                }
            } else {
                stable = None;
            }
            if worker.is_finished() && start.elapsed() > Duration::from_secs(6) {
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        if !worker.join().unwrap() {
            return false;
        }
        let mut actual = mode();
        assert!(EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut actual).as_bool());
        if (actual.dmPelsWidth, actual.dmPelsHeight) != (w, h) {
            return false;
        }
        assert!(
            stable.is_some_and(|s| s.elapsed() >= Duration::from_millis(500)),
            "panel did not follow the new display bounds"
        );
        true
    };
    original.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
    let mut restore = Restore(Some(original));
    let changed = change(candidate);
    let mut actual = mode();
    if changed
        || !EnumDisplaySettingsW(PCWSTR::null(), ENUM_CURRENT_SETTINGS, &mut actual).as_bool()
        || (actual.dmPelsWidth, actual.dmPelsHeight)
            != (original.dmPelsWidth, original.dmPelsHeight)
    {
        assert!(change(original), "could not restore the original mode");
    }
    restore.0 = None;
    if changed {
        println!("Verified temporary resolution change and restoration, longest uncovered interval {:.2} ms", longest.as_secs_f64()*1000.);
        assert!(
            longest <= Duration::from_millis(150),
            "uncovered for {longest:?}"
        );
    } else {
        println!("::warning::SKIP resolution change: runner refused the alternate mode");
    }
}
