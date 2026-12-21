//! The status icon: Windows notification area / macOS menu bar via
//! `tray-icon`, Linux StatusNotifierItem over D-Bus via `ksni` (no GTK).
//! It only reports clicks. The popup itself is our own window.

use winit::event_loop::EventLoopProxy;

use crate::UserEvent;
use crate::icon;

/// Where the icon is on screen, in physical pixels (zero size if unknown)
#[derive(Clone, Copy, Debug, Default)]
pub struct Anchor {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Anchor {
    /// Some trays do not say where they are
    pub fn is_known(&self) -> bool {
        self.x != 0.0 || self.y != 0.0
    }
}

#[cfg(any(windows, target_os = "macos"))]
pub struct Tray {
    icon: tray_icon::TrayIcon,
}

#[cfg(any(windows, target_os = "macos"))]
impl Tray {
    /// Must run on the main thread after the event loop has started (macOS)
    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Result<Self, String> {
        use tray_icon::{MouseButtonState, TrayIconBuilder, TrayIconEvent};

        TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
            if let TrayIconEvent::Click {
                rect,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let anchor = Anchor {
                    x: rect.position.x,
                    y: rect.position.y,
                    w: rect.size.width as f64,
                    h: rect.size.height as f64,
                };
                let _ = proxy.send_event(UserEvent::TrayClicked(anchor));
            }
        }));
        #[cfg(target_os = "macos")]
        let builder = TrayIconBuilder::new().with_icon_templated(make_icon(false)?);
        #[cfg(not(target_os = "macos"))]
        let builder = TrayIconBuilder::new().with_icon(make_icon(false)?);
        let icon = builder
            .with_tooltip("retail")
            .with_menu_on_left_click(false)
            .build()
            .map_err(|e| e.to_string())?;
        Ok(Tray { icon })
    }

    pub fn set_state(&self, connected: bool, tooltip: &str) {
        if let Ok(icon) = make_icon(connected) {
            #[cfg(target_os = "macos")]
            let _ = self.icon.set_icon_templated(Some(icon));
            #[cfg(not(target_os = "macos"))]
            let _ = self.icon.set_icon(Some(icon));
        }
        let _ = self.icon.set_tooltip(Some(tooltip));
    }

    /// Where the icon is now, for a popup opened without a click on it
    /// (retail started again from the Start menu, search or Finder). None
    /// when the system does not say, as for an icon in Windows' overflow.
    pub fn anchor(&self) -> Option<Anchor> {
        let r = self.icon.rect()?;
        let a = Anchor {
            x: r.position.x,
            y: r.position.y,
            w: r.size.width as f64,
            h: r.size.height as f64,
        };
        (a.is_known() && a.w > 0.0).then_some(a)
    }
}

/// retail.app opened (from Finder, Launchpad, Spotlight) while this one
/// runs: macOS only makes it the active app, which shows the popup here.
/// Started hidden (`open -g`) it is not active at first.
#[cfg(target_os = "macos")]
pub fn on_activate(proxy: EventLoopProxy<UserEvent>) {
    use objc2_app_kit::{NSApplication, NSApplicationDidBecomeActiveNotification};
    use objc2_foundation::{MainThreadMarker, NSNotification, NSNotificationCenter};
    use std::ptr::NonNull;

    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let p = proxy.clone();
    let block = block2::RcBlock::new(move |_: NonNull<NSNotification>| {
        let _ = p.send_event(UserEvent::Activated);
    });
    // SAFETY: the name is AppKit's constant; the block only sends an event
    let token = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidBecomeActiveNotification),
            None,
            None,
            &block,
        )
    };
    // Observes for as long as the program runs
    std::mem::forget(token);
    if NSApplication::sharedApplication(mtm).isActive() {
        let _ = proxy.send_event(UserEvent::Activated);
    }
}

#[cfg(any(windows, target_os = "macos"))]
fn make_icon(connected: bool) -> Result<tray_icon::Icon, String> {
    let size = if cfg!(target_os = "macos") { 44 } else { 32 };
    tray_icon::Icon::from_rgba(
        icon::rgba(size, connected, cfg!(target_os = "macos")),
        size,
        size,
    )
    .map_err(|e| e.to_string())
}

#[cfg(target_os = "linux")]
pub struct Tray {
    handle: ksni::blocking::Handle<SniTray>,
}

#[cfg(target_os = "linux")]
pub struct SniTray {
    proxy: EventLoopProxy<UserEvent>,
    connected: bool,
    tooltip: String,
}

#[cfg(target_os = "linux")]
impl ksni::Tray for SniTray {
    fn id(&self) -> String {
        "retail".into()
    }

    fn title(&self) -> String {
        "retail".into()
    }

    fn activate(&mut self, x: i32, y: i32) {
        let anchor = Anchor {
            x: x as f64,
            y: y as f64,
            w: 0.0,
            h: 0.0,
        };
        let _ = self.proxy.send_event(UserEvent::TrayClicked(anchor));
    }

    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        [32u32, 64]
            .into_iter()
            .map(|size| {
                // StatusNotifierItem wants ARGB32 in network byte order
                let data = icon::rgba(size, self.connected, false)
                    .chunks_exact(4)
                    .flat_map(|p| [p[3], p[0], p[1], p[2]])
                    .collect();
                ksni::Icon {
                    width: size as i32,
                    height: size as i32,
                    data,
                }
            })
            .collect()
    }

    fn tool_tip(&self) -> ksni::ToolTip {
        ksni::ToolTip {
            title: self.tooltip.clone(),
            ..Default::default()
        }
    }
}

#[cfg(target_os = "linux")]
impl Tray {
    /// StatusNotifierItem gives a position only with a click
    pub fn anchor(&self) -> Option<Anchor> {
        None
    }

    pub fn new(proxy: EventLoopProxy<UserEvent>) -> Result<Self, String> {
        use ksni::blocking::TrayMethods;
        let handle = SniTray {
            proxy,
            connected: false,
            tooltip: "retail".into(),
        }
        .spawn()
        .map_err(|e| {
            format!("no StatusNotifier host (is a tray/appindicator extension running?): {e}")
        })?;
        Ok(Tray { handle })
    }

    pub fn set_state(&self, connected: bool, tooltip: &str) {
        let tooltip = tooltip.to_string();
        self.handle.update(move |t| {
            t.connected = connected;
            t.tooltip = tooltip;
        });
    }
}
