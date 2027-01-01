//! Send viewer input to AppKit in another process, with its own main event loop.
use super::{InputResult, MacOsBackend, PlatformBackend};
use rd_protocol::{MouseButton, MouseButtonAction, RemoteDesktopInputEvent};
use serde::Deserialize;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[derive(Deserialize)]
struct Targets {
    ready: bool,
    display: u32,
    text: [f64; 2],
    drag: [f64; 2],
    table: [f64; 2],
}

#[derive(Debug, Deserialize)]
struct Received {
    event: String,
    view: String,
    count: u8,
    start: i64,
    length: i64,
}

struct ClickWindow(Child);

impl Drop for ClickWindow {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn button(
    [x, y]: [f64; 2],
    action: MouseButtonAction,
    clicks: Option<u8>,
) -> RemoteDesktopInputEvent {
    RemoteDesktopInputEvent::MouseButton {
        button: MouseButton::Left,
        action,
        x: Some(x),
        y: Some(y),
        modifiers: vec![],
        clicks,
    }
}

enum Expected {
    Text(Option<(i64, i64)>),
    Table(usize),
}

#[test]
fn live_macos_clicks() {
    use Expected::{Table, Text};
    use MouseButtonAction::{Click, DoubleClick, Down, Up};

    for (name, value) in [
        ("KETTU_RD_LIVE_CLICKS", "1"),
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "github-hosted"),
    ] {
        if std::env::var(name).as_deref() != Ok(value) {
            println!("SKIP live macOS clicks (requires an opted-in hosted runner)");
            return;
        }
    }
    let backend = MacOsBackend::new();
    if !backend.probe_permissions().accessibility {
        println!("::warning::SKIP live macOS clicks (no Accessibility permission to post input)");
        return;
    }
    assert!(
        !backend.lock_confirmed(),
        "macOS is locked, the click window cannot receive input"
    );

    let mut window = ClickWindow(
        Command::new(std::env::var_os("KETTU_RD_CLICK_WINDOW").unwrap())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the AppKit click window"),
    );
    let stdout = window.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let ready = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("window ready");
    let targets: Targets = serde_json::from_str(&ready).unwrap();
    assert!(targets.ready);
    for point in [targets.text, targets.drag, targets.table] {
        assert!(point.iter().all(|v| (0.0..=1.0).contains(v)), "{ready}");
    }

    let mut failures = Vec::new();
    let mut check = |label: &'static str,
                     input: &[RemoteDesktopInputEvent],
                     counts: &[u8],
                     expected: Expected| {
        for event in input {
            let result = backend.inject_input(targets.display, event, false, false);
            assert!(matches!(result, InputResult::Ok(_)), "{label}: {result:?}");
        }

        // Each up is printed after AppKit finishes tracking, including its doubleAction.
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut received = Vec::new();
        let mut releases = 0;
        while releases < counts.len() && Instant::now() < deadline {
            let Ok(line) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            else {
                break;
            };
            let event: Received = serde_json::from_str(&line).unwrap();
            if event.event == "up" {
                releases += 1;
            }
            received.push(event);
        }
        println!("{label}: {received:?}");

        let (view, selection, actions) = match expected {
            Text(range) => ("text", range, 0),
            Table(n) => ("table", None, n),
        };
        let buttons = received
            .iter()
            .filter(|e| e.event != "double")
            .map(|e| (e.event.as_str(), e.count));
        let pairs = counts.iter().flat_map(|&n| [("down", n), ("up", n)]);
        let selected = received.last().map(|e| (e.start, e.length));
        if !received.iter().all(|e| e.view == view)
            || !buttons.eq(pairs)
            || received.iter().filter(|e| e.event == "double").count() != actions
            || (selection.is_some() && selection != selected)
        {
            failures.push(label);
        }
    };

    // "one testing three\nfour five six", from insertion point 6 to 9 inside "testing".
    let text = |action, clicks| button(targets.text, action, clicks);
    let click = |n| text(Click, Some(n));
    let caret = Some((6, 0));
    let word = Some((4, 7));
    check("text click 1", &[click(1)], &[1], Text(caret));
    check("text click 1,2", &[click(1), click(2)], &[1, 2], Text(word));
    check(
        "text click 1,2,3",
        &[click(1), click(2), click(3)],
        &[1, 2, 3],
        Text(Some((0, 18))),
    );
    check(
        "text click 1,1",
        &[click(1), click(1)],
        &[1, 1],
        Text(caret),
    );
    let [x, y] = targets.drag;
    check(
        "text click 1, down 1, drag, up",
        &[
            click(1),
            text(Down, Some(1)),
            RemoteDesktopInputEvent::MouseMove { x, y },
            button(targets.drag, Up, None),
        ],
        &[1, 1],
        Text(Some((6, 3))),
    );
    check(
        "text down 2, unnumbered up",
        &[text(Down, Some(2)), text(Up, None)],
        &[2],
        Text(None),
    );
    check(
        "text doubleClick",
        &[text(DoubleClick, None)],
        &[1, 2],
        Text(word),
    );

    let table = |action, clicks| button(targets.table, action, clicks);
    check(
        "table legacy down, up, down, up, doubleClick",
        &[
            table(Down, None),
            table(Up, None),
            table(Down, None),
            table(Up, None),
            table(DoubleClick, None),
        ],
        &[1, 1, 1, 2],
        Table(1),
    );
    let click = |n| table(Click, Some(n));
    check("table click 1,2", &[click(1), click(2)], &[1, 2], Table(1));
    check("table click 1,1", &[click(1), click(1)], &[1, 1], Table(0));

    drop(window.0.stdin.take());
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2)),
        Err(mpsc::RecvTimeoutError::Disconnected),
        "unexpected trailing event or window still running"
    );
    assert!(window.0.wait().unwrap().success());
    assert!(failures.is_empty(), "unexpected AppKit input: {failures:?}");
}
