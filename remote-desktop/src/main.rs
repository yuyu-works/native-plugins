//! `yuyu-remote-desktop`: Official Tier 3 native remote desktop engine plugin for Yuyu Code.
//!
//! Talks to Yuyu Code's main host process over:
//! 1. Line-delimited stdio JSON (`kettu.handshake`, `rd.ready`, `rd.error`, `rd.state`, `rd.probe`,
//!    `rd.requestPermission`, `rd.disconnectAll`, `quit`)
//! 2. Local `0600` Stream Bus binary socket (`KS` v1) carrying `rd/control` and `rd/video` channels.

mod capture_feed;
mod cursor;
#[cfg(test)]
mod display_switch_tests;
mod encoder;
mod frame_transform;
mod input_tracker;
mod keymap;
mod mac_input;
mod platform;
mod screen_saver;
mod session;
mod uipi;
mod win_clicks;

use platform::create_backend;
use rd_ipc::{read_stdio_lines, BusEvent, StdioWriter, StreamBusClient};
use rd_protocol::{
    HostStdioMessage, PluginStdioMessage, PLUGIN_CAPABILITIES, PLUGIN_ID, PLUGIN_VERSION,
};
use session::SessionManager;
use std::time::Duration;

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
    let writer = StdioWriter::new();
    let mut stdio_rx = read_stdio_lines();

    let mut bus_events: Option<tokio::sync::mpsc::Receiver<BusEvent>> = None;
    let mut sessions: Option<SessionManager> = None;

    let mut last_permissions = backend.probe_permissions();
    let mut last_displays = backend.list_displays();
    let mut ready_emitted = false;
    let mut poll_interval = tokio::time::interval(Duration::from_secs(3));
    poll_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            stdio_msg = stdio_rx.recv() => {
                let Some(msg) = stdio_msg else {
                    // Host closed stdin: shut down cleanly within 1000ms.
                    break;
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
                        let ready = PluginStdioMessage::RdReady {
                            version: PLUGIN_VERSION.to_string(),
                            protocol_version,
                            capabilities: PLUGIN_CAPABILITIES.iter().copied().map(String::from).collect(),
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
                    HostStdioMessage::Quit => {
                        break;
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

    // Graceful teardown: stop all capture streams, release held inputs & free encoders immediately.
    if let Some(ref mut mgr) = sessions {
        mgr.disconnect_all().await;
    }
    backend.release_all_inputs();
}
