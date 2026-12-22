//! What winit does not cover on macOS: the open panel, and windows shown over
//! another app's full screen.

use std::cell::Cell;
use std::path::PathBuf;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSApplication, NSModalResponse, NSModalResponseOK, NSOpenPanel, NSStatusWindowLevel, NSView,
    NSWindowCollectionBehavior,
};
use objc2_foundation::NSString;
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::Window;

thread_local! {
    static CHOOSING: Cell<bool> = const { Cell::new(false) };
}

/// Whether an open panel is up
pub fn choosing() -> bool {
    CHOOSING.get()
}

/// Lets the user choose a file or a folder: shows the open panel in front of everything and returns at once; `done`
/// gets what was chosen, on the main thread. (A panel of `osascript` opens
/// behind the other windows, since that program is never the active one.)
pub fn choose(prompt: &str, done: impl FnOnce(PathBuf) + 'static) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    if CHOOSING.replace(true) {
        // One at a time: the open one comes forward
        #[allow(deprecated)]
        app.activateIgnoringOtherApps(true);
        return;
    }
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(true);
    panel.setCanChooseDirectories(true);
    panel.setMessage(Some(&NSString::from_str(prompt)));
    panel.setLevel(NSStatusWindowLevel);
    panel.setCollectionBehavior(over_full_screen());
    let chosen = panel.clone();
    let done = Cell::new(Some(done));
    let block = RcBlock::new(move |response: NSModalResponse| {
        CHOOSING.set(false);
        let done = done.take();
        if response == NSModalResponseOK
            && let Some(path) = chosen.URL().and_then(|u| u.path())
            && let Some(done) = done
        {
            done(PathBuf::from(path.to_string()));
        }
    });
    panel.beginWithCompletionHandler(&block);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
}

fn over_full_screen() -> NSWindowCollectionBehavior {
    NSWindowCollectionBehavior::CanJoinAllSpaces | NSWindowCollectionBehavior::FullScreenAuxiliary
}

/// Shows `window` on every desktop, and over an app in full screen
pub fn show_everywhere(window: &Window) {
    let Ok(handle) = window.window_handle() else {
        return;
    };
    let RawWindowHandle::AppKit(h) = handle.as_raw() else {
        return;
    };
    // SAFETY: winit's view, alive as long as `window`, used on the main thread
    let view = unsafe { h.ns_view.cast::<NSView>().as_ref() };
    if let Some(w) = view.window() {
        w.setCollectionBehavior(over_full_screen());
        w.setLevel(NSStatusWindowLevel);
    }
}
