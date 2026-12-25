//! Changing who may open terminals (SSH) here. On Windows any program of the
//! user could click for them, so what lets someone in without a question goes
//! through `retail.exe` started as administrator: Windows asks about that on
//! this computer's own screen, where neither the network's server nor another
//! device has a say.

use std::net::SocketAddr;
use std::time::Duration;

use retail_proto::Key;
use retail_proto::api::{SshAccess, SshAction, SshAnswer, SshDeviceRequest, StatusResponse};

/// How `retail` is told that Windows has asked already
pub const CONFIRMED: &str = "--confirmed";

/// `POST`s one of `/ssh/…`, on Windows after a confirmation if need be. May
/// wait for the user, so not for a thread that draws.
pub fn post(
    addr: SocketAddr,
    path: &str,
    body: &str,
    wait: Duration,
) -> Result<StatusResponse, String> {
    if cfg!(windows)
        && let Some(what) = lasting(path, body)
    {
        let what: Vec<&str> = what.iter().map(String::as_str).collect();
        confirm(&what)?;
        return crate::local::call(addr, "GET", "/status", None, wait);
    }
    crate::local::call(addr, "POST", path, Some(body), wait)
}

/// What to give `retail ssh-access` for a request that lets devices in from
/// now on
fn lasting(path: &str, body: &str) -> Option<Vec<String>> {
    let always = |device: &Key| vec!["allow".into(), device.to_base64(), "--always".into()];
    if path == "/ssh/access" {
        let a: SshAccess = serde_json::from_str(body).ok()?;
        return match (a.on, a.always_own) {
            (Some(true), _) => Some(vec!["on".into()]),
            (None, Some(true)) => Some(vec!["always".into()]),
            _ => None,
        };
    }
    if path == "/ssh/devices" {
        let d: SshDeviceRequest = serde_json::from_str(body).ok()?;
        // The apps name a device by its key, which needs no quotes
        let key = Key::from_base64(&d.device).ok()?;
        return (d.action == SshAction::Allow).then(|| always(&key));
    }
    path.strip_prefix("/ssh/requests/")?;
    let a: SshAnswer = serde_json::from_str(body).ok()?;
    (a.allow && a.always).then(|| always(&a.node_key))
}

#[cfg(not(windows))]
pub fn confirm(_: &[&str]) -> Result<(), String> {
    Err("only on Windows".into())
}

/// Runs `retail ssh-access` as administrator, which Windows asks the user
/// about, and waits until it is done
#[cfg(windows)]
pub fn confirm(what: &[&str]) -> Result<(), String> {
    use crate::i18n::tr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_CANCELLED, GetLastError};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, INFINITE, WaitForSingleObject,
    };
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    let retail = crate::terminal::program().ok_or(tr(
        "The retail command is missing. Run the installer again.",
    ))?;
    let mut line = format!("ssh-access {CONFIRMED}");
    for w in what {
        // Nothing that would have to be escaped, or could end the quotes
        if w.contains(['"', '\\']) {
            return Err(format!("{w}: not a device"));
        }
        line += &format!(" \"{w}\"");
    }
    let wide = |s: &std::ffi::OsStr| s.encode_wide().chain([0]).collect::<Vec<u16>>();
    let (verb, line) = (wide("runas".as_ref()), wide(line.as_ref()));
    let file = wide(retail.as_os_str());
    // SAFETY: the texts end in 0 and outlive the call, and the process's
    // handle is closed once
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        // No message loop runs on this thread for Windows to finish it later
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = line.as_ptr();
        // SW_HIDE: it has nothing to show
        info.nShow = 0;
        if ShellExecuteExW(&mut info) == 0 || info.hProcess.is_null() {
            return Err(match GetLastError() {
                ERROR_CANCELLED => tr("Nothing was changed: it was not confirmed.").into(),
                e => std::io::Error::from_raw_os_error(e as i32).to_string(),
            });
        }
        WaitForSingleObject(info.hProcess, INFINITE);
        let mut code = 1;
        GetExitCodeProcess(info.hProcess, &mut code);
        CloseHandle(info.hProcess);
        match code {
            0 => Ok(()),
            _ => Err(tr("It could not be changed. In a terminal opened as administrator, \"retail ssh-access on\" says why.").into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_lasts_is_confirmed_and_the_rest_is_not() {
        let key = Key([0xfb; 32]);
        let json = |v: serde_json::Value| v.to_string();
        let args = |path: &str, v| lasting(path, &json(v)).map(|a| a.join(" "));
        let access = "/ssh/access";
        assert_eq!(args(access, serde_json::json!({"on": true})).unwrap(), "on");
        let own = serde_json::json!({"always_own": true});
        assert_eq!(args(access, own).unwrap(), "always");
        assert_eq!(args(access, serde_json::json!({"on": false})), None);
        assert_eq!(args(access, serde_json::json!({"always_own": false})), None);
        let allow = format!("allow {} --always", key.to_base64());
        let device = |action| serde_json::json!({"device": key.to_base64(), "action": action});
        assert_eq!(args("/ssh/devices", device("allow")).unwrap(), allow);
        assert_eq!(args("/ssh/devices", device("block")), None);
        let answer = |allow: bool, always: bool| serde_json::json!({"allow": allow, "always": always, "node_key": key});
        let request = "/ssh/requests/7";
        assert_eq!(args(request, answer(true, true)).unwrap(), allow);
        assert_eq!(args(request, answer(true, false)), None);
        assert_eq!(args(request, answer(false, true)), None);
        assert_eq!(args("/ssh/sessions/7/end", serde_json::json!(null)), None);
    }
}
