#[cfg(target_os = "macos")]
mod launchd;

#[cfg(windows)]
mod schtasks;

mod service;

#[cfg(target_os = "linux")]
mod systemd;

#[cfg(windows)]
pub(crate) use schtasks::quote;

pub(crate) use service::{copy_binary, install, installed_service_binary, restart, uninstall};
