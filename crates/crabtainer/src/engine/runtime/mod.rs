//! Running containers.
//!
//! - [`options`] — shared option/state types used by both the runtime
//!   orchestrator and the resource controllers.
//! - [`container`] — container lifecycle: overlayfs mount, namespace
//!   creation, pivot root, and process exec.
//! - [`cgroups`] — cgroup v2 resource limits and process attachment.
//! - [`network`] — named bridge networks, per-network IPAM, veth wiring, and
//!   iptables NAT/port-forwarding rules.
//! - [`hosts`] — per-container `/etc/hosts` generation and live refresh for
//!   container name resolution.
//! - [`volume`] — the persisted named-volume config.
//! - [`autostart`] — re-spawn detached containers after a host reboot.
//! - [`exec`] — execute a command inside a running container.
//! - [`refresh`] — reconcile container states after crashes or reboots.
//! - [`start`] — manually start or restart an existing container.
//! - [`stop`] — stop an active container.

pub mod autostart;
pub mod cgroups;
pub mod container;
pub mod exec;
pub mod hosts;
pub mod network;
pub mod options;
pub mod refresh;
pub mod start;
pub mod stop;
pub mod volume;
