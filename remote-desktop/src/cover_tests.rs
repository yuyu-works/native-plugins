//! Exercise the same host loop as stdin, including its EOF path. Never talk to the OS.
use super::*;
use platform::synthetic::SyntheticTestBackend;
use std::sync::Arc;

async fn run(messages: &[&str], lock_delay: Duration) -> Vec<&'static str> {
    run_with_partial(messages, lock_delay, None).await
}

async fn run_with_partial(
    messages: &[&str],
    lock_delay: Duration,
    partial: Option<usize>,
) -> Vec<&'static str> {
    let mut backend = SyntheticTestBackend::new();
    backend.partial_cover = partial;
    let backend = Arc::new(backend);
    *backend.lock_delay.lock().unwrap() = lock_delay;
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    for message in messages {
        tx.send(serde_json::from_str(message).unwrap())
            .await
            .unwrap();
    }
    drop(tx);
    tokio::time::timeout(
        Duration::from_millis(500),
        run_host(
            backend.clone(),
            rx,
            Arc::default(),
            Duration::from_millis(30),
        ),
    )
    .await
    .expect("must not wait indefinitely for the lock");
    let calls = backend.cover_calls.lock().unwrap().clone();
    calls
}

const PROTECTED: &str = r#"{"type":"rd.cover","id":1,"on":true,"lockIfHostGone":true}"#;
const PREVIEW: &str = r#"{"type":"rd.cover","id":2,"on":true,"lockIfHostGone":false}"#;
const OFF: &str = r#"{"type":"rd.cover","id":3,"on":false}"#;
const QUIT: &str = r#"{"type":"quit"}"#;

#[tokio::test]
async fn eof_and_quit_lock_before_removing_the_cover() {
    for input in [&[PROTECTED][..], &[PROTECTED, QUIT][..]] {
        assert_eq!(
            run(input, Duration::ZERO).await,
            ["cover", "lock", "locked", "uncover"]
        );
    }
}

#[tokio::test]
async fn shutdown_honors_a_cover_queued_during_removal() {
    for input in [&[OFF, PROTECTED][..], &[OFF, PROTECTED, QUIT][..]] {
        assert_eq!(
            run(input, Duration::ZERO).await,
            ["uncover", "cover", "lock", "locked", "uncover"]
        );
    }
}

#[tokio::test]
async fn lock_timeout_still_releases_the_desktop() {
    assert_eq!(
        run(&[PROTECTED], Duration::from_millis(250)).await,
        ["cover", "lock", "uncover"]
    );
}

#[tokio::test]
async fn no_lock_after_preview_explicit_removal_or_no_request() {
    assert!(run(&[], Duration::ZERO).await.is_empty());
    assert_eq!(run(&[PREVIEW], Duration::ZERO).await, ["cover", "uncover"]);
    assert_eq!(
        run(&[PROTECTED, OFF], Duration::ZERO).await,
        ["cover", "uncover"]
    );
    assert_eq!(
        run(&[PROTECTED, PREVIEW], Duration::ZERO).await,
        ["cover", "cover", "uncover"]
    );
}

// Use a child to observe actual stdio replies. Only the second probe releases the first removal.
#[test]
fn probe_during_removal_preserves_cover_order() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const CHILD: &str = "RD_TEST_COVER_ORDER";
    if std::env::var_os(CHILD).is_some() {
        let mut backend = SyntheticTestBackend::new();
        backend.before_call = Some(|call| {
            static PROBES: AtomicUsize = AtomicUsize::new(0);
            static REMOVING: AtomicBool = AtomicBool::new(false);
            match call {
                "list" => {
                    if REMOVING.load(Ordering::SeqCst) {
                        PROBES.fetch_add(1, Ordering::SeqCst);
                    }
                }
                "uncover" if !REMOVING.swap(true, Ordering::SeqCst) => {
                    println!("removing");
                    let start = Instant::now();
                    while PROBES.load(Ordering::SeqCst) < 2 {
                        if start.elapsed() > Duration::from_secs(3) {
                            std::process::exit(1);
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    println!("removed");
                }
                _ => println!("{call}"),
            }
        });
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_stdio(Arc::new(backend), Duration::from_secs(5)));
        return;
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cover_tests::probe_during_removal_preserves_cover_order",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap())
        .lines()
        .map(Result::unwrap);
    writeln!(input, "{PROTECTED}\n{OFF}").unwrap();
    assert!(lines.any(|line| line.ends_with("removing")));
    let probe = r#"{"type":"rd.probe","id":4}"#;
    writeln!(input, "{PREVIEW}\n{OFF}\n{probe}").unwrap();
    let reply: serde_json::Value =
        serde_json::from_str(&lines.next().expect("probe blocked")).unwrap();
    assert_eq!(reply["type"], "rd.probe.result");
    assert_eq!(reply["id"], 4);
    writeln!(input, "{probe}").unwrap();
    drop(input);
    let events: Vec<_> = lines
        .filter_map(|line| {
            if let Ok(reply) = serde_json::from_str::<serde_json::Value>(&line) {
                (reply["type"] == "rd.cover.result").then(|| reply["id"].to_string())
            } else {
                matches!(line.as_str(), "removed" | "cover" | "uncover").then_some(line)
            }
        })
        .collect();
    assert!(child.wait().unwrap().success());
    assert_eq!(events, ["removed", "3", "cover", "2", "uncover", "3"]);
}

// The child runs the real stdin and signal listeners with a fake, blocked platform.
// Only the emergency exit can return success. Never send a signal to the test runner.
#[cfg(any(target_os = "macos", target_os = "windows"))]
#[test]
fn stalled_platform_exit() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const STALL: &str = "RD_TEST_STALL";
    if std::env::var_os(STALL).is_some() {
        let mut backend = SyntheticTestBackend::new();
        backend.before_call = Some(|call| {
            static LISTS: AtomicUsize = AtomicUsize::new(0);
            // Skip startup and the synthetic cover's display lookup.
            if call == "list" && LISTS.fetch_add(1, Ordering::Relaxed) < 2 {
                return;
            }
            if call == std::env::var(STALL).unwrap() {
                println!("blocked");
                std::thread::sleep(Duration::from_secs(1));
                std::process::exit(1);
            }
        });
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_stdio(Arc::new(backend), Duration::from_millis(100)));
        panic!("unexpected graceful exit");
    }

    let mut failures = vec![];
    for (call, extra) in [
        ("cover", ""),
        ("uncover", OFF),
        ("list", r#"{"type":"rd.probe","id":4}"#),
    ] {
        for exit in [
            "quit",
            "eof",
            #[cfg(target_os = "macos")]
            "term",
        ] {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cover_tests::stalled_platform_exit",
                    "--nocapture",
                ])
                .env(STALL, call)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut input = child.stdin.take().unwrap();
            writeln!(input, "{PROTECTED}\n{extra}").unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            assert!(lines.any(|line| line.unwrap().ends_with("blocked")));
            let start = std::time::Instant::now();
            match exit {
                "quit" => writeln!(input, "{QUIT}").unwrap(),
                "eof" => drop(input),
                _ => assert!(Command::new("/bin/kill")
                    .arg("-TERM")
                    .arg(child.id().to_string())
                    .status()
                    .unwrap()
                    .success()),
            }
            let status = child.wait().unwrap();
            if !status.success() || start.elapsed() >= Duration::from_millis(750) {
                failures.push((call, exit));
            }
        }
    }
    assert!(failures.is_empty(), "missed emergency exits: {failures:?}");
}

#[tokio::test]
async fn failed_replacement_preserves_lock_policy() {
    assert_eq!(
        run_with_partial(&[PROTECTED, PREVIEW], Duration::ZERO, Some(2)).await,
        ["cover", "cover", "lock", "locked", "uncover"]
    );
    assert_eq!(
        run_with_partial(&[PREVIEW, PROTECTED], Duration::ZERO, Some(2)).await,
        ["cover", "cover", "uncover"]
    );
}

#[tokio::test]
async fn first_partial_cover_uses_its_own_policy() {
    assert_eq!(
        run_with_partial(&[PROTECTED], Duration::ZERO, Some(1)).await,
        ["cover", "lock", "locked", "uncover"]
    );
}

#[tokio::test]
async fn first_partial_cover_forwards_recovery() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};

    const CHILD: &str = "RD_TEST_COVER_RECOVERY";
    if std::env::var_os(CHILD).is_some() {
        let mut backend = SyntheticTestBackend::new();
        backend.partial_cover = Some(1);
        backend.cover_recovery = Some(rd_protocol::stdio::CoverState {
            ok: true,
            displays: vec![1, 2],
            input_blocked: true,
        });
        let backend = Arc::new(backend);
        let timeout = Duration::from_secs(5);
        if tokio::time::timeout(timeout, run_stdio(backend.clone(), timeout))
            .await
            .is_err()
        {
            // The parent keeps stdin open until it sees the recovery.
            std::process::exit(1);
        }
        assert_eq!(
            *backend.cover_calls.lock().unwrap(),
            ["cover", "lock", "locked", "uncover"]
        );
        return;
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "cover_tests::first_partial_cover_forwards_recovery",
            "--nocapture",
        ])
        .env(CHILD, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(child.stdin.as_mut().unwrap(), "{PROTECTED}").unwrap();
    let replies: Vec<serde_json::Value> = BufReader::new(child.stdout.as_mut().unwrap())
        .lines()
        .map(Result::unwrap)
        .filter_map(|line| serde_json::from_str(&line[line.find('{')?..]).ok())
        .take(2)
        .collect();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    assert_eq!(replies.len(), 2);
    assert_eq!(replies[0]["type"], "rd.cover.result");
    assert_eq!(replies[0]["ok"], false);
    assert_eq!(replies[0]["displays"], serde_json::json!([1]));
    assert_eq!(replies[1]["type"], "rd.cover.state");
    assert_eq!(replies[1]["ok"], true);
    assert_eq!(replies[1]["displays"], serde_json::json!([1, 2]));
}

#[cfg(not(target_os = "windows"))]
#[test]
fn late_lock_exit() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    const CASE: &str = "RD_TEST_LATE_LOCK";
    if let Ok(case) = std::env::var(CASE) {
        let mut backend = SyntheticTestBackend::new();
        backend.lock_confirmed = case != "unconfirmed";
        *backend.lock_delay.lock().unwrap() =
            Duration::from_millis(if case == "timeout" { 1700 } else { 200 });
        backend.before_call = Some(|call| {
            if call == "uncover" {
                println!("removing");
                let stalled = std::env::var(CASE).unwrap() == "stalled";
                std::thread::sleep(Duration::from_millis(if stalled { 4600 } else { 2600 }));
            }
        });
        let backend = Arc::new(backend);
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap()
            .block_on(run_stdio(backend.clone(), Duration::from_millis(2300)));
        assert_eq!(
            *backend.cover_calls.lock().unwrap(),
            ["cover", "lock", "locked", "uncover"]
        );
        println!("removed");
        return;
    }

    let run_case = |case: &str| {
        let start = Instant::now();
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "cover_tests::late_lock_exit", "--nocapture"])
            .env(CASE, case)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{PROTECTED}\n{QUIT}").unwrap();
        let output = child.wait_with_output().unwrap();
        let elapsed = start.elapsed();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            output.status.success() && stdout.contains("removing"),
            "{stdout}"
        );
        assert_eq!(stdout.contains("removed"), case == "confirmed", "{case}");
        let expected = match case {
            "confirmed" => 2800..3800,
            "stalled" => 3800..4700,
            _ => 2300..3700,
        };
        assert!(
            expected.contains(&elapsed.as_millis()),
            "{case}: {elapsed:?}"
        );
    };

    std::thread::scope(|scope| {
        for case in ["confirmed", "unconfirmed", "timeout", "stalled"] {
            scope.spawn(move || run_case(case));
        }
    });
}
