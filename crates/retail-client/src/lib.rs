//! What retail's own programs for people (the tray app and the main app)
//! share: languages, settings, groups in words, the local API, sending files.

pub mod access;
pub mod awake;
pub mod config;
pub mod groups;
pub mod i18n;
pub mod local;
pub mod manage;
#[cfg(any(not(target_os = "macos"), test))]
mod pack;
#[cfg(not(target_os = "macos"))]
pub mod pick;
pub mod receive;
pub mod send;
pub mod server;
pub mod single;
pub mod terminal;
pub mod trust;
pub mod words;
