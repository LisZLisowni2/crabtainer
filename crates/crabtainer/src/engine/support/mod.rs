//! Low-level infrastructure shared by the build and runtime groups.
//!
//! - [`paths`] — the on-disk layout of the crabtainer stores and runtime dirs.
//! - [`init`] — host system configuration (sysctl drop-in and the systemd
//!   autostart unit).
//! - `test_utils` — helpers for tests that mutate the environment (only
//!   compiled under `cfg(test)`).

pub mod paths;

pub mod init;
#[cfg(test)]
pub mod test_utils;
