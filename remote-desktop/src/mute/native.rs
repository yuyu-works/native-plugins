use super::{mpsc, Command, Output, Snapshot};

// The single CoreAudio worker and its callback queue share no device pointers.
#[cfg(target_os = "macos")]
static WATCHER: std::sync::Mutex<Option<mpsc::Sender<Command>>> = std::sync::Mutex::new(None);

#[cfg(target_os = "macos")]
extern "C" fn recheck() {
    if let Ok(slot) = WATCHER.lock() {
        if let Some(tx) = slot.as_ref() {
            let _ = tx.send(Command::Recheck);
        }
    }
}

pub(super) struct System;
impl System {
    pub fn new(_tx: mpsc::Sender<Command>) -> Self {
        #[cfg(target_os = "macos")]
        {
            *WATCHER.lock().unwrap() = Some(_tx);
        }
        Self
    }
}

#[cfg(any(target_os = "macos", windows))]
mod desktop {
    use super::*;
    use std::ffi::{c_char, CStr, CString};
    extern "C" {
        fn rd_output_id(buf: *mut c_char, len: u32) -> i32;
        #[cfg(windows)]
        fn rd_audio_clock_us() -> u64;
        fn rd_output_read(uid: *const c_char, watch: i32, data: *mut u32, len: u32) -> i32;
        fn rd_output_set(uid: *const c_char, channel: u32, on: i32) -> i32;
        #[cfg(target_os = "macos")]
        fn rd_output_confirm() -> i32;
        #[cfg(target_os = "macos")]
        fn rd_output_observe(uid: *const c_char, channel: u32, wake: Option<extern "C" fn()>);
        fn rd_output_events() -> u32;
        fn rd_output_detach();
        fn rd_output_close();
    }
    impl Output for System {
        #[cfg(windows)]
        fn now_us(&self) -> u64 {
            unsafe { rd_audio_clock_us() }
        }
        fn current(&mut self) -> Option<String> {
            let mut bytes = [0; 4096];
            if unsafe { rd_output_id(bytes.as_mut_ptr(), bytes.len() as u32) } == 0 {
                return None;
            }
            Some(
                unsafe { CStr::from_ptr(bytes.as_ptr()) }
                    .to_str()
                    .ok()?
                    .to_owned(),
            )
        }
        fn read(&mut self, id: &str, watch: bool) -> Option<Snapshot> {
            let name = CString::new(id).ok()?;
            // Count, (element, mute) pairs, then volume bits.
            let mut data = [0; 512];
            let len = unsafe {
                rd_output_read(
                    name.as_ptr(),
                    watch.into(),
                    data.as_mut_ptr(),
                    data.len() as u32,
                )
            };
            let n = data[0] as usize;
            let rest = data.get(1..usize::try_from(len).ok()?)?;
            if n == 0 || 2 * n > rest.len() {
                return None;
            }
            Some(Snapshot {
                mute: rest[..2 * n]
                    .chunks_exact(2)
                    .map(|v| (v[0], v[1] != 0))
                    .collect(),
                volume: rest[2 * n..].to_vec(),
            })
        }
        fn write(&mut self, id: &str, channel: u32, on: bool) -> bool {
            let Ok(name) = CString::new(id) else {
                return false;
            };
            unsafe { rd_output_set(name.as_ptr(), channel, on.into()) != 0 }
        }
        #[cfg(target_os = "macos")]
        fn wait_for_write(&mut self) -> bool {
            unsafe { rd_output_confirm() != 0 }
        }
        #[cfg(target_os = "macos")]
        fn observe(&mut self, id: &str, channel: Option<u32>) {
            if let Ok(name) = CString::new(id) {
                unsafe {
                    rd_output_observe(
                        name.as_ptr(),
                        channel.unwrap_or_default(),
                        channel.map(|_| recheck as extern "C" fn()),
                    );
                }
            }
        }
        fn events(&mut self) -> u32 {
            unsafe { rd_output_events() }
        }
        fn detach(&mut self) {
            unsafe { rd_output_detach() }
        }
    }
    impl Drop for System {
        fn drop(&mut self) {
            #[cfg(target_os = "macos")]
            WATCHER.lock().unwrap().take();
            unsafe { rd_output_close() }
        }
    }
}
#[cfg(windows)]
pub fn private(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    extern "C" {
        fn rd_output_private(handle: *mut std::ffi::c_void) -> u32;
    }
    let error = unsafe { rd_output_private(file.as_raw_handle()) };
    if error == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(error as i32))
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
impl Output for System {
    fn current(&mut self) -> Option<String> {
        None
    }
    fn read(&mut self, _: &str, _: bool) -> Option<Snapshot> {
        None
    }
    fn write(&mut self, _: &str, _: u32, _: bool) -> bool {
        false
    }
    fn events(&mut self) -> u32 {
        0
    }
    fn detach(&mut self) {}
}
