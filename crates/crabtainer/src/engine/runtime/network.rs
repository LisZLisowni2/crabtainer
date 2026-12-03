//! Container networking: named bridge networks, veth wiring, IPAM, and
//! iptables rules.
//!
//! A [`Network`] is a persisted `(name, bridge, subnet)` triple. The built-in
//! `default` network uses the `crabtainer0` bridge and `172.19.0.0/16`, while
//! additional networks get an auto-selected subnet (or an explicit one) and an
//! auto-selected bridge. One [`NetworkManager`] is created per network to
//! create its bridge, attach per-container veth pairs into the container's
//! network namespace, and manage iptables NAT/forward/isolation rules
//! (including port forwarding). Each network has its own [`Ipam`], which
//! leases addresses from that network's subnet and persists allocations to a
//! JSON database so they survive restarts.

use futures::stream::TryStreamExt;
use ipnet::Ipv4Net;
use rtnetlink::{
    Handle, LinkBridge, LinkMessageBuilder, LinkUnspec, LinkVeth, RouteMessageBuilder,
    new_connection,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, read_to_string};
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::net::Ipv4Addr;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Mutex;

use crate::engine::runtime::options::{ContainerStatus, RuntimeConfig};
use crate::engine::support::paths::CrabtainerPaths;

/// The iptables rule strings shared by one bridge network.
struct NetworkRules {
    /// Outbound NAT for the network's subnet.
    masquerade: String,
    /// Allow forwarding from the subnet out through the bridge.
    forward: String,
    /// Accept established/related return traffic from the bridge.
    returning: String,
    /// Allow traffic between containers on the same bridge.
    intra: String,
}

/// Builds the [`NetworkRules`] for a bridge and its subnet.
fn network_rules(bridge: &str, subnet: &str) -> NetworkRules {
    NetworkRules {
        masquerade: format!("-s {} ! -o {} -j MASQUERADE", subnet, bridge),
        forward: format!("-s {} -o {} -j ACCEPT", subnet, bridge),
        returning: format!(
            "-o {} -m conntrack --ctstate RELATED,ESTABLISHED -j ACCEPT",
            bridge
        ),
        intra: format!("-i {0} -o {0} -j ACCEPT", bridge),
    }
}

/// A named bridge network containers can be attached to.
///
/// Stored as `<base>/networks/<name>/network.json`. The built-in default
/// network (see [`Network::default_network`]) is always available even when it
/// has not been materialized on disk yet.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Network {
    /// User-facing network name (e.g. `default`, `backend`).
    pub name: String,
    /// Host bridge interface backing this network (e.g. `crabtainer0`).
    pub bridge_name: String,
    /// IPv4 subnet routed through the bridge.
    pub subnet: Ipv4Net,
}

impl Network {
    /// Returns the built-in default network: `default` on bridge
    /// `crabtainer0` with subnet `172.19.0.0/16`.
    pub fn default_network() -> Self {
        Self {
            name: "default".to_string(),
            bridge_name: "crabtainer0".to_string(),
            subnet: "172.19.0.0/16".parse().unwrap(),
        }
    }

    /// Directory holding this network's persisted state
    /// (`<base>/networks/<name>`).
    pub fn base_dir(&self) -> PathBuf {
        CrabtainerPaths::networks_dir().join(&self.name)
    }

    /// Path of this network's IPAM database
    /// (`<base>/networks/<name>/ipam.json`).
    pub fn ipam_path(&self) -> PathBuf {
        self.base_dir().join("ipam.json")
    }

    /// First usable host address of the subnet, used as the bridge gateway.
    pub fn gateway(&self) -> Ipv4Addr {
        self.subnet.hosts().next().unwrap()
    }

    /// Prefix length of the subnet (e.g. `16` for `/16`).
    pub fn prefix(&self) -> u8 {
        self.subnet.prefix_len()
    }

    /// Loads every persisted network from `<base>/networks`.
    ///
    /// The built-in `default` network is appended when no `default` entry
    /// exists on disk, so callers can always resolve it by name.
    pub fn all() -> Vec<Network> {
        let store = CrabtainerPaths::networks_dir();
        let mut nets: Vec<Network> = fs::read_dir(store)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| fs::read_to_string(e.path().join("network.json")).ok())
            .filter_map(|s| serde_json::from_str(&s).ok())
            .collect();

        if !nets.iter().any(|n| n.name == "default") {
            nets.push(Network::default_network());
        }
        nets
    }

    /// Persists this network as `network.json` under [`base_dir`](Self::base_dir).
    ///
    /// # Errors
    ///
    /// Returns an IO error when the directory cannot be created or the file
    /// cannot be written.
    pub fn save(&self) -> std::io::Result<()> {
        let dir = self.base_dir();
        fs::create_dir_all(&dir)?;
        fs::write(
            dir.join("network.json"),
            serde_json::to_string_pretty(self)?,
        )
    }

    /// Builds a new named network, rejecting duplicate names and overlapping
    /// subnets.
    ///
    /// When `subnet` is `None`, the first free `/16` in `172.20.0.0/16` …
    /// `172.31.0.0/16` is chosen. The bridge is the first unused
    /// `crabtainer<N>`; since the default network owns `crabtainer0`, the
    /// first custom network gets `crabtainer1`.
    ///
    /// # Errors
    ///
    /// Returns a human-readable error string for duplicate names, invalid
    /// subnets, exhausted subnet space, or overlaps with `existing`.
    pub fn new_named(
        name: &str,
        subnet: Option<&str>,
        existing: &[Network],
    ) -> Result<Network, String> {
        if existing.iter().any(|n| n.name == name) {
            return Err(format!("Network {} already exists", name));
        }

        let subnet: Ipv4Net = match subnet {
            Some(s) => s
                .parse()
                .map_err(|_| format!("Invalid subnet: {}", subnet.unwrap()))?,
            None => (20..=31u8)
                .map(|b| Ipv4Net::new(Ipv4Addr::new(172, b, 0, 0), 16).unwrap())
                .find(|c| {
                    !existing
                        .iter()
                        .any(|n| n.subnet.contains(c) || c.contains(&n.subnet))
                })
                .ok_or("No free subnet left")?,
        };

        if existing
            .iter()
            .any(|n| n.subnet.contains(&subnet) || subnet.contains(&n.subnet))
        {
            return Err(format!(
                "Subnet {} overlaps with an existing network",
                subnet
            ));
        }

        let bridge_name = (0..)
            .map(|i| format!("crabtainer{}", i))
            .find(|b| !existing.iter().any(|n| &n.bridge_name == b))
            .unwrap();

        Ok(Network {
            name: name.into(),
            bridge_name,
            subnet,
        })
    }

    /// Looks up a network by name, including the implicit `default` network.
    ///
    /// # Errors
    ///
    /// Returns an error string pointing at `crabtainer network create` when
    /// the name is unknown.
    pub fn get(name: &str) -> Result<Network, String> {
        Network::all()
            .into_iter()
            .find(|n| n.name == name)
            .ok_or_else(|| {
                format!(
                    "Network '{0}' not found (create it with 'crabtainer network create')",
                    name
                )
            })
    }

    /// Resolves a list of network names into [`Network`] values.
    ///
    /// Names must be non-empty and unique; the first entry is the container's
    /// primary network (it carries the default route).
    ///
    /// # Errors
    ///
    /// Returns an error string for an empty list, duplicate names, or unknown
    /// networks.
    pub fn resolve_all(names: &[String]) -> Result<Vec<Network>, String> {
        if names.is_empty() {
            return Err("Container needs at least one network".to_string());
        }

        let mut nets: Vec<Network> = Vec::new();

        for name in names {
            if nets.iter().any(|n| &n.name == name) {
                return Err(format!("Network '{}' given more than once", name));
            }

            nets.push(Network::get(name)?);
        }

        Ok(nets)
    }

    /// Returns the names of all `Active` containers attached to `name`.
    ///
    /// Used to refuse deleting a network that is still in use.
    pub fn active_users(name: &str) -> Vec<String> {
        let Ok(dir) = fs::read_dir(CrabtainerPaths::runtime_dir()) else {
            return vec![];
        };

        dir.flatten()
            .filter_map(|e| {
                let json = fs::read_to_string(e.path().join("config.json")).ok()?;
                let cfg: RuntimeConfig = serde_json::from_str(&json).ok()?;
                (cfg.status == ContainerStatus::Active && cfg.networks.iter().any(|n| n == name))
                    .then_some(cfg.container_name)
            })
            .collect()
    }

    /// Allocates one IP address per network in `nets` for container `id`.
    ///
    /// Addresses are leased from each network's own IPAM database. If any
    /// allocation fails, the leases already obtained are released again so no
    /// addresses leak.
    ///
    /// # Errors
    ///
    /// Returns an error string naming the failing network.
    pub async fn allocate_ips(nets: &[Network], id: &String) -> Result<Vec<Ipv4Addr>, String> {
        let mut ips = Vec::new();

        for n in nets {
            let res = async {
                let ipam =
                    Ipam::new(&n.subnet.to_string(), n.ipam_path()).map_err(|e| e.to_string())?;
                ipam.allocate(id).await.map_err(|e| e.to_string())
            }
            .await;

            match res {
                Ok(ip) => ips.push(ip),
                Err(e) => {
                    Network::release_ips(&nets[..ips.len()], id).await;
                    return Err(format!("Network '{}': {}", n.name, e));
                }
            }
        }
        Ok(ips)
    }

    /// Releases the leases held by container `id` in every network in `nets`.
    ///
    /// Failures are logged as warnings and do not abort the remaining
    /// releases.
    pub async fn release_ips(nets: &[Network], id: &String) {
        for n in nets {
            if let Ok(ipam) = Ipam::new(&n.subnet.to_string(), n.ipam_path())
                && let Err(e) = ipam.release(id).await
            {
                eprintln!("[WARN] Failed to release IP in '{}': {}", n.name, e);
            }
        }
    }
}

/// Manages bridge networking for one [`Network`].
///
/// Owns an rtnetlink [`Handle`] plus the identity of the bridge (for example
/// `crabtainer0`) and its subnet. Instances are created per network — one per
/// container spawn when several networks are attached, or one for host-level
/// operations such as `network create`/`network rm`.
pub struct NetworkManager {
    /// rtnetlink connection handle used for all netlink requests.
    handle: Handle,
    /// Name of the bridge interface backing this network.
    bridge_name: String,
    /// Gateway IP of the network's subnet on the bridge.
    gateway_ip: Ipv4Addr,
    /// Prefix length of the network's subnet (e.g. `16` for `/16`).
    subnet_prefix: u8,
}

/// A single `host:container` port forwarding mapping.
pub struct PortForwarding {
    /// Port on the host side.
    host: String,
    /// Port on the container side.
    container: String,
}

impl PortForwarding {
    /// Creates a port forwarding entry from a host port and a container port.
    pub fn new(host_port: String, container_port: String) -> Self {
        Self {
            host: host_port,
            container: container_port,
        }
    }
}

/// Errors that can occur during IP address management.
#[derive(Error, Debug)]
pub enum IpamError {
    /// The subnet has no free addresses left to allocate.
    #[error("Subnet exhausted: no available IPs left")]
    SubnetExhausted,
    /// The requested address is already leased to another container.
    #[error("IP {0} is already allocated")]
    AlreadyAllocated(Ipv4Addr),
    /// The given container has no lease to release.
    #[error("Container {0} has no allocated IP")]
    ContainerNotFound(String),
    /// Underlying filesystem error while loading or persisting state.
    #[error("IO Error: {0}")]
    Io(#[from] std::io::Error),
    /// State database could not be serialized or deserialized.
    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),
}

/// Serializable snapshot of one network's IPAM state, stored in
/// `<base>/networks/<name>/ipam.json`.
#[derive(Debug, Serialize, Deserialize)]
pub struct IpamState {
    /// The subnet addresses are allocated from.
    subnet: Ipv4Net,
    /// Gateway address reserved at the start of the subnet.
    gateway: Ipv4Addr,
    /// Container id → leased IP address.
    allocations: HashMap<String, Ipv4Addr>,
}

/// Allocates and releases container IP addresses from one network's subnet.
///
/// State is persisted to that network's JSON database on every mutation, so
/// leases survive process restarts. A lock file serializes concurrent
/// allocations, and a temporary file plus rename keeps each write atomic.
pub struct Ipam {
    /// Path of the JSON state database.
    db_path: PathBuf,
    /// In-memory state, shared behind an async mutex.
    state: Arc<Mutex<IpamState>>,
}

impl Ipam {
    /// Loads an existing IPAM database or creates a new one for `subnet_cidr`.
    ///
    /// For a new database the first address of the subnet is reserved as the
    /// gateway and the initial state is persisted immediately.
    ///
    /// # Arguments
    ///
    /// * `subnet_cidr` - Subnet in CIDR form, e.g. `172.19.0.0/16`.
    /// * `db_path` - Where the state database lives (or should be created).
    ///
    /// # Errors
    ///
    /// Returns [`IpamError`] when the CIDR is invalid or the database cannot
    /// be read or written.
    pub fn new<P: AsRef<Path>>(subnet_cidr: &str, db_path: P) -> Result<Self, IpamError> {
        let path = db_path.as_ref().to_path_buf();
        let _flock = Self::lock_db(&path)?;

        let state = if path.exists() {
            let mut file = File::open(&path)?;
            let mut contents = String::new();
            file.read_to_string(&mut contents)?;
            serde_json::from_str(&contents)?
        } else {
            let subnet: Ipv4Net = subnet_cidr.parse().map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidInput, "Invalid CIDR block")
            })?;

            let mut hosts = subnet.hosts();
            let gateway = hosts.next().ok_or(IpamError::SubnetExhausted)?;

            let new_state = IpamState {
                subnet,
                gateway,
                allocations: HashMap::new(),
            };

            let ipam = Self {
                db_path: db_path.as_ref().to_path_buf(),
                state: Arc::new(Mutex::new(new_state)),
            };

            let guard = futures::executor::block_on(ipam.state.lock());
            ipam.persist_sync(&guard)?;
            drop(guard);

            return Ok(ipam);
        };

        Ok(Self {
            db_path: path,
            state: Arc::new(Mutex::new(state)),
        })
    }

    /// Returns the gateway IP of the subnet.
    pub async fn gateway(&self) -> Ipv4Addr {
        let state = self.state.lock().await;

        state.gateway
    }

    /// Returns the prefix length of the subnet (e.g. `16` for `/16`).
    pub async fn subnet(&self) -> u8 {
        let state = self.state.lock().await;

        state.subnet.prefix_len()
    }

    /// Allocates an IP address for `container_id`, handing back an existing
    /// lease if the container already has one.
    ///
    /// The gateway address is never handed out. Returns
    /// [`IpamError::SubnetExhausted`] when no address is free. The updated
    /// state is persisted before returning.
    pub async fn allocate(&self, container_id: &String) -> Result<Ipv4Addr, IpamError> {
        let mut state = self.state.lock().await;
        let _flock = Self::lock_db(&self.db_path)?;
        *state = Self::load_state(&self.db_path)?;

        if let Some(&ip) = state.allocations.get(container_id) {
            return Ok(ip);
        }

        let allocated_set: std::collections::HashSet<Ipv4Addr> =
            state.allocations.values().copied().collect();

        let _gateway = state.gateway;
        let next_ip = state
            .subnet
            .hosts()
            .skip(1)
            .find(|ip| !allocated_set.contains(ip))
            .ok_or(IpamError::SubnetExhausted)?;

        state.allocations.insert(container_id.clone(), next_ip);
        self.persist_sync(&state)?;

        Ok(next_ip)
    }

    /// Releases the IP lease of `container_id`, returning the freed address.
    ///
    /// Returns [`IpamError::ContainerNotFound`] when the container has no
    /// lease. The updated state is persisted before returning.
    pub async fn release(&self, container_id: &String) -> Result<Ipv4Addr, IpamError> {
        let mut state = self.state.lock().await;
        let _flock = Self::lock_db(&self.db_path)?;
        *state = Self::load_state(&self.db_path)?;

        let released_ip = state
            .allocations
            .remove(container_id)
            .ok_or_else(|| IpamError::ContainerNotFound(container_id.clone()))?;

        self.persist_sync(&state)?;
        Ok(released_ip)
    }

    fn lock_db(db_path: &Path) -> Result<File, IpamError> {
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(db_path.with_extension("lock"))?;

        file.lock()?;
        Ok(file)
    }

    fn load_state(db_path: &Path) -> Result<IpamState, IpamError> {
        let contents = read_to_string(db_path)?;
        Ok(serde_json::from_str(&contents)?)
    }

    /// Persists `state` to the database atomically (temp file + rename).
    ///
    /// Creates the parent directory if needed and fsyncs the file before
    /// renaming it into place.
    fn persist_sync(&self, state: &IpamState) -> Result<(), IpamError> {
        if let Some(parent) = self.db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        let tmp_path = self.db_path.with_extension("tmp");
        {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp_path)?;

            let serialized = serde_json::to_string_pretty(state)?;
            file.write_all(serialized.as_bytes())?;
            file.sync_all()?;
        }

        std::fs::rename(&tmp_path, &self.db_path)?;
        Ok(())
    }
}

impl NetworkManager {
    /// Creates a [`NetworkManager`] for `net` on a fresh rtnetlink connection.
    ///
    /// # Arguments
    ///
    /// * `net` - Network whose bridge name, subnet, and prefix are driven.
    ///
    /// # Errors
    ///
    /// Fails when a netlink connection cannot be established.
    pub async fn new(net: &Network) -> Result<Self, Box<dyn std::error::Error>> {
        let (connection, handle, _) = new_connection()?;
        tokio::spawn(connection);

        Ok(Self {
            handle,
            bridge_name: net.bridge_name.clone(),
            gateway_ip: net.subnet.hosts().next().unwrap(),
            subnet_prefix: net.subnet.prefix_len(),
        })
    }

    /// Creates the host-side network: the bridge interface, its gateway
    /// address, bringing it up, and the iptables NAT/forward/isolation rules.
    ///
    /// Returns early when the bridge already exists, so it is safe to call on
    /// every container start.
    ///
    /// # Errors
    ///
    /// Fails if any netlink operation or iptables call fails.
    pub async fn ensure_network(&self) -> Result<(), Box<dyn std::error::Error>> {
        if self.get_link_index(self.bridge_name.as_str()).await.is_ok() {
            return Ok(());
        }

        self.handle
            .link()
            .add(LinkBridge::new(self.bridge_name.as_str()).build())
            .execute()
            .await?;

        println!("[NETWORK] Created new bridge: {}", self.bridge_name);

        let bridge_idx = self.get_link_index(self.bridge_name.as_str()).await?;

        self.handle
            .address()
            .add(
                bridge_idx,
                std::net::IpAddr::V4(self.gateway_ip),
                self.subnet_prefix,
            )
            .execute()
            .await?;

        println!("[NETWORK] Set IP for bridge: {}", self.bridge_name);

        self.handle
            .link()
            .set(
                LinkMessageBuilder::<LinkUnspec>::default()
                    .index(bridge_idx)
                    .up()
                    .build(),
            )
            .execute()
            .await?;
        println!("[NETWORK] Set UP bridge: {}", self.bridge_name);

        println!("[NETWORK] Setting iptables rules");
        let subnet_mask = Ipv4Net::new(self.gateway_ip, self.subnet_prefix)?
            .trunc()
            .to_string();
        self.add_iptables_rules(&self.bridge_name, &subnet_mask)
            .await?;
        self.add_isolation_rules(&self.bridge_name, &subnet_mask)
            .await?;

        Ok(())
    }

    /// Adds the iptables rules that give containers outbound connectivity.
    ///
    /// Creates a `CRABTAINER` chain in the `filter` table and appends the
    /// rules needed for outbound MASQUERADE, container-subnet forwarding,
    /// connection tracking of return traffic, and a hook from the `FORWARD`
    /// chain into the `CRABTAINER` chain. Existing rules are left untouched.
    ///
    /// # Arguments
    ///
    /// * `bridge_name` - Name of the bridge (`crabtainer0`).
    /// * `subnet_mask` - Container subnet in CIDR form, e.g. `172.19.0.0/16`.
    ///
    /// # Errors
    ///
    /// Fails if iptables cannot be invoked or a chain/rule cannot be managed.
    pub async fn add_iptables_rules(
        &self,
        bridge_name: &str,
        subnet_mask: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ipt = iptables::new(false)?;
        let rules = network_rules(bridge_name, subnet_mask);

        if !ipt.chain_exists("filter", "CRABTAINER")? {
            ipt.new_chain("filter", "CRABTAINER")?;
            println!("[IPTABLES] Created new chain: CRABTAINER");
        }

        if !ipt.exists("nat", "POSTROUTING", &rules.masquerade)? {
            ipt.append("nat", "POSTROUTING", &rules.masquerade)?;
            println!("[IPTABLES] Added NAT rule: {}", subnet_mask);
        }

        if !ipt.exists("filter", "CRABTAINER", &rules.forward)? {
            ipt.append("filter", "CRABTAINER", &rules.forward)?;
            println!(
                "[IPTABLES] Allowed forwarding from {} to {}",
                subnet_mask, bridge_name
            );
        }

        if !ipt.exists("filter", "CRABTAINER", &rules.returning)? {
            ipt.append("filter", "CRABTAINER", &rules.returning)?;
            println!("[IPTABLES] Added filter rule for {}", bridge_name);
        }

        if !ipt.exists("filter", "FORWARD", "-j CRABTAINER")? {
            ipt.append("filter", "FORWARD", "-j CRABTAINER")?;
            println!("[IPTABLES] Appended CRABTAINER chain to FORWARD");
        }

        /*
        let second_forward_rule = "-m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT";

        if !ipt.exists("filter", "FORWARD", second_forward_rule)? {
            ipt.append("filter", "FORWARD", second_forward_rule)?;
            println!("[IPTABLES] Added forward rule for port forwarding")
        }
        */

        Ok(())
    }

    /// Removes the iptables rules created by
    /// [`add_iptables_rules`](Self::add_iptables_rules).
    ///
    /// Note: this implementation's rule strings do not always match the ones
    /// added, so it is mostly best-effort cleanup.
    ///
    /// # Arguments
    ///
    /// * `bridge_name` - Name of the bridge (`crabtainer0`).
    /// * `subnet_mask` - Container subnet in CIDR form.
    ///
    /// # Errors
    ///
    /// Fails if iptables cannot be invoked.
    pub async fn remove_iptables_rules(
        &self,
        bridge_name: &str,
        subnet_mask: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ipt = iptables::new(false)?;
        let rules = network_rules(bridge_name, subnet_mask);

        if ipt.exists("nat", "POSTROUTING", &rules.masquerade)? {
            ipt.delete("nat", "POSTROUTING", &rules.masquerade)?;
        }

        for rule in [&rules.forward, &rules.returning, &rules.intra] {
            if ipt.exists("filter", "FORWARD", rule)? {
                ipt.delete("filter", "FORWARD", rule)?;
            }
        }

        /*
        let second_forward_rule = "-m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT";

        if ipt.exists("filter", "FORWARD", second_forward_rule)? {
            ipt.append("filter", "FORWARD", second_forward_rule)?;
            println!("[IPTABLES] Added forward rule for port forwarding")
        }
        */

        Ok(())
    }

    /// Installs the rules that keep crabtainer networks isolated from each
    /// other while allowing traffic within one bridge.
    ///
    /// An `ACCEPT` for traffic that stays on this bridge and a `DROP` for
    /// traffic between any two `crabtainer*` bridges are inserted at the top
    /// of the `CRABTAINER` chain, with the `ACCEPT` evaluated first.
    async fn add_isolation_rules(
        &self,
        bridge_name: &str,
        subnet_mask: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ipt = iptables::new(false)?;
        let rules = network_rules(bridge_name, subnet_mask);

        let drop_rule = "-i crabtainer+ -o crabtainer+ -j DROP";
        if !ipt.exists("filter", "CRABTAINER", drop_rule)? {
            ipt.insert("filter", "CRABTAINER", drop_rule, 1)?;
        }

        if !ipt.exists("filter", "CRABTAINER", &rules.intra)? {
            ipt.insert("filter", "CRABTAINER", &rules.intra, 1)?;
        }

        Ok(())
    }

    /// Attaches a container to the bridge using a caller-provided netlink
    /// [`Handle`].
    ///
    /// Builds a temporary [`NetworkManager`] around the supplied handle (e.g.
    /// one already entered into the container's network namespace) and
    /// delegates to [`attach_container`](Self::attach_container). Failures
    /// are logged, not propagated.
    pub async fn attach_container_with_custom_handle(
        &self,
        container_id: &str,
        container_pid: i32,
        ip: Ipv4Addr,
        handle: Handle,
        index: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let temp_network_manager = Self {
            gateway_ip: self.gateway_ip,
            bridge_name: self.bridge_name.clone(),
            subnet_prefix: self.subnet_prefix,
            handle,
        };

        if let Err(e) = temp_network_manager
            .attach_container(container_id, container_pid, ip, index)
            .await
        {
            eprintln!("[NETWORK] Failed to attach container to IP address: {}", e);
        };

        Ok(())
    }

    /// Parses raw port strings into [`PortForwarding`] entries.
    ///
    /// Supported formats (see the comment inside the function):
    ///
    /// - single pair: `3432:5835`
    /// - equal-sized ranges: `2000-3000:2000-3000` (expanded pair by pair)
    ///
    /// Ranges of different sizes or mixed single/range forms are rejected.
    ///
    /// # Errors
    ///
    /// Returns an error string for malformed or mismatched port specs.
    pub async fn handle_ports(&self, ports: Vec<String>) -> Result<Vec<PortForwarding>, String> {
        /*
         * Possible values:
         * - 3432:5835
         * - 2000-3000:2000-3000
         * */
        /*
         *   TODO: Handle offsets in ranges (like 2000-3000:2100-3100)
         * */
        let mut parsed_ports: Vec<PortForwarding> = Vec::new();

        for port_str in ports {
            let parts: Vec<&str> = port_str.split(':').collect();

            if parts.len() == 2 {
                let first_part = parts[0].to_string();
                let second_part = parts[1].to_string();
                if first_part.contains('-') && second_part.contains('-') {
                    let separated_first_part: Vec<&str> = first_part.split('-').collect();
                    let separated_second_part: Vec<&str> = second_part.split('-').collect();
                    let lower_bound_first = separated_first_part[0]
                        .parse::<u32>()
                        .expect("[ERROR] Failed to parse to u32 lower_bound_first");
                    let upper_bound_first = separated_first_part[1]
                        .parse::<u32>()
                        .expect("[ERROR] Failed to parse to u32 upper_bound_first");
                    let lower_bound_second = separated_second_part[0]
                        .parse::<u32>()
                        .expect("[ERROR] Failed to parse to u32 lower_bound_second");
                    let upper_bound_second = separated_second_part[1]
                        .parse::<u32>()
                        .expect("[ERROR] Failed to parse to u32 upper_bound_second");

                    if upper_bound_first - lower_bound_first
                        != upper_bound_second - lower_bound_second
                    {
                        return Err("[ERROR] Ranges of ports have different sizes".to_string());
                    }

                    for i in lower_bound_first..=upper_bound_first {
                        let port = PortForwarding::new(i.to_string(), i.to_string());
                        parsed_ports.push(port);
                    }
                } else if !first_part.contains('-') && !second_part.contains('-') {
                    let port = PortForwarding::new(first_part, second_part);
                    parsed_ports.push(port);
                } else {
                    return Err("[ERROR] You can set range only or single port only".to_string());
                }
            } else {
                return Err(
                    "[ERROR] Incorrect port assignment (if you're looking for assigning IPs, this feature isn't supported)".to_string()
                );
            }
        }

        Ok(parsed_ports)
    }

    /// Adds the iptables DNAT rules that forward host ports to `container_ip`.
    ///
    /// For every port pair this installs a `PREROUTING` DNAT rule, an
    /// `OUTPUT` rule for localhost traffic, and a `POSTROUTING` MASQUERADE
    /// rule for the container. Existing rules are left untouched.
    ///
    /// # Errors
    ///
    /// Fails if iptables cannot be invoked.
    pub async fn add_port_forwarding(
        &self,
        ports: Vec<PortForwarding>,
        container_ip: Ipv4Addr,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ipt = iptables::new(false)?;

        for port in ports {
            let rule = format!(
                "-p tcp --dport {} -j DNAT --to-destination {}:{}",
                port.host, container_ip, port.container
            );

            if !ipt.exists("nat", "PREROUTING", rule.as_str())? {
                ipt.append("nat", "PREROUTING", rule.as_str())?;
                println!(
                    "[IPTABLES] Added port route for ports {}:{}",
                    port.host, port.container
                );
            }

            let output_rule = format!(
                "-p tcp -d 127.0.0.1/32 --dport {} -j DNAT --to-destination {}:{}",
                port.host, container_ip, port.container
            );

            if !ipt.exists("nat", "OUTPUT", output_rule.as_str())? {
                ipt.append("nat", "OUTPUT", output_rule.as_str())?;
                println!(
                    "[IPTABLES] Added output rule for ports {}:{}",
                    port.host, port.container
                )
            }

            let post_rule = format!(
                "-p tcp -d {} --dport {} -j MASQUERADE",
                container_ip, port.container
            );

            if !ipt.exists("nat", "POSTROUTING", post_rule.as_str())? {
                ipt.append("nat", "POSTROUTING", post_rule.as_str())?;
                println!(
                    "[IPTABLES] Added postrouting rule for container IP '{}' and port '{}'",
                    container_ip, port.container
                )
            }
        }
        Ok(())
    }

    /// Removes the iptables DNAT rules set up by
    /// [`add_port_forwarding`](Self::add_port_forwarding) for `container_ip`.
    ///
    /// # Errors
    ///
    /// Fails if iptables cannot be invoked.
    pub async fn remove_port_forwarding(
        &self,
        ports: Vec<PortForwarding>,
        container_ip: Ipv4Addr,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let ipt = iptables::new(false)?;

        for port in ports {
            let rule = format!(
                "-p tcp --dport {} -j DNAT --to-destination {}:{}",
                port.host, container_ip, port.container
            );

            if ipt.exists("nat", "PREROUTING", rule.as_str())? {
                ipt.delete("nat", "PREROUTING", rule.as_str())?;
                println!(
                    "[IPTABLES] Deleted port route for ports {}:{}",
                    port.host, port.container
                );
            }

            let forward_rule = format!(
                "-p tcp -d {} --dport {} -m conntrack --ctstate NEW,ESTABLISHED,RELATED -j ACCEPT",
                container_ip, port.container
            );

            if ipt.exists("filter", "FORWARD", forward_rule.as_str())? {
                ipt.delete("filter", "FORWARD", forward_rule.as_str())?;
                println!(
                    "[IPTABLES] Deleted forward rule for container's ip {} and port {}",
                    container_ip, port.container
                )
            }

            let output_rule = format!(
                "-p tcp -o lo --dport {} -j DNAT --to-destination {}:{}",
                port.host, container_ip, port.container
            );

            if ipt.exists("nat", "OUTPUT", output_rule.as_str())? {
                ipt.delete("nat", "OUTPUT", output_rule.as_str())?;
                println!(
                    "[IPTABLES] Deleted output rule for ports {}:{}",
                    port.host, port.container
                )
            }
        }
        Ok(())
    }

    /// Attaches a running container to this network's bridge.
    ///
    /// Creates a veth pair (`veth_<short-id>_<index>` on the host,
    /// `vethc_<short-id>_<index>` in the container), slaves the host side to
    /// the bridge, moves the container side into the container's network
    /// namespace, then — inside that namespace — brings the interface up,
    /// assigns `ip`, adds a route via the gateway, and brings `lo` up. When
    /// `index` is `0` (the primary network) an additional default route is
    /// installed.
    ///
    /// Returns early when the container has no network namespace (e.g. it
    /// already exited).
    ///
    /// # Arguments
    ///
    /// * `container_id` - Container id, used for the veth names.
    /// * `container_pid` - Host PID of the container's root process.
    /// * `ip` - IP address to assign inside the container on this network.
    /// * `index` - Position of the network in the container's network list;
    ///   `0` marks the primary network.
    ///
    /// # Errors
    ///
    /// Fails if any netlink operation fails, the container's netns cannot be
    /// opened, or the in-namespace setup thread errors.
    pub async fn attach_container(
        &self,
        container_id: &str,
        container_pid: i32,
        ip: Ipv4Addr,
        index: usize,
    ) -> Result<(), Box<dyn std::error::Error>> {
        if fs::metadata(format!("/proc/{}/ns/net", container_pid)).is_err() {
            return Ok(());
        }

        let short_id = &container_id[..6.min(container_id.len())];
        let veth_host = format!("veth_{}_{}", short_id, index);
        let veth_cont = format!("vethc_{}_{}", short_id, index);

        println!(
            "[NETWORK] Creating new pair link for container {}: {} <-> {}",
            container_id, veth_host, veth_cont
        );

        self.handle
            .link()
            .add(LinkVeth::new(veth_host.as_str(), veth_cont.as_str()).build())
            .execute()
            .await?;
        println!(
            "[NETWORK] Created pair link: {} <-> {}",
            veth_host, veth_cont
        );

        let bridge_id = self.get_link_index(self.bridge_name.as_str()).await?;
        let veth_host_id = self.get_link_index(veth_host.as_str()).await?;
        let veth_cont_id = self.get_link_index(veth_cont.as_str()).await?;

        self.handle
            .link()
            .set(
                LinkMessageBuilder::<LinkUnspec>::default()
                    .index(veth_host_id)
                    .controller(bridge_id)
                    .up()
                    .build(),
            )
            .execute()
            .await?;
        println!("[NETWORK] Set up and master for veth {}", veth_host);

        let netns_path = format!("/proc/{}/ns/net", container_pid);
        let netns_fd = File::open(&netns_path)
            .map_err(|e| format!("[ERROR] Failed to open netns path '{}': {}", netns_path, e))?;

        self.handle
            .link()
            .set(
                LinkMessageBuilder::<LinkUnspec>::default()
                    .index(veth_cont_id)
                    .setns_by_fd(netns_fd.as_raw_fd())
                    .build(),
            )
            .execute()
            .await
            .map_err(|e| format!("[ERROR] setns: {}", e))?;
        println!("[NETWORK] Setns to container: {}", container_id);

        let gateway_ip = self.gateway_ip;
        let subnet_prefix = self.subnet_prefix;
        let is_primary = index == 0;

        tokio::task::spawn_blocking(
            move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                let thread_handle = std::thread::spawn(
                    move || -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
                        use nix::sched::{CloneFlags, setns};

                        setns(netns_fd, CloneFlags::CLONE_NEWNET)?;

                        let rt = tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()?;

                        rt.block_on(async {
                            let (conn, handle, _) = rtnetlink::new_connection().unwrap();
                            let conn_handle = tokio::spawn(conn);

                            let _setup_result: Result<
                                (),
                                Box<dyn std::error::Error + Send + Sync>,
                            > = async {
                                let mut links =
                                    handle.link().get().match_name(veth_cont.clone()).execute();
                                let container_veth = links
                                    .try_next()
                                    .await?
                                    .ok_or("[NETWORK] Veth not found in container")?;
                                let c_veth_id = container_veth.header.index;

                                handle
                                    .link()
                                    .set(
                                        LinkMessageBuilder::<LinkUnspec>::default()
                                            .index(c_veth_id)
                                            .up()
                                            .build(),
                                    )
                                    .execute()
                                    .await?;

                                handle
                                    .address()
                                    .add(c_veth_id, std::net::IpAddr::V4(ip), subnet_prefix)
                                    .execute()
                                    .await?;

                                handle
                                    .route()
                                    .add(
                                        RouteMessageBuilder::<Ipv4Addr>::default()
                                            .destination_prefix(Ipv4Addr::UNSPECIFIED, 0)
                                            .gateway(gateway_ip)
                                            .output_interface(c_veth_id)
                                            .build(),
                                    )
                                    .execute()
                                    .await?;

                                let mut lo_links =
                                    handle.link().get().match_name("lo".to_string()).execute();
                                if let Some(lo) = lo_links.try_next().await? {
                                    handle
                                        .link()
                                        .set(
                                            LinkMessageBuilder::<LinkUnspec>::default()
                                                .index(lo.header.index)
                                                .up()
                                                .build(),
                                        )
                                        .execute()
                                        .await?;
                                }

                                if is_primary {
                                    handle
                                        .route()
                                        .add(
                                            RouteMessageBuilder::<Ipv4Addr>::default()
                                                .gateway(gateway_ip)
                                                .build(),
                                        )
                                        .execute()
                                        .await?;
                                }

                                Ok(())
                            }
                            .await;

                            conn_handle.abort();

                            Ok(())
                        })
                    },
                );

                let _ = thread_handle
                    .join()
                    .map_err(|e| format!("[NETWORK] Failed to join thread: {:?}", e))?;

                Ok(())
            },
        );

        Ok(())
    }

    /// Looks up the interface index of `name` via rtnetlink.
    ///
    /// # Errors
    ///
    /// Returns an rtnetlink error if the interface does not exist.
    async fn get_link_index(&self, name: &str) -> Result<u32, rtnetlink::Error> {
        let mut links = self.handle.link().get().match_name(name).execute();

        if let Some(link) = links.try_next().await? {
            Ok(link.header.index)
        } else {
            Err(rtnetlink::Error::NamespaceError(format!(
                "[NETWORK ERROR] Interface not found: {}",
                name
            )))
        }
    }

    /// Tears down this network's host side: removes its iptables rules and
    /// deletes the bridge interface.
    ///
    /// The exported methods do not remove the persisted network directory;
    /// the caller (`network rm`) does that after this succeeds.
    ///
    /// # Errors
    ///
    /// Fails if iptables cannot be invoked or the bridge cannot be deleted.
    pub async fn delete_network(&self) -> Result<(), Box<dyn std::error::Error>> {
        let subnet = Ipv4Net::new(self.gateway_ip, self.subnet_prefix)?
            .trunc()
            .to_string();

        self.remove_iptables_rules(&self.bridge_name, &subnet)
            .await?;

        if let Ok(idx) = self.get_link_index(&self.bridge_name).await {
            self.handle.link().del(idx).execute().await?;
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    /// Creates an [`Ipam`] for `subnet` backed by `db_path` for a test.
    fn new_ipam(subnet: &str, db_path: PathBuf) -> Ipam {
        Ipam::new(subnet, db_path).unwrap()
    }

    #[tokio::test]
    /// A fresh IPAM derives the gateway and prefix from the CIDR.
    async fn new_derives_gateway_and_subnet_from_cidr() {
        let dir = tempdir().unwrap();
        let ipam = new_ipam("172.19.0.0/16", dir.path().join("ipam.json"));
        assert_eq!(ipam.gateway().await, Ipv4Addr::new(172, 19, 0, 1));
        assert_eq!(ipam.subnet().await, 16);
    }

    #[tokio::test]
    /// Invalid CIDR strings are rejected at construction.
    async fn new_rejects_invalid_cidr() {
        let dir = tempdir().unwrap();
        let result = Ipam::new("not-a-cidr", dir.path().join("ipam.json"));
        assert!(matches!(result, Err(IpamError::Io(_))));
    }

    #[tokio::test]
    /// Allocation starts after the gateway and increments per container.
    async fn allocate_starts_after_gateway_and_increments() {
        let dir = tempdir().unwrap();
        let ipam = new_ipam("172.19.0.0/16", dir.path().join("ipam.json"));
        assert_eq!(
            ipam.allocate(&"c1".to_string()).await.unwrap(),
            Ipv4Addr::new(172, 19, 0, 2)
        );
        assert_eq!(
            ipam.allocate(&"c2".to_string()).await.unwrap(),
            Ipv4Addr::new(172, 19, 0, 3)
        );
    }

    #[tokio::test]
    /// Re-allocating for the same container returns its existing lease.
    async fn allocate_is_idempotent_for_same_container() {
        let dir = tempdir().unwrap();
        let ipam = new_ipam("172.19.0.0/16", dir.path().join("ipam.json"));
        let first = ipam.allocate(&"c1".to_string()).await.unwrap();
        let second = ipam.allocate(&"c1".to_string()).await.unwrap();
        assert_eq!(first, second);
        assert_eq!(first, Ipv4Addr::new(172, 19, 0, 2));
    }

    #[tokio::test]
    /// A tiny subnet runs out of allocatable addresses.
    async fn allocate_exhausts_small_subnet() {
        let dir = tempdir().unwrap();
        let ipam = new_ipam("172.19.0.0/30", dir.path().join("ipam.json"));
        assert_eq!(
            ipam.allocate(&"c1".to_string()).await.unwrap(),
            Ipv4Addr::new(172, 19, 0, 2)
        );
        let err = ipam.allocate(&"c2".to_string()).await.unwrap_err();
        assert!(matches!(err, IpamError::SubnetExhausted));
    }

    #[tokio::test]
    /// Releasing an IP makes it available for the next allocation.
    async fn release_returns_ip_and_frees_it_for_reuse() {
        let dir = tempdir().unwrap();
        let ipam = new_ipam("172.19.0.0/16", dir.path().join("ipam.json"));
        let ip = ipam.allocate(&"c1".to_string()).await.unwrap();
        assert_eq!(ipam.release(&"c1".to_string()).await.unwrap(), ip);

        let next = ipam.allocate(&"c2".to_string()).await.unwrap();
        assert_eq!(next, ip);
    }

    #[tokio::test]
    /// Releasing a lease for an unknown container errors.
    async fn release_unknown_container_errors() {
        let dir = tempdir().unwrap();
        let ipam = new_ipam("172.19.0.0/16", dir.path().join("ipam.json"));
        let err = ipam.release(&"ghost".to_string()).await.unwrap_err();
        assert!(matches!(err, IpamError::ContainerNotFound(_)));
    }

    #[tokio::test]
    /// IPAM state survives a reload from the database.
    async fn state_persists_and_restores_on_reload() {
        let dir = tempdir().unwrap();
        let db = dir.path().join("ipam.json");
        {
            let ipam = new_ipam("172.19.0.0/16", db.clone());
            ipam.allocate(&"c1".to_string()).await.unwrap();
        }

        let ipam = new_ipam("172.19.0.0/16", db);
        assert_eq!(ipam.gateway().await, Ipv4Addr::new(172, 19, 0, 1));
        assert_eq!(ipam.subnet().await, 16);
        assert_eq!(
            ipam.allocate(&"c1".to_string()).await.unwrap(),
            Ipv4Addr::new(172, 19, 0, 2)
        );
        assert_eq!(
            ipam.allocate(&"c2".to_string()).await.unwrap(),
            Ipv4Addr::new(172, 19, 0, 3)
        );
    }
}
