//! Durable agent job admission and Linux systemd execution.

pub mod model;
pub mod scheduler;

#[cfg(target_os = "linux")]
pub mod cli;
#[cfg(target_os = "linux")]
pub mod engine;
#[cfg(target_os = "linux")]
pub mod recovery;
#[cfg(target_os = "linux")]
pub mod store;
#[cfg(target_os = "linux")]
pub mod systemd;
#[cfg(target_os = "linux")]
pub mod usage;
#[cfg(target_os = "linux")]
pub mod wait;

#[cfg(not(target_os = "linux"))]
pub mod portable;

use std::ffi::OsString;

/// Run the dispatcher CLI using an argv vector that includes argv[0].
///
/// Linux hosts can also route the hidden `__exec` invocation from their own
/// binary through this entry point when embedding the dispatcher library.
pub fn run(args: Vec<OsString>) -> anyhow::Result<()> {
    #[cfg(target_os = "linux")]
    {
        cli::run(args)
    }
    #[cfg(not(target_os = "linux"))]
    {
        portable::run(args)
    }
}
