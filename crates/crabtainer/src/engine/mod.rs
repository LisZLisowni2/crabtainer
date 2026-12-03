//! Core container engine.
//!
//! The engine is split into three concerns:
//!
//! - [`build`] — the Crabtainerfile DSL, instruction execution, and OCI spec
//!   generation that together turn a Crabtainerfile into a buildable layout.
//! - [`runtime`] — running containers: lifecycle orchestration, cgroup limits,
//!   named bridge networks with per-network IPAM, hosts-based name resolution,
//!   and the shared option types.
//! - [`support`] — low-level infrastructure shared by both: filesystem layout,
//!   host system configuration, and test utilities.

pub mod build;
pub mod runtime;
pub mod support;
