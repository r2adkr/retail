//! Editing a text field with the keyboard and with a right-click menu

use winit::event::{KeyEvent, MouseButton};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::Window;

use crate::input::TextInput;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Edit {
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// What Ctrl (Command on macOS) with this key does. With a Hangul, Cyrillic
/// or other non-Latin layout the key gives a letter of that script (ㅍ for V),
/// so its place on the keyboard decides then.
fn shortcut(logical: &Key, physical: PhysicalKey) -> Option<Edit> {
    let latin = match logical {
        Key::Character(c) if c.is_ascii() => Some(c.to_lowercase()),
        _ => None,
    };
    let letter = match (&latin, physical) {
        (Some(c), _) => c.as_str(),
        (None, PhysicalKey::Code(KeyCode::KeyA)) => "a",
        (None, PhysicalKey::Code(KeyCode::KeyC)) => "c",
        (None, PhysicalKey::Code(KeyCode::KeyV)) => "v",
        (None, PhysicalKey::Code(KeyCode::KeyX)) => "x",
        _ => return None,
    };
    match letter {
        "a" => Some(Edit::SelectAll),
        "c" => Some(Edit::Copy),
        "v" => Some(Edit::Paste),
        "x" => Some(Edit::Cut),
        _ => None,
    }
}

/// Typing into a text field: editing keys, clipboard shortcuts, text
pub fn key(input: &mut TextInput, event: &KeyEvent, mods: ModifiersState) {
    let command = if cfg!(target_os = "macos") {
        mods.super_key()
    } else {
        mods.control_key()
    };
    match &event.logical_key {
        Key::Named(NamedKey::Backspace) => input.backspace(),
        Key::Named(NamedKey::Delete) => input.delete(),
        Key::Named(NamedKey::ArrowLeft) => input.left(),
        Key::Named(NamedKey::ArrowRight) => input.right(),
        Key::Named(NamedKey::Home) => input.home(),
        Key::Named(NamedKey::End) => input.end(),
        logical if command => {
            if let Some(edit) = shortcut(logical, event.physical_key) {
                apply(input, edit);
            }
        }
        _ => {
            if let Some(text) = &event.text {
                input.insert(text);
            }
        }
    }
}

/// Copying takes the whole field, since a part of it cannot be selected
pub fn apply(input: &mut TextInput, edit: Edit) {
    match edit {
        Edit::SelectAll => input.select_all(),
        Edit::Paste => {
            if let Ok(text) = arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
                input.insert(text.trim());
            }
        }
        Edit::Copy | Edit::Cut if input.secret || input.value.is_empty() => {}
        Edit::Copy | Edit::Cut => {
            let copied =
                arboard::Clipboard::new().and_then(|mut c| c.set_text(input.value.clone()));
            if edit == Edit::Cut && copied.is_ok() {
                input.clear();
            }
        }
    }
}

/// The right button, or Control with the left one on macOS
pub fn opens_menu(button: MouseButton, mods: ModifiersState) -> bool {
    button == MouseButton::Right
        || (cfg!(target_os = "macos") && button == MouseButton::Left && mods.control_key())
}

/// Shows the system's menu at the pointer and does what is chosen in it.
/// Returns once it is closed.
#[cfg(any(windows, target_os = "macos"))]
pub fn menu(window: &Window, input: &mut TextInput) {
    use crate::i18n::tr;
    use tray_icon::menu::{ContextMenu, Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    let copies = !input.secret && !input.value.is_empty();
    let items = [
        (Edit::Cut, tr("Cut"), copies),
        (Edit::Copy, tr("Copy"), copies),
        (Edit::Paste, tr("Paste"), true),
        (Edit::SelectAll, tr("Select all"), !input.value.is_empty()),
    ]
    .map(|(edit, text, on)| (edit, MenuItem::new(text, on, None)));
    let line = PredefinedMenuItem::separator();
    let menu = Menu::new();
    let [cut, copy, paste, all] = &items;
    if menu
        .append_items(&[&cut.1, &copy.1, &paste.1, &line, &all.1])
        .is_err()
    {
        return;
    }
    let Ok(handle) = window.window_handle() else {
        return;
    };
    // SAFETY: the handle belongs to `window`, which outlives the call
    unsafe {
        match handle.as_raw() {
            #[cfg(target_os = "macos")]
            RawWindowHandle::AppKit(h) => {
                menu.show_context_menu_for_nsview(h.ns_view.as_ptr(), None)
            }
            #[cfg(windows)]
            RawWindowHandle::Win32(h) => menu.show_context_menu_for_hwnd(h.hwnd.get(), None),
            _ => return,
        };
    }
    for chosen in MenuEvent::receiver().try_iter() {
        if let Some((edit, _)) = items.iter().find(|(_, i)| *i.id() == chosen.id) {
            apply(input, *edit);
        }
    }
}

/// Linux has no menu without GTK: the right button pastes, as in a terminal
#[cfg(not(any(windows, target_os = "macos")))]
pub fn menu(_: &Window, input: &mut TextInput) {
    apply(input, Edit::Paste);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shortcuts_work_in_any_layout() {
        let at = |c: &str, code| shortcut(&Key::Character(c.into()), PhysicalKey::Code(code));
        assert_eq!(at("v", KeyCode::KeyV), Some(Edit::Paste));
        assert_eq!(at("V", KeyCode::KeyV), Some(Edit::Paste));
        // Korean and Russian
        assert_eq!(at("ㅍ", KeyCode::KeyV), Some(Edit::Paste));
        assert_eq!(at("ㅊ", KeyCode::KeyC), Some(Edit::Copy));
        assert_eq!(at("ㅌ", KeyCode::KeyX), Some(Edit::Cut));
        assert_eq!(at("ㅁ", KeyCode::KeyA), Some(Edit::SelectAll));
        assert_eq!(at("м", KeyCode::KeyV), Some(Edit::Paste));
        // Dvorak has K where QWERTY has V, and V where it has the period
        assert_eq!(at("k", KeyCode::KeyV), None);
        assert_eq!(at("v", KeyCode::Period), Some(Edit::Paste));
        assert_eq!(at("ㅋ", KeyCode::KeyZ), None);
    }
}
