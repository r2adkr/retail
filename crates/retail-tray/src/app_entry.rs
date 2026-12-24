//! retail in the system's list of apps, the same way on every system:
//! Windows gets a Start menu entry and an entry in Settings → Installed apps
//! (which removes it), macOS `retail.app` in Applications, Linux an entry in
//! the app menu. Each has the tray app open the main app (`retail-tray
//! --show`): the running one, or a new tray app.

use std::path::Path;

/// Puts the entry in place for the programs in `dir`. Done by the installer
/// as administrator/root, for every user of the computer.
pub fn add(dir: &Path, version: &str) -> Result<(), String> {
    imp::add(dir, version)
}

/// Takes it away again (uninstalling)
pub fn remove(dir: &Path) {
    imp::remove(dir)
}

/// An .ico holding one 256-pixel PNG, which Windows reads as it is
#[cfg_attr(not(windows), allow(dead_code))]
fn ico(png: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(22 + png.len());
    out.extend_from_slice(&[0, 0, 1, 0, 1, 0]); // reserved, type 1 (icon), one image
    out.extend_from_slice(&[0, 0, 0, 0]); // 256×256 (written as 0), no palette, reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // planes
    out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
    out.extend_from_slice(&(png.len() as u32).to_le_bytes());
    out.extend_from_slice(&22u32.to_le_bytes()); // where the image starts
    out.extend_from_slice(png);
    out
}

/// An .icns holding one PNG: `ic08` for 256 pixels, `ic09` for 512
pub fn icns(png: &[u8]) -> Vec<u8> {
    let wide = u32::from_be_bytes(png[16..20].try_into().unwrap_or_default());
    let mut out = Vec::with_capacity(16 + png.len());
    out.extend_from_slice(b"icns");
    out.extend_from_slice(&((16 + png.len()) as u32).to_be_bytes());
    out.extend_from_slice(if wide >= 512 { b"ic09" } else { b"ic08" });
    out.extend_from_slice(&((8 + png.len()) as u32).to_be_bytes());
    out.extend_from_slice(png);
    out
}

#[cfg(windows)]
mod imp {
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};

    const KEY: &str = r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\retail";
    const NO_WINDOW: u32 = 0x0800_0000;

    fn shortcut() -> PathBuf {
        let data = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
        PathBuf::from(data).join(r"Microsoft\Windows\Start Menu\Programs\retail.lnk")
    }

    fn run(program: &str, args: &[&str]) -> Result<(), String> {
        let out = std::process::Command::new(crate::install::system_program(program))
            .args(args)
            .creation_flags(NO_WINDOW)
            .output()
            .map_err(|e| format!("{program}: {e}"))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "{program}: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    }

    fn reg(name: &str, kind: &str, value: &str) -> Result<(), String> {
        run(
            "reg",
            &["add", KEY, "/v", name, "/t", kind, "/d", value, "/f"],
        )
    }

    pub fn add(dir: &Path, version: &str) -> Result<(), String> {
        let tray = dir.join("retail-tray.exe");
        let icon = dir.join("retail.ico");
        if let Some(png) = crate::icon::app_png(256) {
            std::fs::write(&icon, super::ico(&png))
                .map_err(|e| format!("writing {}: {e}", icon.display()))?;
        }
        // PowerShell's single quotes take everything as it is but a quote
        let q = |p: &Path| p.display().to_string().replace('\'', "''");
        let script = format!(
            "$s = (New-Object -ComObject WScript.Shell).CreateShortcut('{}'); $s.TargetPath = '{}'; $s.Arguments = '--show'; \
             $s.IconLocation = '{},0'; $s.Description = 'retail'; $s.WorkingDirectory = '{}'; $s.Save()",
            q(&shortcut()),
            q(&tray),
            q(&icon),
            q(dir)
        );
        run(
            "powershell",
            &["-NoProfile", "-NonInteractive", "-Command", &script],
        )?;

        let size_kb: u64 = std::fs::read_dir(dir)
            .map(|d| {
                d.flatten()
                    .filter_map(|e| e.metadata().ok())
                    .map(|m| m.len())
                    .sum::<u64>()
                    / 1024
            })
            .unwrap_or(0);
        reg("DisplayName", "REG_SZ", "retail")?;
        reg("DisplayVersion", "REG_SZ", version)?;
        reg("Publisher", "REG_SZ", "retail")?;
        reg("DisplayIcon", "REG_SZ", &icon.display().to_string())?;
        reg("InstallLocation", "REG_SZ", &dir.display().to_string())?;
        reg(
            "UninstallString",
            "REG_SZ",
            &format!("\"{}\" --uninstall", tray.display()),
        )?;
        reg(
            "QuietUninstallString",
            "REG_SZ",
            &format!("\"{}\" --uninstall --yes", tray.display()),
        )?;
        reg("URLInfoAbout", "REG_SZ", "https://github.com/r2adkr/retail")?;
        reg("EstimatedSize", "REG_DWORD", &size_kb.to_string())?;
        reg("NoModify", "REG_DWORD", "1")?;
        reg("NoRepair", "REG_DWORD", "1")
    }

    pub fn remove(dir: &Path) {
        let _ = std::fs::remove_file(shortcut());
        let _ = run("reg", &["delete", KEY, "/f"]);
        let _ = std::fs::remove_file(dir.join("retail.ico"));
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::path::Path;

    pub const APP: &str = "/Applications/retail.app";
    /// The main app, inside so there is one retail in Applications. An app of
    /// its own, since it has a Dock icon and the menu bar app has none.
    pub const MAIN_APP: &str = "/Applications/retail.app/Contents/Helpers/retail.app";
    /// `MAIN_APP` in an app at any place
    const INNER: &str = "Contents/Helpers/retail.app";
    /// Where it is made: administrators' programs can change what is in
    /// Applications, while root writes there too
    const STAGED: &str = "/Library/retail/retail.app";

    /// Where the programs of `dir` go
    const PROGRAMS: [(&str, &str); 2] = [("retail-tray", APP), ("retail-app", MAIN_APP)];

    pub fn add(dir: &Path, version: &str) -> Result<(), String> {
        let (staged, app) = (Path::new(STAGED), Path::new(APP));
        (staged
            .parent()
            .map_or(Ok(()), retail_proto::programs::make_root_only))
        .and_then(|()| place(dir, version, staged, app))
        .map_err(|e| format!("writing {APP}: {e}"))?;
        // Finder and Launchpad pick up the new app
        let _ = std::process::Command::new("/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister")
            .args(["-f", APP])
            .output();
        Ok(())
    }

    /// Removes an app, or a link in its place, if there is one
    fn clear(app: &Path) -> std::io::Result<()> {
        match std::fs::remove_dir_all(app) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }

    /// Makes the app at `staged` and moves it to `app` as a whole. It is made
    /// anew each time, as an update may change it, and what is at `app` is
    /// never written into.
    fn place(dir: &Path, version: &str, staged: &Path, app: &Path) -> std::io::Result<()> {
        clear(staged)?;
        let made = make(dir, version, staged)
            .and_then(|()| clear(app))
            .and_then(|()| std::fs::rename(staged, app));
        if made.is_err() {
            let _ = clear(staged);
        }
        made
    }

    fn make(dir: &Path, version: &str, app: &Path) -> std::io::Result<()> {
        // LSUIElement: no Dock icon, as the menu bar app has none
        bundle(
            app,
            &dir.join("retail-tray"),
            "dev.retail.app",
            version,
            "<key>LSUIElement</key><true/>",
        )?;
        // Signed from the inside out: the outer seal covers the inner one
        if dir.join("retail-app").is_file() {
            let inner = app.join(INNER);
            bundle(
                &inner,
                &dir.join("retail-app"),
                "dev.retail.window",
                version,
                "<key>NSHighResolutionCapable</key><true/>",
            )?;
            sign(&inner);
        }
        sign(app);
        Ok(())
    }

    /// An app at `app` whose program is a copy of `program`, not a script that
    /// starts it: macOS shows menu bar icons only of programs inside an app
    /// (27). The daemon copies them again after each update (`refresh`).
    fn bundle(
        app: &Path,
        program: &Path,
        id: &str,
        version: &str,
        more: &str,
    ) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let name = program
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        std::fs::create_dir_all(app.join("Contents/MacOS"))?;
        std::fs::create_dir_all(app.join("Contents/Resources"))?;
        let plist = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\"><dict>\n\
             <key>CFBundleExecutable</key><string>{name}</string>\n\
             <key>CFBundleIdentifier</key><string>{id}</string>\n\
             <key>CFBundleName</key><string>retail</string>\n\
             <key>CFBundleDisplayName</key><string>retail</string>\n\
             <key>CFBundlePackageType</key><string>APPL</string>\n\
             <key>CFBundleIconFile</key><string>retail</string>\n\
             <key>CFBundleShortVersionString</key><string>{version}</string>\n\
             <key>CFBundleVersion</key><string>{version}</string>\n\
             {more}\n\
             </dict></plist>\n"
        );
        std::fs::write(app.join("Contents/Info.plist"), plist)?;
        let exe = app.join("Contents/MacOS").join(&name);
        let staged = exe.with_extension("new");
        std::fs::copy(program, &staged)?;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
        std::fs::rename(&staged, &exe)?;
        if let Some(png) = crate::icon::app_png(256) {
            std::fs::write(
                app.join("Contents/Resources/retail.icns"),
                super::icns(&png),
            )?;
        }
        Ok(())
    }

    fn sign(app: &Path) {
        let why = match std::process::Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .arg(app)
            .output()
        {
            Ok(o) if o.status.success() => return,
            Ok(o) => String::from_utf8_lossy(&o.stderr).trim().to_string(),
            Err(e) => e.to_string(),
        };
        eprintln!("retail: signing {}: {why}", app.display());
    }

    pub fn remove(_dir: &Path) {
        let _ = std::fs::remove_dir_all(APP);
    }

    fn modified(p: &Path) -> Option<std::time::SystemTime> {
        std::fs::metadata(p).and_then(|m| m.modified()).ok()
    }

    /// Whether `app` has the program `name` of `dir`, not an older one
    fn current(dir: &Path, name: &str, app: &str) -> bool {
        let inside = modified(&Path::new(app).join("Contents/MacOS").join(name));
        inside.is_some() && inside >= modified(&dir.join(name))
    }

    /// Whether retail.app has the tray app of `dir`, not an older one
    pub fn bundled(dir: &Path) -> bool {
        dir.join("retail-tray").is_file() && current(dir, "retail-tray", APP)
    }

    /// Run by the daemon (as root) when it starts: retail.app gets the
    /// updated programs, and one made before 1.1.1 its own copy
    pub fn refresh(dir: &Path, version: &str) {
        let old =
            |&(name, app): &(&str, &str)| dir.join(name).is_file() && !current(dir, name, app);
        if Path::new(APP).is_dir()
            && PROGRAMS.iter().any(old)
            && let Err(e) = add(dir, version)
        {
            eprintln!("retail-tray: {e}");
        }
    }

    /// Whether this program is the one inside an app
    pub fn in_app() -> bool {
        std::env::current_exe().is_ok_and(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
    }

    /// Starts retail.app's tray app with `args`, through LaunchServices as
    /// Finder would (a new one even while this one runs: it takes over)
    pub fn open(args: &[&str]) -> std::io::Result<std::process::Child> {
        std::process::Command::new("/usr/bin/open")
            .args(["-n", "-g", "-a", APP, "--args"])
            .args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::fs;
        use std::os::unix::fs::{PermissionsExt, symlink};

        #[test]
        fn the_app_is_moved_into_place_whole() {
            let base = std::env::temp_dir().join(format!("retail-app-{}", std::process::id()));
            let _ = fs::remove_dir_all(&base);
            let (dir, staged, app) = (base.join("bin"), base.join("new"), base.join("retail.app"));
            fs::create_dir_all(&dir).unwrap();
            for name in ["retail-tray", "retail-app"] {
                fs::copy("/usr/bin/true", dir.join(name)).unwrap();
            }
            let programs = [
                app.join("Contents/MacOS/retail-tray"),
                app.join(INNER).join("Contents/MacOS/retail-app"),
            ];
            let sealed = || {
                let mut c = std::process::Command::new("/usr/bin/codesign");
                c.args(["--verify", "--deep", "--strict"]).arg(&app);
                c.status().unwrap().success()
            };
            // Nothing there, an app that has more in it, and a link elsewhere
            let other = base.join("other");
            for round in 0..3 {
                if round == 1 {
                    fs::write(app.join("Contents/old"), "").unwrap();
                    fs::create_dir_all(staged.join("Contents/half")).unwrap();
                }
                if round == 2 {
                    fs::remove_dir_all(&app).unwrap();
                    fs::create_dir_all(other.join("Contents")).unwrap();
                    symlink(&other, &app).unwrap();
                }
                place(&dir, "1.2.3", &staged, &app).unwrap();
                assert!(!fs::symlink_metadata(&app).unwrap().is_symlink());
                assert!(programs.iter().all(|p| p.is_file()) && sealed());
                assert!(!staged.exists() && !app.join("Contents/old").exists());
                assert!(!app.join("Contents/half").exists());
            }
            let left = fs::read_dir(other.join("Contents")).unwrap().count();
            assert_eq!(left, 0, "nothing was written through the link");

            // One that cannot be removed gets nothing new in it
            let locked = app.join("Contents/locked");
            fs::create_dir(&locked).unwrap();
            fs::write(locked.join("file"), "").unwrap();
            let mode = |m| fs::set_permissions(&locked, fs::Permissions::from_mode(m)).unwrap();
            mode(0o500);
            fs::remove_file(&programs[0]).unwrap();
            let failed = place(&dir, "1.2.3", &staged, &app).is_err();
            mode(0o700);
            assert!(failed && !programs[0].exists() && !staged.exists());
            fs::remove_dir_all(&base).unwrap();
        }
    }
}

#[cfg(target_os = "macos")]
pub use imp::{APP, MAIN_APP, bundled, in_app, open, refresh};

#[cfg(target_os = "linux")]
mod imp {
    use std::path::Path;

    /// The .deb brings its own entry; installs without it get this one
    const PACKAGED: &str = "/usr/share/applications/retail.desktop";
    const ENTRY: &str = "/usr/local/share/applications/retail.desktop";
    pub const ICON: &str = "/usr/local/share/icons/hicolor/256x256/apps/retail.png";

    pub fn add(dir: &Path, _version: &str) -> Result<(), String> {
        let err = |p: &str, e: std::io::Error| format!("writing {p}: {e}");
        if let Some(png) = crate::icon::app_png(256) {
            std::fs::create_dir_all(Path::new(ICON).parent().unwrap()).map_err(|e| err(ICON, e))?;
            std::fs::write(ICON, png).map_err(|e| err(ICON, e))?;
        }
        if Path::new(PACKAGED).exists() {
            return Ok(());
        }
        let entry = format!(
            "[Desktop Entry]\nType=Application\nName=retail\nComment=Your devices in one private network\n\
             Exec={} --show\nIcon={ICON}\nCategories=Network;\n",
            dir.join("retail-tray").display()
        );
        std::fs::create_dir_all(Path::new(ENTRY).parent().unwrap()).map_err(|e| err(ENTRY, e))?;
        std::fs::write(ENTRY, entry).map_err(|e| err(ENTRY, e))
    }

    pub fn remove(_dir: &Path) {
        let _ = std::fs::remove_file(ENTRY);
        let _ = std::fs::remove_file(ICON);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn icon_files_hold_the_png() {
        let png = crate::icon::app_png(256).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        let ico = super::ico(&png);
        assert_eq!(&ico[..6], &[0, 0, 1, 0, 1, 0]);
        assert_eq!(u32::from_le_bytes(ico[18..22].try_into().unwrap()), 22);
        assert_eq!(&ico[22..], &png[..]);
        let icns = super::icns(&png);
        assert_eq!(&icns[..4], b"icns");
        assert_eq!(
            u32::from_be_bytes(icns[4..8].try_into().unwrap()) as usize,
            icns.len()
        );
        assert_eq!(&icns[8..12], b"ic08");
    }
}
