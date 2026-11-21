use std::ffi::OsString;

#[cfg(target_os = "linux")]
#[path = "linux/mod.rs"]
mod platform;

#[cfg(not(target_os = "linux"))]
#[path = "portable.rs"]
mod platform;

#[cfg(all(target_os = "linux", test))]
#[path = "portable.rs"]
mod portable_test_backend;

/// Run the `tmp-ttl` command with a full argv vector, including argv[0].
pub fn run(args: Vec<OsString>) -> anyhow::Result<()> {
    platform::run(args)
}
