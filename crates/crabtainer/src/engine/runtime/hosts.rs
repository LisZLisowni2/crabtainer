//! Per-container `/etc/hosts` generation and name resolution.
//!
//! Every container gets a generated `containers/<id>/hosts` file that is
//! bind-mounted over its `/etc/hosts`. Besides the loopback entries and the
//! container's own name, it lists every other `Active` container that shares
//! at least one network, resolved to that container's IP on a shared network.
//! This is how containers can reach each other by name without a DNS server.
//!
//! Files are regenerated when containers start/exit and by
//! [`refresh_container_states`](crate::engine::runtime::refresh::refresh_container_states).
//! Bulk refreshes are serialized through `<base>/hosts.lock` so concurrent
//! container operations do not clobber each other.
use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
};

use nix::mount::MsFlags;

use crate::engine::{
    runtime::options::{ContainerStatus, RuntimeConfig},
    support::paths::CrabtainerPaths,
};

/// Renders the `/etc/hosts` contents for one container.
///
/// The output always starts with the IPv4/IPv6 loopback entries and the
/// container's own `ip name` line. Each `others` entry is added only when it
/// is `Active`, is not the container itself, and shares at least one network
/// with it; the first shared network from `networks` determines which of the
/// other container's addresses is used.
///
/// # Arguments
///
/// * `name` - Name of the container being rendered (its `--name` or id).
/// * `ip` - The container's own primary IP address.
/// * `networks` - Networks the container is attached to, primary first.
/// * `others` - Persisted configs of all containers to consider.
pub fn render_hosts(
    name: &str,
    ip: Ipv4Addr,
    networks: &[String],
    others: &[RuntimeConfig],
) -> String {
    let mut out = String::from("127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n");

    out.push_str(&format!("{} {}\n", ip, name));

    for other in others {
        if other.status != ContainerStatus::Active || other.container_name == name {
            continue;
        }

        let ip = networks
            .iter()
            .find(|n| other.networks.contains(n))
            .and_then(|n| other.network_ips.get(n));

        if let Some(ip) = ip {
            out.push_str(&format!("{} {}\n", ip, other.container_name));
        }
    }

    out
}

/// Loads the persisted [`RuntimeConfig`] of every container.
///
/// Unreadable or malformed `config.json` files are skipped; a missing runtime
/// directory yields an empty list.
pub fn read_all_configs() -> Vec<RuntimeConfig> {
    let Ok(dir) = std::fs::read_dir(CrabtainerPaths::runtime_dir()) else {
        return vec![];
    };

    dir.flatten()
        .filter_map(|e| {
            let json = std::fs::read_to_string(e.path().join("config.json")).ok()?;
            serde_json::from_str(&json).ok()
        })
        .collect()
}

/// Writes a freshly rendered `hosts` file into `container_dir`.
///
/// Returns the path of the written file (`containers/<id>/hosts`), which the
/// runtime later bind-mounts over `/etc/hosts`.
///
/// # Errors
///
/// Returns an IO error when the file cannot be written.
pub fn write_hosts(
    container_dir: &Path,
    name: &str,
    ip: Ipv4Addr,
    networks: &[String],
) -> std::io::Result<PathBuf> {
    let path = container_dir.join("hosts");
    std::fs::write(&path, render_hosts(name, ip, networks, &read_all_configs()))?;
    Ok(path)
}

/// Bind-mounts a generated `hosts` file at `<rootfs>/etc/hosts`.
///
/// Creates `/etc` and an empty `/etc/hosts` first if the image does not
/// provide them, so the mount always has a target.
///
/// # Errors
///
/// Returns an error string if the directories/file cannot be created or the
/// bind mount fails.
pub fn bind_hosts(merged_rootfs: &Path, hosts_file: &Path) -> Result<(), String> {
    let target = merged_rootfs.join("etc/hosts");

    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create /etc: {}", e))?;
    }

    if !target.exists() {
        std::fs::File::create(&target)
            .map_err(|e| format!("Failed to create /etc/hosts: {}", e))?;
    }

    nix::mount::mount(
        Some(hosts_file),
        &target,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|e| format!("Failed to bind /etc/hosts: {}", e))
}

/// Takes an exclusive advisory lock on `<base>/hosts.lock`.
///
/// Returns `None` when the lock file cannot be opened or locked; callers may
/// then proceed without the lock and log a warning.
fn lock_hosts() -> Option<std::fs::File> {
    let path = CrabtainerPaths::base_dir().join("hosts.lock");

    let file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)
        .ok()?;

    file.lock().ok()?;
    Some(file)
}

/// Regenerates the `hosts` file of every `Active` container.
///
/// Holds the hosts lock for the duration of the update and only rewrites a
/// file when its contents actually changed. Containers without a `hosts`
/// file (or without a readable config) are skipped.
pub fn refresh_all_hosts() {
    let _lock = lock_hosts();
    if _lock.is_none() {
        eprintln!("[WARN] Could not lock hosts. Updating without lock");
    }

    let configs = read_all_configs();

    let Ok(dir) = std::fs::read_dir(CrabtainerPaths::runtime_dir()) else {
        return;
    };

    for entry in dir.flatten() {
        let path = entry.path();
        let hosts_path = path.join("hosts");
        if !hosts_path.exists() {
            continue;
        }

        let Some(me) = std::fs::read_to_string(path.join("config.json"))
            .ok()
            .and_then(|j| serde_json::from_str::<RuntimeConfig>(&j).ok())
        else {
            continue;
        };

        if me.status != ContainerStatus::Active {
            continue;
        }

        let new = render_hosts(&me.container_name, me.ip_address, &me.networks, &configs);
        if std::fs::read_to_string(&hosts_path).ok().as_deref() == Some(new.as_str()) {
            continue;
        }

        if let Err(e) = std::fs::write(&hosts_path, new) {
            eprintln!(
                "[WARN] Failed to update hosts for {}: {}",
                me.container_name, e
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::runtime::options::RestartPolicy;
    use std::collections::HashMap;
    use std::net::Ipv4Addr;

    fn cfg(name: &str, nets: &[(&str, [u8; 4])], status: ContainerStatus) -> RuntimeConfig {
        let network_ips: HashMap<String, Ipv4Addr> = nets
            .iter()
            .map(|(n, ip)| (n.to_string(), Ipv4Addr::from(*ip)))
            .collect();
        RuntimeConfig {
            layout_name: "l".into(),
            container_name: name.into(),
            status,
            restart_policy: RestartPolicy::Never,
            workdir: "/".into(),
            ip_address: Ipv4Addr::from(nets[0].1),
            memory_limit: 0,
            cpu_limit: 0,
            args: vec![],
            pid: 1,
            boot_id: String::new(),
            is_detached: true,
            rm: false,
            ports: vec![],
            envs: vec![],
            volumes: vec![],
            networks: nets.iter().map(|(n, _)| n.to_string()).collect(),
            network_ips,
        }
    }

    #[test]
    fn lists_active_containers_from_shared_network() {
        let me = cfg(
            "a",
            &[("default", [172, 19, 0, 2])],
            ContainerStatus::Active,
        );
        let other = cfg(
            "b",
            &[("default", [172, 19, 0, 3])],
            ContainerStatus::Active,
        );
        let out = render_hosts(&me.container_name, me.ip_address, &me.networks, &[other]);
        assert!(out.contains("172.19.0.2 a"));
        assert!(out.contains("172.19.0.3 b"));
    }

    #[test]
    fn skips_other_network_and_stopped() {
        let me = cfg(
            "a",
            &[("default", [172, 19, 0, 2])],
            ContainerStatus::Active,
        );
        let b = cfg(
            "b",
            &[("default", [172, 19, 0, 4])],
            ContainerStatus::Stopped,
        );
        let c = cfg("c", &[("other", [172, 20, 0, 2])], ContainerStatus::Active);
        let out = render_hosts(&me.container_name, me.ip_address, &me.networks, &[b, c]);
        assert!(out.contains("172.19.0.2 a"));
        assert!(!out.contains(" b"));
        assert!(!out.contains(" c"));
    }
}
