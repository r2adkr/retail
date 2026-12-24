//! Opening the main app, retail-app: a program of its own, so nothing of it
//! is in memory until the user opens it, nor after its window is closed.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use retail_client::i18n::tr;
use retail_client::single::Ask;
use winit::event_loop::EventLoopProxy;

use crate::{UserEvent, notice};

/// What opening the main app led to
pub enum Opened {
    Starting,
    /// It is not here, though it belongs here
    Missing,
    /// It is here and could not be started
    Failed,
    /// 32-bit ARM has none
    NotForThisSystem,
}

/// None right after an update from before 1.3, until the daemon added it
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
/// (see `single`). Should it end at once (no graphics driver it can use), the
/// popup comes instead and a notice says why.
pub fn open(proxy: &EventLoopProxy<UserEvent>) -> Opened {
    let Some(path) = path() else {
        return if cfg!(target_arch = "arm") {
            Opened::NotForThisSystem
        } else {
            Opened::Missing
        };
    };
    let proxy = proxy.clone();
    let tell = move || {
        let _ = proxy.send_event(UserEvent::Asked(Ask::Popup));
        let _ = proxy.send_event(UserEvent::Notice(NOTICE.into(), failed()));
    };
    if start(&path, tell) {
        Opened::Starting
    } else {
        Opened::Failed
    }
}

/// Whether the program could be started. `ended` is called if it soon fails.
fn start(path: &Path, ended: impl FnOnce() + Send + 'static) -> bool {
    // An app through LaunchServices, which gives it its own Dock icon
    let mut cmd = if path.extension().is_some_and(|e| e == "app") {
        let mut c = Command::new("/usr/bin/open");
        c.arg("-a").arg(path);
        c
    } else {
        Command::new(path)
    };
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let Ok(mut child) = child else { return false };
    let _ = std::thread::Builder::new()
        .stack_size(64 * 1024)
        .spawn(move || {
            let started = std::time::Instant::now();
            let failed = child.wait().is_ok_and(|s| !s.success());
            // Later than that it ran, and the user has seen it end
            if failed && started.elapsed().as_secs() < 10 {
                ended();
            }
        });
    true
}

/// The notice's key
pub const NOTICE: &str = "main-app";

/// Why the popup came instead of the main app
pub fn missing() -> notice::Body {
    notice::Body::Advice {
        title: tr("The main app is not installed yet").into(),
        text: tr("After an update from an older version it is added within a few minutes. If it is not, run the retail installer again.").into(),
    }
}

pub fn failed() -> notice::Body {
    notice::Body::Advice {
        title: tr("The main app could not open").into(),
        text: tr("Its window needs a working graphics driver. Updating the driver usually helps. Until then you can use this small window.").into(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_main_app_that_ends_at_once_is_told() {
        let told = |program: &str| {
            let (tx, rx) = std::sync::mpsc::channel();
            let started = start(Path::new(program), move || tx.send(()).unwrap());
            (started, rx.recv().is_ok())
        };
        assert_eq!(told("/usr/bin/false"), (true, true));
        assert_eq!(told("/usr/bin/true"), (true, false), "closed by the user");
        assert_eq!(told("/nonexistent/retail-app"), (false, false));
    }
}
