//! Opening the main app, retail-app: a program of its own, so nothing of it
//! is in memory until the user opens it, nor after its window is closed.

use std::path::PathBuf;
use std::process::{Command, Stdio};

use retail_client::single::Ask;
use winit::event_loop::EventLoopProxy;

use crate::UserEvent;

/// Installs before 1.3 have none, and 32-bit ARM gets none
fn path() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    if crate::app_entry::in_app() {
        let app = PathBuf::from(crate::app_entry::MAIN_APP);
        return app.is_dir().then_some(app);
    }
    let me = std::env::current_exe().ok()?;
    let app = me.with_file_name(if cfg!(windows) {
        "retail-app.exe"
    } else {
        "retail-app"
    });
    app.is_file().then_some(app)
}

/// Starts the main app, or brings its window to the front when it runs
/// (see `single`). `false` when there is none. Should it fail to start (no
/// graphics driver it can use), the popup comes instead.
pub fn open(proxy: &EventLoopProxy<UserEvent>) -> bool {
    let Some(path) = path() else { return false };
    // An app through LaunchServices, which gives it its own Dock icon
    let mut cmd = if path.extension().is_some_and(|e| e == "app") {
        let mut c = Command::new("/usr/bin/open");
        c.arg("-a").arg(&path);
        c
    } else {
        Command::new(&path)
    };
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return false };
    let proxy = proxy.clone();
    let _ = std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || {
            let started = std::time::Instant::now();
            let failed = child.wait().is_ok_and(|s| !s.success());
            // Later than that it ran, and the user has seen it end
            if failed && started.elapsed().as_secs() < 10 {
                let _ = proxy.send_event(UserEvent::Asked(Ask::Popup));
            }
        });
    true
}
