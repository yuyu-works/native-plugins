//! `yuyu-remote-desktop`: Official Tier 3 native remote desktop engine plugin for Yuyu Code.
//!
//! Talks to Yuyu Code's main host process over:
//! 1. Line-delimited stdio JSON (`kettu.handshake`, `rd.ready`, `rd.error`, `rd.state`, `rd.probe`,
//!    `rd.requestPermission`, `rd.cover`, `rd.localInput`, `rd.disconnectAll`, `quit`)
//! 2. Local `0600` Stream Bus socket (`KS` v1) carrying `rd/control`, `rd/video` and optional `rd/audio`.

mod audio;
mod capture_feed;
#[cfg(test)]
mod cover_tests;
mod cursor;
#[cfg(test)]
mod display_switch_tests;
mod encoder;
mod frame_transform;
mod input_tracker;
mod keymap;
mod mac_input;
mod mute;
mod platform;
mod screen_saver;
mod session;
mod uipi;
mod win_clicks;

use platform::create_backend;
use rd_ipc::{stdio::read_stdio_with_exit, BusEvent, StdioWriter, StreamBusClient};
use rd_protocol::{HostStdioMessage, PluginStdioMessage, PLUGIN_ID, PLUGIN_VERSION};
use session::SessionManager;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn should_use_synthetic_source() -> bool {
    let arg_flag = std::env::args().any(|a| a == "--synthetic-test-source");
    let env_flag = std::env::var("KETTU_RD_SYNTHETIC_SOURCE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    arg_flag || env_flag
}

/// The licenses of what the binary is built from, OpenH264's among them, which `--licenses` prints.
const THIRD_PARTY_NOTICES: &str = include_str!("../THIRD_PARTY_NOTICES.md");

/// How long leaving waits for blocking work. The read of stdin never ends while the host keeps it
/// open, so dropping the runtime would wait for the host.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(200);

fn main() {
    // Recovery also runs with Remote Desktop disabled. Do not start a screen
    // backend, probe permissions or accept commands in this mode.
    if std::env::var("YUYU_RD_RESTORE_ONLY").as_deref() == Ok("1") {
        mute::Worker::restore_only();
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--licenses") {
        use std::io::Write;
        // A reader that stops early, as `head`, is no error.
        let _ = std::io::stdout().write_all(THIRD_PARTY_NOTICES.as_bytes());
        return;
    }

    #[cfg(target_os = "macos")]
    {
        struct MainLoopStopGuard;
        impl Drop for MainLoopStopGuard {
            fn drop(&mut self) {
                platform::macos::stop_main_loop();
            }
        }

        // macOS ScreenCaptureKit XPC callbacks and WindowServer session require the OS main thread
        // to pump CFRunLoopGetMain(). Run Tokio on a dedicated worker runtime thread while the main
        // thread services the Cocoa/CoreFoundation runloop until async_main exits.
        platform::macos::init_main_thread();
        let worker = std::thread::Builder::new()
            .name("yuyu-rd-runtime".into())
            .spawn(|| {
                let _stop_guard = MainLoopStopGuard;
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .build()
                    .expect("failed to build Tokio runtime");
                rt.block_on(async_main());
                rt.shutdown_timeout(SHUTDOWN_TIMEOUT);
            })
            .expect("failed to spawn Tokio runtime thread");

        platform::macos::run_main_loop();
        let _ = worker.join();
    }

    #[cfg(not(target_os = "macos"))]
    {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("failed to build Tokio runtime");
        rt.block_on(async_main());
        rt.shutdown_timeout(SHUTDOWN_TIMEOUT);
    }
}

async fn async_main() {
    let synthetic = should_use_synthetic_source();
    let backend = create_backend(synthetic);
    run_stdio(backend, Duration::from_secs(10)).await;
}

// EOF can arrive before the loop processes its first queued cover. Remember both
// events, and never hold this mutex across a platform call.
#[derive(Default)]
struct CoverExit {
    started: Option<Instant>,
    #[cfg(any(test, target_os = "macos", target_os = "windows"))]
    timeout: Option<Duration>,
    #[cfg(any(test, target_os = "macos", target_os = "windows"))]
    armed: bool,
    #[cfg(any(target_os = "macos", all(test, not(target_os = "windows"))))]
    confirmed: Arc<std::sync::atomic::AtomicBool>,
}

impl CoverExit {
    fn begin(&mut self) -> Instant {
        let start = *self.started.get_or_insert_with(Instant::now);
        #[cfg(any(test, target_os = "macos", target_os = "windows"))]
        if let Some(timeout) = self.timeout.take_if(|_| self.armed) {
            #[cfg(any(target_os = "macos", all(test, not(target_os = "windows"))))]
            let confirmed = self.confirmed.clone();
            std::thread::spawn(move || {
                std::thread::sleep(timeout.saturating_sub(start.elapsed()));
                // A single watchdog owns both deadlines. Leave half a second before
                // the host kills the helper at 12 seconds, even after a late lock.
                #[cfg(any(target_os = "macos", all(test, not(target_os = "windows"))))]
                if confirmed.load(std::sync::atomic::Ordering::Acquire) {
                    let extended = timeout + Duration::from_millis(1500);
                    std::thread::sleep(extended.saturating_sub(start.elapsed()));
                }
                #[cfg(all(test, not(any(target_os = "macos", target_os = "windows"))))]
                std::process::exit(0);
                #[cfg(target_os = "macos")]
                unsafe {
                    macos_emergency_exit(0)
                }
                #[cfg(target_os = "windows")]
                unsafe {
                    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
                    let _ = TerminateProcess(GetCurrentProcess(), 0);
                }
            });
        }
        start
    }

    #[cfg(any(test, target_os = "macos", target_os = "windows"))]
    fn arm(&mut self) {
        self.armed = true;
        if self.started.is_some() {
            self.begin();
        }
    }
}

async fn run_stdio(backend: Arc<dyn platform::PlatformBackend>, timeout: Duration) {
    let exit = Arc::new(Mutex::new(CoverExit {
        #[cfg(any(test, target_os = "macos", target_os = "windows"))]
        timeout: Some(timeout),
        ..Default::default()
    }));
    let reader = exit.clone();
    let rx = read_stdio_with_exit(move || {
        reader.lock().unwrap().begin();
    });
    // macOS reserves a second for panel removal. Windows keeps retrying
    // until the hard deadline unless the session lock is confirmed.
    run_host(
        backend,
        rx,
        exit,
        if cfg!(target_os = "windows") {
            timeout
        } else {
            timeout.saturating_sub(Duration::from_secs(1))
        },
    )
    .await;
}

async fn run_host(
    backend: Arc<dyn platform::PlatformBackend>,
    mut stdio_rx: tokio::sync::mpsc::Receiver<HostStdioMessage>,
    exit: Arc<Mutex<CoverExit>>,
    lock_budget: Duration,
) {
    let writer = StdioWriter::new();
    let mute = mute::Worker::start(writer.clone());
    #[cfg(target_os = "windows")]
    let cover_supported = platform::windows::cover_supported();
    #[cfg(not(target_os = "windows"))]
    let cover_supported = cfg!(target_os = "macos");
    // None means no cover. A preview is Some(false).
    let mut lock_on_exit = None;
    // Only one removal can run. Keep later cover requests in stdin order while
    // probes and the stream bus continue to use the host loop.
    struct Removal {
        id: serde_json::Value,
        task: tokio::task::JoinHandle<platform::CoverResult>,
    }
    enum Notification {
        Cover(PluginStdioMessage),
        Finished((String, u32, u32)),
    }
    let mut removal: Option<Removal> = None;
    let mut queued = std::collections::VecDeque::new();
    let mut closing = false;
    let (_cover_tx, mut cover_events) =
        tokio::sync::mpsc::unbounded_channel::<PluginStdioMessage>();
    #[cfg(any(test, target_os = "macos", target_os = "windows"))]
    let mut listening = false;
    let (_term_tx, mut term_rx) = tokio::sync::mpsc::channel(1);

    let mut bus_events: Option<tokio::sync::mpsc::Receiver<BusEvent>> = None;
    let mut sessions: Option<SessionManager> = None;

    let mut last_permissions = backend.probe_permissions();
    let mut last_displays = backend.list_displays();
    let mut ready_emitted = false;
    let mut poll_interval = tokio::time::interval(Duration::from_secs(3));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let replay = removal.is_none() && !queued.is_empty();
        if closing && removal.is_none() && queued.is_empty() {
            break;
        }
        tokio::select! {
            biased;
            Some(()) = term_rx.recv() => closing = true,
            result = async {
                match &mut removal {
                    Some(pending) => (&mut pending.task).await,
                    None => std::future::pending().await,
                }
            } => {
                let id = removal.take().unwrap().id;
                let result = result.unwrap_or_default();
                if result.state.ok {
                    lock_on_exit = None;
                }
                if writer.send(&PluginStdioMessage::RdCoverResult {
                    id, state: result.state, image_failed: result.image_failed,
                }).is_err() {
                    break;
                }
            }
            stdio_msg = async {
                if replay { queued.pop_front() } else { stdio_rx.recv().await }
            }, if replay || (!closing && queued.len() < stdio_rx.max_capacity()) => {
                let Some(msg) = stdio_msg else {
                    closing = true;
                    continue;
                };
                match msg {
                    HostStdioMessage::KettuHandshake {
                        protocol_version,
                        plugin_id,
                        stream_bus,
                    } => {
                        if let Some(refusal) = PluginStdioMessage::refusal(protocol_version) {
                            eprintln!(
                                "[yuyu-remote-desktop] unsupported protocolVersion {protocol_version}"
                            );
                            let _ = writer.send(&refusal);
                            break;
                        }
                        if plugin_id != PLUGIN_ID {
                            eprintln!(
                                "[yuyu-remote-desktop] unexpected pluginId {plugin_id} (expected {PLUGIN_ID})"
                            );
                            break;
                        }

                        if let Some(sb) = stream_bus {
                            match StreamBusClient::connect(&sb.socket_path, &sb.token_hex).await {
                                Ok(client) => {
                                    sessions = Some(SessionManager::new(
                                        backend.clone(),
                                        client.handle.clone(),
                                    ));
                                    bus_events = Some(client.events);
                                }
                                Err(err) => {
                                    eprintln!(
                                        "[yuyu-remote-desktop] failed to connect stream bus at {}: {err}",
                                        sb.socket_path
                                    );
                                    break;
                                }
                            }
                        }

                        last_permissions = backend.probe_permissions();
                        last_displays = backend.list_displays();
                        let capture_pause =
                            backend.platform_name() == "darwin" && !should_use_synthetic_source();
                        let ready = PluginStdioMessage::RdReady {
                            version: PLUGIN_VERSION.to_string(),
                            protocol_version,
                            capabilities: rd_protocol::stdio::ready_capabilities(
                                cover_supported,
                                audio::available(),
                                capture_pause,
                            ),
                            platform: backend.platform_name().to_string(),
                            hardware_encoder: backend.hardware_encoder_available(),
                            permissions: last_permissions,
                            displays: last_displays.clone(),
                        };
                        if writer.send(&ready).is_err() {
                            break;
                        }
                        ready_emitted = true;
                    }
                    msg @ HostStdioMessage::RdCover { .. } if removal.is_some() => {
                        queued.push_back(msg);
                    }
                    HostStdioMessage::RdCover { id, request } => {
                        if !request.on {
                            let platform = backend.clone();
                            let task = tokio::task::spawn_blocking(move || platform.uncover_screen());
                            removal = Some(Removal { id, task });
                            continue;
                        }
                        #[cfg(any(test, target_os = "macos", target_os = "windows"))]
                        if !listening {
                            backend.subscribe_cover_events(_cover_tx.clone());
                            #[cfg(target_os = "macos")]
                            {
                                use tokio::signal::unix::{signal, SignalKind};
                                let Ok(mut signal) = signal(SignalKind::terminate()) else {
                                    let _ = writer.send(&PluginStdioMessage::RdCoverResult {
                                        id, state: Default::default(), image_failed: false,
                                    });
                                    continue;
                                };
                                let tx = _term_tx.clone();
                                let shutdown = exit.clone();
                                tokio::spawn(async move {
                                    signal.recv().await;
                                    shutdown.lock().unwrap().begin();
                                    let _ = tx.send(()).await;
                                });
                            }
                            exit.lock().unwrap().arm();
                            listening = true;
                        }
                        let result = backend.cover_screen(&request);
                        // A failed replacement leaves the previous cover in force.
                        if result.state.ok || (lock_on_exit.is_none() && !result.state.displays.is_empty()) {
                            lock_on_exit = Some(request.lock_if_host_gone.unwrap_or(false));
                        }
                        if writer.send(&PluginStdioMessage::RdCoverResult {
                            id, state: result.state, image_failed: result.image_failed,
                        }).is_err() {
                            break;
                        }
                    }
                    HostStdioMessage::RdAudioMute { on } => {
                        let stream = sessions.as_ref().and_then(SessionManager::audio_signal);
                        if (on && stream.is_none()) || !mute.as_ref().is_some_and(|m| m.set(if on { stream } else { None })) {
                            let _ = writer.send(&PluginStdioMessage::RdAudioMuteState {
                                state: rd_protocol::stdio::MuteState::Unsupported,
                            });
                        }
                    }
                    HostStdioMessage::RdProbe { id } => {
                        let permissions = backend.probe_permissions();
                        let displays = backend.list_displays();
                        last_permissions = permissions;
                        last_displays = displays.clone();
                        if let Some(ref mgr) = sessions {
                            mgr.notify_displays_changed(&displays).await;
                        }
                        let reply = PluginStdioMessage::RdProbeResult {
                            id,
                            permissions,
                            displays,
                            hardware_encoder: backend.hardware_encoder_available(),
                        };
                        if writer.send(&reply).is_err() {
                            break;
                        }
                    }
                    HostStdioMessage::RdRequestPermission { id, permission } => {
                        let (ok, permissions) = backend.request_permission(permission);
                        let changed = permissions != last_permissions;
                        last_permissions = permissions;
                        let reply = PluginStdioMessage::RdRequestPermissionResult {
                            id,
                            ok,
                            permissions,
                        };
                        if writer.send(&reply).is_err() {
                            break;
                        }
                        if changed {
                            let state_msg = PluginStdioMessage::RdState {
                                permissions,
                                displays: last_displays.clone(),
                                hardware_encoder: backend.hardware_encoder_available(),
                            };
                            let _ = writer.send(&state_msg);
                        }
                    }
                    HostStdioMessage::RdDisconnectAll => {
                        if let Some(ref mut mgr) = sessions {
                            mgr.disconnect_all().await;
                        }
                    }
                    HostStdioMessage::Quit => closing = true,
                }
            }
            // Keep shutdown and cover replies prioritized, but poll notifications fairly.
            notification = async {
                let finished = async {
                    match sessions.as_mut() {
                        Some(mgr) => mgr.next_finished().await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    Some(event) = cover_events.recv() => Notification::Cover(event),
                    viewer = finished => Notification::Finished(viewer),
                }
            } => {
                match notification {
                    Notification::Cover(event) => {
                        if lock_on_exit.is_some() && writer.send(&event).is_err() {
                            break;
                        }
                    }
                    Notification::Finished(finished) => {
                        if let Some(mgr) = sessions.as_mut() {
                            mgr.finish_viewer(finished).await;
                        }
                    }
                }
            }
            bus_ev = async {
                match bus_events.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending::<Option<BusEvent>>().await,
                }
            } => {
                match bus_ev {
                    Some(ev) => {
                        let disconnected = matches!(ev, BusEvent::Disconnected { .. });
                        if let Some(ref mut mgr) = sessions {
                            mgr.handle_bus_event(ev).await;
                        }
                        if disconnected {
                            bus_events = None;
                        }
                    }
                    None => {
                        bus_events = None;
                    }
                }
            }
            _ = poll_interval.tick() => {
                if !ready_emitted {
                    continue;
                }
                let perms = backend.probe_permissions();
                let displays = backend.list_displays();
                if perms != last_permissions || displays != last_displays {
                    last_permissions = perms;
                    last_displays = displays.clone();
                    let _ = writer.send(&PluginStdioMessage::RdState {
                        permissions: perms,
                        displays: displays.clone(),
                        hardware_encoder: backend.hardware_encoder_available(),
                    });
                }
                // Also when nothing changed since the last look: a viewer that opened in between,
                // while displays were waking up, can hold another list.
                if let Some(ref mgr) = sessions {
                    mgr.notify_displays_changed(&displays).await;
                }
            }
        }
    }

    if let Some(mute) = mute {
        mute.stop();
    }

    // A transport error can also end the loop during an explicit removal.
    if let Some(Removal { task, .. }) = removal {
        exit.lock().unwrap().begin();
        if task.await.unwrap_or_default().state.ok {
            lock_on_exit = None;
        }
    }
    if let Some(lock) = lock_on_exit {
        let start = exit.lock().unwrap().begin();
        if lock {
            let remaining = lock_budget.saturating_sub(start.elapsed());
            let platform = backend.clone();
            let task = tokio::task::spawn_blocking(move || platform.lock_screen());
            let _result = tokio::time::timeout(remaining, task).await;
            #[cfg(any(target_os = "macos", all(test, not(target_os = "windows"))))]
            if matches!(_result, Ok(Ok(())))
                && start.elapsed() < lock_budget
                && backend.lock_confirmed()
            {
                exit.lock()
                    .unwrap()
                    .confirmed
                    .store(true, std::sync::atomic::Ordering::Release);
            }
        }
        backend.uncover_screen();
    }

    // Graceful teardown: stop all capture streams, release held inputs & free encoders immediately.
    if let Some(ref mut mgr) = sessions {
        mgr.disconnect_all().await;
    }
    backend.release_all_inputs();
}

#[cfg(target_os = "macos")]
extern "C" {
    #[link_name = "_exit"]
    fn macos_emergency_exit(status: i32) -> !;
}
