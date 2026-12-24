//! Where the programs live on macOS. Before 1.0.2 they went to
//! /usr/local/bin, which Homebrew hands to the user on Intel Macs: that user
//! could swap the program launchd runs as root. They now live in a folder
//! only root can change, with links in /usr/local/bin for the command line.

#[cfg(unix)]
use std::path::Path;

pub const MACOS_DIR: &str = "/Library/retail/bin";
/// Links to the programs, so `retail` is on the PATH
pub const MACOS_LINKS: &str = "/usr/local/bin";
pub const NAMES: [&str; 3] = ["retaild", "retail", "retail-tray"];

/// Whether only root can change what is in `dir`: it and every folder above
/// it belong to root, and no one but root's group may write to them
#[cfg(unix)]
pub fn root_only(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(dir) = dir.canonicalize() else {
        return false;
    };
    dir.ancestors().all(|d| {
        std::fs::metadata(d).is_ok_and(|m| {
            m.uid() == 0 && m.mode() & 0o002 == 0 && (m.mode() & 0o020 == 0 || m.gid() == 0)
        })
    })
}

/// The folders of `path` only root can change, then the system's own. sudo on
/// macOS keeps the caller's PATH, and a program by a system command's name in
/// a folder of theirs (Homebrew's) would run as root.
#[cfg(unix)]
pub fn root_path(path: &std::ffi::OsStr) -> std::ffi::OsString {
    let mut dirs: Vec<_> = std::env::split_paths(path)
        .filter(|d| d.is_absolute() && root_only(d))
        .collect();
    for d in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
        if !dirs.iter().any(|x| x == Path::new(d)) {
            dirs.push(d.into());
        }
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| "/usr/bin:/bin:/usr/sbin:/sbin".into())
}

/// Makes `dir` (and its missing parents) root's, readable by everyone
#[cfg(unix)]
pub fn make_root_only(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o755))?;
    if root_only(dir) {
        Ok(())
    } else {
        Err(std::io::Error::other(format!(
            "{} can be changed by users other than root",
            dir.display()
        )))
    }
}

/// Puts links to the programs in `dir` in place of what `links` has by
/// those names (an older install's files)
#[cfg(unix)]
pub fn link(dir: &Path, links: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(links)?;
    for name in NAMES {
        let target = dir.join(name);
        if !target.is_file() {
            continue;
        }
        let at = links.join(name);
        // Removes a link itself, never what it points at
        let _ = std::fs::remove_file(&at);
        std::os::unix::fs::symlink(&target, &at)?;
    }
    Ok(())
}

/// Removes the links to `dir`, and the programs an install before 1.0.2 left
/// in `links`
#[cfg(unix)]
pub fn unlink(dir: &Path, links: &Path) {
    for name in NAMES {
        let at = links.join(name);
        let ours = match std::fs::symlink_metadata(&at) {
            Ok(m) if m.file_type().is_symlink() => {
                std::fs::read_link(&at).is_ok_and(|t| t.starts_with(dir))
            }
            // `retail` alone is a name another program could have
            Ok(m) => m.is_file() && name != "retail",
            Err(_) => false,
        };
        if ours {
            let _ = std::fs::remove_file(&at);
        }
    }
}

/// What one is told who installs retail in such a terminal
pub const SOON: &str = "This terminal goes through retail, which starts anew in about 15 seconds, \
                        once the installation is done. The terminal closes then; open it again \
                        after that.";
/// And who removes it
pub const NOT_HERE: &str = "this terminal goes through retail and would close halfway; remove \
                            retail at the computer itself";

/// Whether this runs in a terminal that another device opened through retail.
/// It ends with retaild, and what runs in it with it: an installation, say,
/// halfway through.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn through_retail() -> bool {
    // SAFETY: plain system calls. The session's first process too, for one
    // whose parent is gone.
    let (me, first) = unsafe { (libc::getpid(), libc::getsid(0)) };
    in_terminal(me) || in_terminal(first)
}

/// Whether the process or one it was started by, directly or not, is one that
/// retaild opened for another device
#[cfg(target_os = "linux")]
fn in_terminal(mut pid: libc::pid_t) -> bool {
    for _ in 0..64 {
        let read = |file: &str| std::fs::read_to_string(format!("/proc/{pid}/{file}"));
        // Each has a unit of its own. What `sudo` or `su` starts there can be
        // moved into a session's instead, but not those two's own parent.
        if read("cgroup").is_ok_and(|c| c.contains("/retail-ssh-")) {
            return true;
        }
        match read("stat").ok().as_deref().and_then(parent) {
            Some(p) if p > 1 => pid = p,
            _ => return false,
        }
    }
    false
}

/// The parent in the text of `/proc/<pid>/stat`
#[cfg(any(target_os = "linux", all(test, unix)))]
fn parent(stat: &str) -> Option<libc::pid_t> {
    // The name, in brackets, may hold anything, brackets too
    let rest = stat.rsplit_once(") ")?.1;
    rest.split(' ').nth(1)?.parse().ok()
}

#[cfg(target_os = "macos")]
fn in_terminal(mut pid: libc::pid_t) -> bool {
    /// The name of a process and its parent, which everyone may know also of
    /// root's (unlike more than that)
    fn look(pid: libc::pid_t) -> Option<(String, libc::pid_t)> {
        // SAFETY: all-zero is a valid value of this plain struct
        let mut info: libc::proc_bsdshortinfo = unsafe { std::mem::zeroed() };
        let size = size_of::<libc::proc_bsdshortinfo>() as libc::c_int;
        let what = libc::PROC_PIDT_SHORTBSDINFO;
        // SAFETY: the buffer is as large as said
        let n = unsafe { libc::proc_pidinfo(pid, what, 0, (&raw mut info).cast(), size) };
        let name = info.pbsi_comm.iter().take_while(|c| **c != 0);
        let name: Vec<u8> = name.map(|c| *c as u8).collect();
        let name = String::from_utf8_lossy(&name).into_owned();
        (n == size).then_some((name, info.pbsi_ppid as libc::pid_t))
    }
    let mut ssh = false;
    for _ in 0..64 {
        let Some((name, parent)) = look(pid) else {
            break;
        };
        ssh |= name.starts_with("sshd");
        if ssh && name.starts_with("retaild") {
            return true;
        }
        pid = parent;
    }
    false
}

/// There a terminal cannot be opened by another device
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn through_retail() -> bool {
    false
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn whose_child_a_process_is() {
        assert_eq!(parent("12 (a) b) c) S 7 12 12 0 -1"), Some(7));
        assert_eq!(parent("12 (cut off"), None);
        // SAFETY: a plain system call
        let me = unsafe { libc::getpid() };
        // Whatever it says of this one, which may be in such a terminal, it
        // must end
        let _ = in_terminal(me);
        assert!(!in_terminal(1) && !in_terminal(-1));
    }

    #[test]
    fn links_replace_old_files() {
        let tmp = std::env::temp_dir().join(format!("retail-links-{}", std::process::id()));
        let (dir, links) = (tmp.join("bin"), tmp.join("links"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::create_dir_all(&links).unwrap();
        std::fs::write(dir.join("retaild"), "new").unwrap();
        std::fs::write(links.join("retaild"), "old").unwrap();
        link(&dir, &links).unwrap();
        assert_eq!(
            std::fs::read_to_string(links.join("retaild")).unwrap(),
            "new"
        );
        assert!(
            std::fs::symlink_metadata(links.join("retaild"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        // No program, no link
        assert!(!links.join("retail-tray").exists());
        unlink(&dir, &links);
        assert!(std::fs::symlink_metadata(links.join("retaild")).is_err());
        assert!(dir.join("retaild").is_file());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn root_runs_nothing_from_folders_others_can_change() {
        let mine = std::env::temp_dir();
        let path = std::env::join_paths([&mine, Path::new("bin"), Path::new("/sbin")]).unwrap();
        let dirs: Vec<_> = std::env::split_paths(&root_path(&path)).collect();
        let want = ["/sbin", "/usr/bin", "/bin", "/usr/sbin"].map(std::path::PathBuf::from);
        assert_eq!(dirs, want);
    }

    #[test]
    fn temp_folder_is_not_root_only() {
        // World-writable (and on CI not root's either)
        assert!(!root_only(Path::new("/tmp")));
        assert!(root_only(Path::new("/")));
    }
}
