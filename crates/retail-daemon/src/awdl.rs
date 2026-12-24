//! Keeps a Mac's Wi-Fi on its channel while another device sends it a steady
//! stream, such as a remote desktop (`steady_wifi`).
//!
//! AWDL, which AirDrop and AirPlay use, takes the radio to another channel
//! about twice a second. What arrives meanwhile waits up to 100 ms, which a
//! remote desktop shows as stutter. So its interface is off during a stream,
//! and on again after it. macOS turns it on by itself now and then, so it is
//! looked at every second.

use std::io;
use std::path::PathBuf;

const AWDL: &str = "awdl0";
/// A still remote desktop brings several times as much a second; checks of
/// the links and keepalives are far below
const STREAM_BYTES: u64 = 40 << 10;
/// Seconds in a row that make a stream
const START: u32 = 3;
/// Seconds without one that end it
const END: u32 = 30;
/// Seconds between looks at which network card is in use
const LOOK: u32 = 15;

/// Tells from the bytes received so far, taken once a second, whether a
/// stream comes in
#[derive(Default)]
struct Stream {
    last: Option<u64>,
    on: bool,
    /// Seconds in a row that speak against `on`
    against: u32,
}

impl Stream {
    fn second(&mut self, total: u64) -> bool {
        // Counters that went back belong to a new session
        let moved = self
            .last
            .replace(total)
            .and_then(|l| total.checked_sub(l))
            .unwrap_or(0);
        if (moved >= STREAM_BYTES) == self.on {
            self.against = 0;
        } else {
            self.against += 1;
            if self.against >= if self.on { END } else { START } {
                self.on = !self.on;
                self.against = 0;
            }
        }
        self.on
    }
}

/// The parts of the system this needs
pub trait Radio {
    /// Whether the internet is reached over Wi-Fi
    fn on_wifi(&self) -> bool;
    /// Whether AWDL is up, `None` without it
    fn awdl(&self) -> Option<bool>;
    fn set_awdl(&self, up: bool) -> io::Result<()>;
}

pub struct Steady<R> {
    radio: R,
    stream: Stream,
    /// Exists while AWDL is off because of this, so that the next start turns
    /// it on again should this process be killed
    mark: PathBuf,
    off: bool,
    wifi: bool,
    look_in: u32,
    failed: bool,
    closed: bool,
}

impl<R: Radio> Steady<R> {
    pub fn new(radio: R, state_dir: &std::path::Path) -> Self {
        let mark = state_dir.join("awdl-off");
        let mut s = Steady {
            off: mark.exists(),
            radio,
            stream: Stream::default(),
            mark,
            wifi: false,
            look_in: 0,
            failed: false,
            closed: false,
        };
        s.release();
        s
    }

    /// Once a second. `received`: bytes from all devices so far, `None` while
    /// the option is off or the tunnel is down.
    pub fn second(&mut self, received: Option<u64>) {
        if self.closed {
            return;
        }
        let Some(received) = received else {
            self.stream = Stream::default();
            self.failed = false;
            return self.release();
        };
        if !self.stream.second(received) {
            self.look_in = 0;
            return self.release();
        }
        if self.look_in == 0 {
            self.wifi = self.radio.on_wifi();
            self.look_in = LOOK;
        }
        self.look_in -= 1;
        if !self.wifi {
            return self.release();
        }
        if self.failed || self.radio.awdl() != Some(true) {
            return;
        }
        if !self.off {
            if let Err(e) = std::fs::write(&self.mark, b"") {
                tracing::warn!("steady Wi-Fi: {e}");
                self.failed = true;
                return;
            }
            self.off = true;
            tracing::info!("a stream comes in over Wi-Fi: AWDL (AirDrop, AirPlay) off meanwhile");
        }
        if let Err(e) = self.radio.set_awdl(false) {
            tracing::warn!("turning AWDL off: {e}");
            self.failed = true;
            self.release();
        }
    }

    #[cfg(test)]
    fn active(&self) -> bool {
        self.off
    }

    /// Before the daemon ends
    pub fn close(&mut self) {
        self.closed = true;
        self.release();
    }

    fn release(&mut self) {
        if !self.off {
            return;
        }
        match self.radio.set_awdl(true) {
            Ok(()) => {
                self.off = false;
                let _ = std::fs::remove_file(&self.mark);
                tracing::info!("AWDL (AirDrop, AirPlay) on again");
            }
            // Tried again in a second
            Err(e) => tracing::debug!("turning AWDL on: {e}"),
        }
    }
}

pub struct System;

impl Radio for System {
    fn on_wifi(&self) -> bool {
        crate::exit::uplink_name().is_some_and(|n| sys::is_wifi(&n).unwrap_or(false))
    }

    fn awdl(&self) -> Option<bool> {
        sys::flags(AWDL).ok().map(|f| f & UP != 0)
    }

    fn set_awdl(&self, up: bool) -> io::Result<()> {
        let now = sys::flags(AWDL)?;
        sys::set_flags(AWDL, if up { now | UP } else { now & !UP })
    }
}

const UP: libc::c_short = libc::IFF_UP as libc::c_short;

/// `ioctl`s of `net/if.h`, which `libc` does not have for macOS
mod sys {
    use std::io;
    use std::os::fd::AsRawFd;

    const SIOCSIFFLAGS: libc::c_ulong = 0x8020_6910;
    const SIOCGIFFLAGS: libc::c_ulong = 0xc020_6911;
    const SIOCGIFMEDIA: libc::c_ulong = 0xc02c_6938;
    /// The kind of network card in a media word, and Wi-Fi's
    const IFM_NMASK: libc::c_int = 0xe0;
    const IFM_IEEE80211: libc::c_int = 0x80;

    #[repr(C)]
    struct IfReq {
        name: [u8; 16],
        flags: libc::c_short,
        rest: [u8; 14],
    }

    #[repr(C, packed(4))]
    struct IfMediaReq {
        name: [u8; 16],
        current: libc::c_int,
        mask: libc::c_int,
        status: libc::c_int,
        active: libc::c_int,
        count: libc::c_int,
        list: *mut libc::c_int,
    }

    const _: () = assert!(size_of::<IfReq>() == 32 && size_of::<IfMediaReq>() == 44);

    fn name16(name: &str) -> io::Result<[u8; 16]> {
        let mut out = [0; 16];
        if name.len() >= out.len() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        out[..name.len()].copy_from_slice(name.as_bytes());
        Ok(out)
    }

    /// # Safety
    /// `arg` is the structure that `request` reads and writes
    unsafe fn ioctl<T>(request: libc::c_ulong, arg: &mut T) -> io::Result<()> {
        let s = std::net::UdpSocket::bind("127.0.0.1:0")?;
        // SAFETY: an open socket, and `arg` as the caller promises
        if unsafe { libc::ioctl(s.as_raw_fd(), request, std::ptr::from_mut(arg)) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn flags(name: &str) -> io::Result<libc::c_short> {
        let mut r = IfReq {
            name: name16(name)?,
            flags: 0,
            rest: [0; 14],
        };
        // SAFETY: this request takes an `ifreq`
        unsafe { ioctl(SIOCGIFFLAGS, &mut r)? };
        Ok(r.flags)
    }

    pub fn set_flags(name: &str, flags: libc::c_short) -> io::Result<()> {
        let mut r = IfReq {
            name: name16(name)?,
            flags,
            rest: [0; 14],
        };
        // SAFETY: this request takes an `ifreq`
        unsafe { ioctl(SIOCSIFFLAGS, &mut r) }
    }

    pub fn is_wifi(name: &str) -> io::Result<bool> {
        let mut r = IfMediaReq {
            name: name16(name)?,
            current: 0,
            mask: 0,
            status: 0,
            active: 0,
            count: 0,
            list: std::ptr::null_mut(),
        };
        // SAFETY: this request takes an `ifmediareq`; no room for the list
        // of media, so none is written
        unsafe { ioctl(SIOCGIFMEDIA, &mut r)? };
        Ok(r.current & IFM_NMASK == IFM_IEEE80211)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct Fake {
        up: Rc<Cell<bool>>,
        wifi: Rc<Cell<bool>>,
    }

    impl Radio for Fake {
        fn on_wifi(&self) -> bool {
            self.wifi.get()
        }
        fn awdl(&self) -> Option<bool> {
            Some(self.up.get())
        }
        fn set_awdl(&self, up: bool) -> io::Result<()> {
            self.up.set(up);
            Ok(())
        }
    }

    fn setup(name: &str) -> (Fake, PathBuf) {
        let dir = std::env::temp_dir().join(format!("retail-awdl-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fake = Fake {
            up: Rc::new(Cell::new(true)),
            wifi: Rc::new(Cell::new(true)),
        };
        (fake, dir)
    }

    #[test]
    fn awdl_is_off_during_a_stream_only() {
        let (r, dir) = setup("stream");
        let mut s = Steady::new(r.clone(), &dir);
        let mut total = 0;
        let mut run = |s: &mut Steady<Fake>, secs: u32, bytes: u64| {
            for _ in 0..secs {
                total += bytes;
                s.second(Some(total));
            }
        };
        run(&mut s, 60, 2000);
        assert!(r.up.get() && !s.active(), "nothing comes in");
        run(&mut s, 5, 400_000);
        assert!(!r.up.get() && s.active());
        // macOS turns it on by itself
        r.up.set(true);
        run(&mut s, 1, 400_000);
        assert!(!r.up.get());
        run(&mut s, 20, 0);
        assert!(!r.up.get(), "a short pause does not end it");
        run(&mut s, 20, 0);
        assert!(r.up.get() && !s.active());

        // Turned off in the settings during a stream
        run(&mut s, 5, 400_000);
        assert!(!r.up.get());
        s.second(None);
        assert!(r.up.get());
        // Over a cable it does not matter
        r.wifi.set(false);
        run(&mut s, 30, 400_000);
        assert!(r.up.get());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn awdl_is_on_again_after_the_daemon_ends() {
        let (r, dir) = setup("end");
        let stream = |s: &mut Steady<Fake>| (0..6).for_each(|i| s.second(Some(i * 400_000)));
        let mut s = Steady::new(r.clone(), &dir);
        stream(&mut s);
        assert!(!r.up.get());
        s.close();
        assert!(r.up.get());
        stream(&mut s);
        assert!(r.up.get(), "stays on once closed");

        // Killed instead: the next start does it
        let mut s = Steady::new(r.clone(), &dir);
        stream(&mut s);
        drop(s);
        assert!(!r.up.get());
        let _s = Steady::new(r.clone(), &dir);
        assert!(r.up.get());
        // One the user turned off stays off
        r.up.set(false);
        let mut s = Steady::new(r.clone(), &dir);
        stream(&mut s);
        s.close();
        assert!(!r.up.get());
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Against this Mac's own interfaces; changing them needs root
    #[test]
    fn the_system_calls_are_understood() {
        assert!(sys::flags("lo0").unwrap() & UP != 0);
        assert!(sys::flags("nosuch0").is_err());
        if let Ok(f) = sys::flags(AWDL) {
            // The same flags again: refused for who asks, not for how
            if let Err(e) = sys::set_flags(AWDL, f) {
                assert_eq!(e.raw_os_error(), Some(libc::EPERM), "{e}");
            }
        }
        let ports = std::process::Command::new("networksetup")
            .arg("-listallhardwareports")
            .output()
            .unwrap();
        let ports = String::from_utf8_lossy(&ports.stdout).into_owned();
        let mut wifi = false;
        for l in ports.lines() {
            if let Some(port) = l.strip_prefix("Hardware Port: ") {
                wifi = port == "Wi-Fi";
            } else if let Some(name) = l.strip_prefix("Device: ")
                && let Ok(found) = sys::is_wifi(name)
            {
                assert_eq!(found, wifi, "{name}");
            }
        }
    }
}
