//! What retail's own programs for people (the tray app and the main app)
//! share: languages, settings, the local API, sending files.

pub mod config;
pub mod i18n;
pub mod local;
#[cfg(any(not(target_os = "macos"), test))]
mod pack;
#[cfg(not(target_os = "macos"))]
pub mod pick;
pub mod send;
pub mod server;
pub mod single;
pub mod words;
