// SPDX-License-Identifier: GPL-3.0-only

//! What all Rusty apps share: a window, its controls, and how they look.
//!
//! - `window.rs`: opens the window and tells the program what happens in it.
//!   Start reading there.
//! - `ui.rs`: buttons, switches, text fields, lists
//! - `canvas.rs`, `icons.rs`, `theme.rs`: drawing
//! - `look.rs`: the colors and the language of the desktop, or your own
//! - `menu.rs`: menus and questions
//! - `settings.rs`: the settings page, made from a description in a file
//! - `terminal.rs`: a terminal that can be a part of the window

pub mod app_settings;
pub mod canvas;
pub mod clipboard;
pub mod files;
mod icon_theme;
pub mod icons;
pub mod lang;
pub mod look;
pub mod menu;
#[cfg(feature = "terminal")]
pub mod palette;
pub mod rows;
pub mod settings;
#[cfg(feature = "terminal")]
pub mod terminal;
pub mod theme;
pub mod touch;
pub mod ui;
pub mod wayland;
pub mod window;

pub use tiny_skia;
