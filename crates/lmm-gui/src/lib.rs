//! The `lmm` desktop shell.
//!
//! Exposed as a library so the views and design tokens are a real public API —
//! usable from an example or a future embedder — rather than dead code inside a
//! binary.

pub mod app;
pub mod theme;

pub use app::{LmmApp, ServeState, View};
pub use theme::Theme;
