//! Core library for `tapo-tray`.
//!
//! All domain logic (color math, LAN discovery validation, config/preset
//! persistence, Tapo LAN client, and the single-threaded worker actor) is kept
//! platform-independent so unit tests run identically on Linux and Windows.

pub mod color;
pub mod config;
pub mod discovery;
pub mod tapo_client;
pub mod worker;

#[cfg(windows)]
pub mod win32;
