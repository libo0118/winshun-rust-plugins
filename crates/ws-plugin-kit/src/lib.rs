//! WinShun pure-Rust native resident plugin toolkit.
//!
//! - [`rpc`]: WinShun JSON-RPC 2.0 protocol layer over newline-delimited UTF-8 stdio.
//! - [`win32`]: Win32 clipboard, IPv4 subnet detection/watcher, WinHTTP client with cancellation,
//!   system theme query, and plugin data directory resolution.
//! - [`svg`]: Lightweight zero-extra-dependency SVG parser, `vehicles.json` animation catalog,
//!   and (on Windows) pure-software Direct2D vector renderer.
//! - [`d2d`] (Windows): Direct2D + DirectWrite renderer and drawing primitives.
//! - [`taskbar`] (Windows): Win11 `Shell_TrayWnd` native embedded taskbar capsule widget.
//! - [`popup`] (Windows): Win11 Acrylic rounded flyout popup card.

pub mod rpc;
pub mod svg;
pub mod win32;

#[cfg(windows)]
pub mod d2d;
#[cfg(windows)]
pub mod taskbar;
#[cfg(windows)]
pub mod popup;
