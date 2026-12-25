//! A terminal on another device: a window of the system's terminal program
//! with `retail ssh` in it, which does the rest.

use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Command, Stdio};

use retail_proto::Key;

use crate::i18n::tr;

/// Opens the window. What `retail ssh` runs into, it says in there.
pub fn open(device: &Key) -> Result<(), String> {
    let retail = program().ok_or(tr(
        "The retail command is missing. Run the installer again.",
    ))?;
    // By its key: no name has to be quoted, and none can be mistaken for an
    // option
    let api = crate::local::address().to_string();
    let key = device.to_base64();
    let args = ["--api", &api, "ssh", "--window", &key];
    imp::show(&retail, &args)
}

/// Next to this program, or on a Mac, where the app is a folder, in its own
pub(crate) fn program() -> Option<PathBuf> {
    let me = std::env::current_exe().ok()?;
    let near = me.with_file_name(if cfg!(windows) {
        "retail.exe"
    } else {
        "retail"
    });
    let installed = Path::new(retail_proto::programs::MACOS_DIR).join("retail");
    [near, installed].into_iter().find(|p| p.is_file())
}

/// Starts it, away from this program
#[cfg(unix)]
fn start(command: &mut Command) -> std::io::Result<()> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    // Waited for, or it would stay in the process list
    let _ = std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || child.wait());
    Ok(())
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    /// Terminal, or whatever the user opens `.command` files with, runs one
    /// that removes itself
    pub fn show(retail: &Path, args: &[&str]) -> Result<(), String> {
        let id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        // In this user's own folder for such files
        let file = std::env::temp_dir().join(format!("retail-{id:x}.command"));
        let mut o = std::fs::OpenOptions::new();
        o.write(true)
            .create_new(true)
            .mode(0o700)
            .open(&file)
            .and_then(|mut f| f.write_all(script(retail, args).as_bytes()))
            .and_then(|()| start(Command::new("/usr/bin/open").arg(&file)))
            .map_err(|e| e.to_string())
    }

    pub fn script(retail: &Path, args: &[&str]) -> String {
        let quoted = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
        let words: Vec<String> = std::iter::once(&*retail.to_string_lossy())
            .chain(args.iter().copied())
            .map(quoted)
            .collect();
        format!(
            "#!/bin/sh\nrm -f -- \"$0\"\nclear\nexec {}\n",
            words.join(" ")
        )
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::*;

    /// How each takes a command to run, the system's own choice first
    const PROGRAMS: [(&str, &[&str]); 12] = [
        ("xdg-terminal-exec", &[]),
        ("x-terminal-emulator", &["-e"]),
        ("ptyxis", &["--"]),
        ("kgx", &["--"]),
        ("gnome-terminal", &["--"]),
        ("konsole", &["-e"]),
        ("xfce4-terminal", &["-x"]),
        ("kitty", &[]),
        ("alacritty", &["-e"]),
        ("foot", &[]),
        ("wezterm", &["start", "--"]),
        ("xterm", &["-e"]),
    ];

    pub fn show(retail: &Path, args: &[&str]) -> Result<(), String> {
        for (program, before) in PROGRAMS {
            let mut c = Command::new(program);
            match start(c.args(before).arg(retail).args(args)) {
                Ok(()) => return Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Err(tr("No terminal program was found.").into())
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    /// As from the Start menu: with a console of its own, whatever this
    /// program's input and output are
    pub fn show(retail: &Path, args: &[&str]) -> Result<(), String> {
        let wide = |s: &std::ffi::OsStr| -> Vec<u16> {
            std::os::windows::ffi::OsStrExt::encode_wide(s)
                .chain(std::iter::once(0))
                .collect()
        };
        // None of them has a space or a quote
        let (file, args) = (wide(retail.as_os_str()), wide(args.join(" ").as_ref()));
        let none = std::ptr::null();
        // SAFETY: both end in a zero and outlive the call
        let how = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                none,
                file.as_ptr(),
                args.as_ptr(),
                none,
                SW_SHOWNORMAL,
            )
        };
        // Above 32 is success, as in 16-bit Windows
        if how as usize > 32 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error().to_string())
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn the_file_runs_the_command_and_is_gone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("retail-term-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (file, out) = (dir.join("it's.command"), dir.join("out"));
        let prog = dir.join("it's a program");
        let write = |to: &Path, text: &str| {
            std::fs::write(to, text).unwrap();
            std::fs::set_permissions(to, std::fs::Permissions::from_mode(0o700)).unwrap();
        };
        write(
            &prog,
            &format!("#!/bin/sh\necho \"$@\" > '{}'\n", out.display()),
        );
        write(&file, &imp::script(&prog, &["ssh", "--window", "a+/b="]));
        let ran = Command::new(&file).stdout(Stdio::null()).status().unwrap();
        assert!(ran.success() && !file.exists());
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "ssh --window a+/b=\n"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
