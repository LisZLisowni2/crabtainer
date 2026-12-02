use crate::engine::runtime::options::{ContainerStatus, RuntimeConfig};

pub fn render_hosts(me: &RuntimeConfig, others: &[RuntimeConfig]) -> String {
    let mut out = String::from("127.0.0.1 localhost\n::1 localhost ip6-localhost ip6-loopback\n");

    out.push_str(&format!("{} {}\n", me.ip_address, me.container_name));

    for other in others {
        if other.status != ContainerStatus::Active || other.container_name == me.container_name {
            continue;
        }

        let ip = me
            .networks
            .iter()
            .find(|n| other.networks.contains(n))
            .and_then(|n| other.network_ips.get(n));

        if let Some(ip) = ip {
            out.push_str(&format!("{} {}\n", ip, other.container_name));
        }
    }

    out
}
