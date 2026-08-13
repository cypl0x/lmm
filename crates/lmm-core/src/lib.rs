//! The `lmm` kernel: what a machine can do, what it will accept, and where it
//! keeps its state.
//!
//! * [`capabilities`] — automatic discovery of a machine's build capacity,
//!   expressed in Nix's own vocabulary so it interoperates with `nix.conf`
//!   without a translation layer.
//! * [`scheduler`] — admission control and bounded parallel execution.
//! * [`config`] — persistent configuration and identity paths.
//!
//! Nothing here is aware of the network or of any particular UI; that keeps the
//! CLI, TUI, GUI and MCP server all driving the same logic rather than each
//! growing its own variant.

pub mod capabilities;
pub mod config;
pub mod scheduler;

pub use capabilities::{Capabilities, GpuInfo, GpuVendor, System};
pub use config::{Config, Paths};
pub use scheduler::{Job, JobId, JobState, Limits, Rejection, Scheduler};
