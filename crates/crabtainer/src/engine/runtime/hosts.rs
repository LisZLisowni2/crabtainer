use std::{
    net::Ipv4Addr,
    path::{Path, PathBuf},
};

use nix::mount::MsFlags;

use crate::engine::{
    runtime::options::{ContainerStatus, RuntimeConfig},
    support::paths::CrabtainerPaths,
};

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

pub fn write_hosts(
    container_dir: &Path,
    name: &str,
    ip: Ipv4Addr,
    networks: &[String],
) -> std::io::Result<PathBuf> {
    let path = container_dir.join("hosts");
    println!("{}", path.display());
    std::fs::write(&path, render_hosts(name, ip, networks, &read_all_configs()))?;
    Ok(path)
}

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
