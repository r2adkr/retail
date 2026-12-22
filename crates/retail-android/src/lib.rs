//! retail for Android. An app cannot start a daemon of its own, so the
//! daemon's sources are compiled into this library and run inside the app,
//! which gives them a tunnel (`VpnService`). `app` is what the app calls;
//! the app itself is in `app/`, built by `build.sh`.
//!
//! On other systems this crate is only `view`, for its tests.

// Hosting, updating, the local API: in the daemon's sources, not used here
#![cfg_attr(target_os = "android", allow(dead_code))]

#[cfg(target_os = "android")]
mod app;
#[cfg(target_os = "android")]
mod jni;
pub mod view;

#[cfg(target_os = "android")]
include!("../../retail-daemon/src/main.rs");
