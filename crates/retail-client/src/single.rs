//! One tray app and one main app per user. Started again (the app menu
//! entry, the Start menu, an installer), a program asks the running one to do
//! what it was started for and ends. The same way asks the other program for
//! something: the main app has the tray app open its settings.

/// What a running program is asked for
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ask {
    /// Opened by the user, as an app is: the main app's window
    Show,
    /// The tray app's popup
    Popup,
    /// The tray app's settings window
    Settings,
    /// The tray app's server window
    Server,
    /// Start retaild, which the tray app asks administrator permission for
    Start,
    /// The theme or the language was changed in the other program
    Look,
}

impl Ask {
    const ALL: [Ask; 6] = [
        Ask::Show,
        Ask::Popup,
        Ask::Settings,
        Ask::Server,
        Ask::Start,
        Ask::Look,
    ];

    /// Over the socket, in the event's name and on the command line (`--show`)
    pub fn word(self) -> &'static str {
        match self {
            Ask::Show => "show",
            Ask::Popup => "popup",
            Ask::Settings => "settings",
            Ask::Server => "server",
            Ask::Start => "start-daemon",
            Ask::Look => "look",
        }
    }

    fn parse(word: &[u8]) -> Option<Ask> {
        Ask::ALL.into_iter().find(|a| a.word().as_bytes() == word)
    }

    /// The first of `--show`, `--popup`, ... among `args`
    pub fn from_args(args: &[String]) -> Option<Ask> {
        args.iter()
            .find_map(|a| Ask::parse(a.strip_prefix("--")?.as_bytes()))
    }
}

pub use imp::{Running, ask, claim};

#[cfg(unix)]
mod imp {
    use std::io::{Read, Write};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use super::Ask;

    /// This program's claim to be the only one. Without a listener others
    /// cannot reach it.
    pub struct Running(Option<UnixListener>);

    fn path(program: &str) -> PathBuf {
        let uid = unsafe { libc::geteuid() };
        match std::env::var_os("XDG_RUNTIME_DIR") {
            Some(d) => PathBuf::from(d).join(format!("{program}.sock")),
            None => std::env::temp_dir().join(format!("{program}-{uid}.sock")),
        }
    }

    /// Asks the running `program`. Whether there is one.
    pub fn ask(program: &str, what: Ask) -> bool {
        UnixStream::connect(path(program))
            .is_ok_and(|mut s| s.write_all(what.word().as_bytes()).is_ok())
    }

    /// `None` when another `program` runs, which was asked for `what`.
    /// `replacing` waits for that one to end instead.
    pub fn claim(program: &str, replacing: bool, what: Ask) -> Option<Running> {
        let p = path(program);
        if replacing {
            let start = Instant::now();
            while UnixStream::connect(&p).is_ok() && start.elapsed() < Duration::from_secs(15) {
                std::thread::sleep(Duration::from_millis(200));
            }
        } else if ask(program, what) {
            return None;
        }
        // A socket left by one that did not end cleanly
        let _ = std::fs::remove_file(&p);
        Some(Running(UnixListener::bind(&p).ok()))
    }

    impl Running {
        /// Hands what others ask for to `on`, on a thread of its own
        pub fn serve(self, on: impl Fn(Ask) + Send + 'static) {
            let Some(listener) = self.0 else { return };
            std::thread::spawn(move || {
                for mut stream in listener.incoming().flatten() {
                    // One that connects and says nothing must not hold up the rest
                    stream.set_read_timeout(Some(Duration::from_secs(1))).ok();
                    let mut buf = [0u8; 16];
                    if let Ok(n) = stream.read(&mut buf)
                        && let Some(what) = Ask::parse(&buf[..n])
                    {
                        on(what);
                    }
                }
            });
        }
    }
}

/// On Windows a mutex per sign-in session that the running program holds, and
/// an event for each thing it can be asked for
#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, WAIT_ABANDONED, WAIT_OBJECT_0,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, CreateMutexW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent,
        WaitForMultipleObjects, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};

    use super::Ask;

    /// The events, as numbers so they can go to another thread; empty when
    /// others cannot reach this program
    pub struct Running(Vec<usize>);

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn event(program: &str, what: Ask) -> Vec<u16> {
        wide(&format!(r"Local\{program}-{}", what.word()))
    }

    /// Asks the running `program`. Whether there is one.
    pub fn ask(program: &str, what: Ask) -> bool {
        unsafe {
            let e = OpenEventW(EVENT_MODIFY_STATE, 0, event(program, what).as_ptr());
            if e.is_null() {
                return false;
            }
            // Its window may come to the front, as this one's could have
            AllowSetForegroundWindow(ASFW_ANY);
            let told = SetEvent(e) != 0;
            CloseHandle(e);
            told
        }
    }

    /// `None` when another `program` runs, which was asked for `what`.
    /// `replacing` waits for that one to end instead.
    pub fn claim(program: &str, replacing: bool, what: Ask) -> Option<Running> {
        // Held by this (the main) thread for as long as the app runs; the
        // system lets go of it when the process ends
        let name = wide(&format!(r"Local\{program}"));
        let mutex = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
        if mutex.is_null() {
            return Some(Running(Vec::new()));
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            if replacing {
                let r = unsafe { WaitForSingleObject(mutex, 15_000) };
                if r != WAIT_OBJECT_0 && r != WAIT_ABANDONED {
                    return None;
                }
            } else {
                // One from before 1.3 knows only "show"
                let _ = ask(program, what) || ask(program, Ask::Show);
                return None;
            }
        }
        let events: Vec<usize> = Ask::ALL
            .iter()
            .map(|&a| unsafe {
                CreateEventW(std::ptr::null(), 0, 0, event(program, a).as_ptr()) as usize
            })
            .collect();
        Some(Running(if events.contains(&0) {
            Vec::new()
        } else {
            events
        }))
    }

    impl Running {
        /// Hands what others ask for to `on`, on a thread of its own
        pub fn serve(self, on: impl Fn(Ask) + Send + 'static) {
            if self.0.is_empty() {
                return;
            }
            std::thread::spawn(move || {
                let handles: Vec<_> = self.0.iter().map(|&h| h as _).collect();
                loop {
                    let r = unsafe {
                        WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, INFINITE)
                    };
                    let Some(&what) = Ask::ALL.get(r.wrapping_sub(WAIT_OBJECT_0) as usize) else {
                        return;
                    };
                    on(what);
                }
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_second_one_asks_the_first() {
        let program = format!("retail-test-{}", std::process::id());
        assert!(!ask(&program, Ask::Show), "nothing runs yet");
        let first = claim(&program, false, Ask::Show).expect("the first one runs");
        let (tx, rx) = std::sync::mpsc::channel();
        first.serve(move |a| tx.send(a).unwrap());
        assert!(ask(&program, Ask::Settings));
        let wait = std::time::Duration::from_secs(5);
        assert_eq!(rx.recv_timeout(wait), Ok(Ask::Settings));
        // A Windows mutex lets the thread that holds it in again
        let again = std::thread::spawn(move || claim(&program, false, Ask::Popup).is_none());
        assert!(again.join().unwrap());
        assert_eq!(rx.recv_timeout(wait), Ok(Ask::Popup));
    }

    #[test]
    fn asked_on_the_command_line() {
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            Ask::from_args(&args(&["--replacing", "--popup"])),
            Some(Ask::Popup)
        );
        assert_eq!(Ask::from_args(&args(&["show"])), None);
    }
}
