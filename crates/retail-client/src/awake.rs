//! Keeps the computer from going to sleep by itself while a file is on its
//! way: with nobody at the keyboard it would, however busy the network is.
//! Closing the lid or choosing Sleep still works.

/// As long as it lives. Where the system offers no way, it does nothing.
pub struct Awake {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    helper: Option<std::process::Child>,
    /// Windows remembers it for the thread that asked
    #[cfg(windows)]
    _here: std::marker::PhantomData<*const ()>,
}

impl Awake {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub fn new() -> Self {
        use std::process::{Command, Stdio};
        #[cfg(target_os = "macos")]
        let mut c = {
            let mut c = Command::new("/usr/bin/caffeinate");
            // Ends with this program at the latest
            c.args(["-i", "-w", &std::process::id().to_string()]);
            c.stdin(Stdio::null());
            c
        };
        #[cfg(target_os = "linux")]
        let mut c = {
            let mut c = Command::new("systemd-inhibit");
            c.args(["--what=idle", "--who=retail", "--why=Sending a file"]);
            // Ends with this program at the latest: its input closes
            c.arg("cat").stdin(Stdio::piped());
            c
        };
        let helper = c.stdout(Stdio::null()).stderr(Stdio::null()).spawn().ok();
        Awake { helper }
    }

    #[cfg(windows)]
    pub fn new() -> Self {
        use windows_sys::Win32::System::Power::{
            ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
        };
        // SAFETY: no preconditions
        unsafe { SetThreadExecutionState(ES_CONTINUOUS | ES_SYSTEM_REQUIRED) };
        Awake {
            _here: std::marker::PhantomData,
        }
    }

    /// Phones are the Android app's own business
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    pub fn new() -> Self {
        Awake {}
    }
}

impl Default for Awake {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Awake {
    fn drop(&mut self) {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        if let Some(mut c) = self.helper.take() {
            // `cat` ends as its input closes, and `systemd-inhibit` with it
            drop(c.stdin.take());
            #[cfg(target_os = "macos")]
            let _ = c.kill();
            let _ = c.wait();
        }
        #[cfg(windows)]
        // SAFETY: no preconditions; on the thread that asked, as this type
        // cannot leave it
        unsafe {
            use windows_sys::Win32::System::Power::{ES_CONTINUOUS, SetThreadExecutionState};
            SetThreadExecutionState(ES_CONTINUOUS);
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn the_system_knows_and_forgets() {
        let awake = Awake::new();
        let id = awake.helper.as_ref().unwrap().id().to_string();
        let held = || {
            let out = std::process::Command::new("/usr/bin/pmset")
                .args(["-g", "assertions"])
                .output()
                .unwrap();
            let all = String::from_utf8_lossy(&out.stdout).into_owned();
            all.contains(&format!("pid {id}(caffeinate)"))
        };
        let soon = |want: bool| {
            (0..50).any(|_| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                held() == want
            })
        };
        assert!(soon(true));
        drop(awake);
        assert!(soon(false));
    }
}
