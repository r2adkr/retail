//! retail's main app: this device's connection, the other devices and how
//! they are reached, and sending them files.
//!
//! A program of its own beside the tray app, which starts it when retail is
//! opened as an app. It ends with its window, so it takes no memory while no
//! one looks at it; only a file still being sent, or an installer being saved,
//! keeps it until that is done.
//! Hosting a network and the settings are pages of the window.

#![cfg_attr(windows, windows_subsystem = "windows")]

mod sends;
mod server;
mod settings;
mod view;

use gpui::{
    App, AppContext, Bounds, KeyBinding, Menu, MenuItem, OsAction, TitlebarOptions, WindowBounds,
    WindowOptions, actions, px, size,
};
use retail_client::config::Config;
use retail_client::i18n::{self, tr};
use retail_client::single::{self, Ask};

use sends::{Sends, State};

actions!(retail, [Quit, CloseWindow]);

fn main() {
    // Opened again: the running one comes to the front. macOS sees to that
    // itself for an app; a program started by hand gets there this way too.
    let Some(running) = single::claim("retail-app", false, Ask::Show) else {
        return;
    };
    let shown = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let asked = shown.clone();
    running.serve(move |_| asked.store(true, std::sync::atomic::Ordering::Relaxed));

    let app = gpui_platform::application().with_assets(gpui_kit_assets::Assets);
    app.on_reopen(show);
    app.run(move |cx| {
        i18n::set(Config::load().language);
        gpui_component::init(cx);
        Sends::init(cx);
        menus(cx);
        cx.on_window_closed(|cx, _| quit_when_done(cx)).detach();
        cx.observe(&Sends::global(cx), |_, cx| quit_when_done(cx))
            .detach();
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250))
                    .await;
                if shown.swap(false, std::sync::atomic::Ordering::Relaxed) {
                    cx.update(show);
                }
            }
        })
        .detach();
        show(cx);
    });
}

/// Brings the window to the front, or opens it
fn show(cx: &mut App) {
    cx.activate(true);
    Sends::global(cx).update(cx, |s, _| s.untold = false);
    if let Some(w) = cx.windows().first() {
        let _ = w.update(cx, |_, window, _| window.activate_window());
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(940.), px(620.)),
            cx,
        ))),
        window_min_size: Some(size(px(840.), px(460.))),
        titlebar: Some(TitlebarOptions {
            title: Some("retail".into()),
            ..Default::default()
        }),
        app_id: Some("retail".into()),
        ..Default::default()
    };
    let opened = cx.open_window(options, |window, cx| {
        let main = cx.new(|cx| view::Main::new(window, cx));
        cx.new(|cx| gpui_component::Root::new(main, window, cx))
    });
    cx.spawn(async move |_| {
        if let Err(e) = opened.await {
            // The tray app shows its popup instead
            eprintln!("retail-app: cannot open a window: {e:#}");
            std::process::exit(1);
        }
    })
    .detach();
}

/// What to do now that something closed or ended
#[derive(Debug, PartialEq)]
enum Next {
    Stay,
    Show,
    Quit,
}

/// Without a window the app ends, once nothing is being sent. A transfer that
/// failed meanwhile is told: the window comes back.
fn next(cx: &App) -> Next {
    let sends = Sends::global(cx).read(cx);
    if !cx.windows().is_empty() || sends.running() {
        return Next::Stay;
    }
    let failed = |s: &sends::Send| matches!(s.state, State::Done(_, true));
    if sends.untold && sends.list.iter().any(failed) {
        Next::Show
    } else {
        Next::Quit
    }
}

fn quit_when_done(cx: &mut App) {
    match next(cx) {
        Next::Stay => {}
        Next::Show => show(cx),
        Next::Quit => cx.quit(),
    }
}

fn menus(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &CloseWindow, cx| {
        // Later: the window is still handling the key that asked for this
        cx.defer(|cx| {
            let window = cx.active_window().or_else(|| cx.windows().first().copied());
            if let Some(w) = window {
                let _ = w.update(cx, |_, window, _| window.remove_window());
            }
        });
    });
    let keys: &[(&str, bool)] = if cfg!(target_os = "macos") {
        &[("cmd-q", true), ("cmd-w", false)]
    } else {
        &[("ctrl-q", true), ("ctrl-w", false)]
    };
    cx.bind_keys(keys.iter().map(|&(key, quit)| {
        if quit {
            KeyBinding::new(key, Quit, None)
        } else {
            KeyBinding::new(key, CloseWindow, None)
        }
    }));
    name_menus(cx);
}

/// The menu bar in the language in use
fn name_menus(cx: &mut App) {
    use gpui_component::input::{Copy, Cut, Paste, SelectAll};

    cx.set_menus([
        Menu::new("retail").items([
            MenuItem::action(tr("Close window"), CloseWindow),
            MenuItem::separator(),
            MenuItem::action(tr("Quit"), Quit),
        ]),
        Menu::new(tr("Edit")).items([
            MenuItem::os_action(tr("Cut"), Cut, OsAction::Cut),
            MenuItem::os_action(tr("Copy"), Copy, OsAction::Copy),
            MenuItem::os_action(tr("Paste"), Paste, OsAction::Paste),
            MenuItem::os_action(tr("Select all"), SelectAll, OsAction::SelectAll),
        ]),
    ]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    fn it_ends_with_its_window_unless_a_file_is_on_its_way(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_component::init(cx);
            Sends::init(cx);
            menus(cx);
            show(cx);
        });
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1);
        // Opened again: still the one window
        cx.update(show);
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 1);
        assert_eq!(cx.update(|cx| next(cx)), Next::Stay);

        let window = cx.windows()[0];
        cx.dispatch_action(window, CloseWindow);
        cx.run_until_parked();
        assert!(cx.windows().is_empty());
        assert_eq!(cx.update(|cx| next(cx)), Next::Quit);

        let with = |cx: &mut TestAppContext, state: State| {
            cx.update(|cx| {
                Sends::global(cx).update(cx, |s, _| {
                    s.untold = true;
                    s.list = vec![sends::Send {
                        id: 0,
                        device: "mac".into(),
                        name: "a.zip".into(),
                        state,
                    }];
                });
                next(cx)
            })
        };
        assert_eq!(with(cx, State::Queued), Next::Stay);
        assert_eq!(with(cx, State::Done("sent".into(), false)), Next::Quit);
        assert_eq!(with(cx, State::Done("no space".into(), true)), Next::Show);
    }
}
