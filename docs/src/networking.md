# Networking

Crabtainer supports multiple **named bridge networks**. A container can join
one or more of them and receives one IP address per network from that
network's own IPAM (IP address management) store.

## Networks

Every network is a `(name, bridge, subnet)` triple:

| Name | Bridge | Subnet | Notes |
| --- | --- | --- | --- |
| `default` | `crabtainer0` | `172.19.0.0/16` | Built in; always available. |
| custom | `crabtainer<N>` | auto-selected | Created with `network create`. |

* The **default network** is implicit: it does not need to be created and is
  always listed by `network ls`. Its name, bridge, and subnet are constants
  in the binary.
* **Custom networks** are persisted in `<base>/networks/<name>/network.json`.
  When `--subnet` is omitted, Crabtainer picks the first free `/16` from
  `172.20.0.0/16` through `172.31.0.0/16`; the bridge is the first unused
  `crabtainer<N>` (starting at `crabtainer1`).
* Subnets may not overlap an existing network (including `default`).
* Each network keeps its leases in `<base>/networks/<name>/ipam.json`, so
  addresses are not double-assigned and are reused after release.
* Creating a network immediately creates its host bridge and iptables rules.

Manage networks with:

```bash
# Create a network; subnet is optional
sudo crabtainer network create backend
sudo crabtainer network create frontend --subnet 10.42.0.0/16

# List name, bridge, and subnet
sudo crabtainer network ls

# Delete a network (the default network cannot be removed)
sudo crabtainer network rm backend
```

`network rm` refuses to delete a network that is still used by an `Active`
container. Stop and remove those containers first.

## Attaching containers

Pass `--network` once per network, in priority order:

```bash
# Default network only (implicit)
sudo crabtainer run myapp-v1

# One custom network
sudo crabtainer run --network backend myapp-v1

# Several networks — the first one is the primary
sudo crabtainer run --network frontend --network backend myapp-v1
```

* The first network is the **primary**: its IP is stored as the container's
  `ip_address`, it carries the default route, and host port forwarding
  (`-p`) targets it.
* Every additional network adds another veth pair and address, so a
  container can be reachable from several isolated networks at once.
* The full mapping is persisted as `network_ips` in the container's
  `config.json` (network name → address).

## Topology

```text
        ┌───────────────────────────── host ─────────────────────────────┐
        │                                                                │
        │  frontend: crabtainer1 10.42.0.1/16  backend: crabtainer2 ...  │
        │        │                │                  │                   │
        │   veth_<id>_0      veth_<id>_0        veth_<id>_1              │
        │        │                │                  │                   │
        │   container A       container B       container B (2nd NIC)    │
        │   10.42.0.2         10.42.0.3         172.20.0.2               │
        │                                                                │
        └────────────────────────────────────────────────────────────────┘
```

* **veth pairs:** for each attached network a container gets a pair — one
  end (`veth_<short-id>_<index>`) plugged into that network's bridge, the
  other (`vethc_<short-id>_<index>`) moved into the container's network
  namespace and brought up with the leased address.
* **Bridge:** created automatically the first time a container uses the
  network (and directly by `network create`).
* **Gateway:** the first host address of the subnet (`172.19.0.1` for the
  default network).

## Name resolution

Crabtainer gives containers a generated `/etc/hosts`, so they can reach each
other **by name** without an external DNS server:

* The file is rendered at `containers/<id>/hosts` and bind-mounted over the
  container's `/etc/hosts`.
* It starts with the loopback entries and the container's own name.
* Every other **Active** container that shares at least one network is added
  with its address on that shared network.
* A container's name is its `--name`, or its generated 12-hex-character id if
  no name was given.
* The file is regenerated when a container starts or exits and by the refresh
  pass (for example after a host reboot), so stale entries do not linger.

Containers with no shared network are intentionally not listed. Traffic
between different Crabtainer networks is blocked (see below), so cross-network
names would not resolve anyway.

For everything outside the Crabtainer networks, `/etc/resolv.conf` is written
with public resolvers (`1.1.1.1` and `8.8.8.8`) at container start.

## Outbound traffic and isolation

Each network installs its own iptables rules when its bridge is created:

* A `POSTROUTING` `MASQUERADE` rule for the network's subnet, giving
  containers outbound connectivity.
* `ACCEPT` rules in the `CRABTAINER` filter chain for forwarding from the
  subnet and for established/related return traffic.
* An intra-bridge `ACCEPT` rule, so containers on the same network can talk
  to each other.
* A `DROP` rule for traffic between any two `crabtainer*` bridges: containers
  on **different** Crabtainer networks are isolated from each other. Attach
  them to a shared network to allow communication.

IPv4 forwarding must be enabled on the host (`sysctl net.ipv4.ip_forward`).
The isolation rules rely on bridge netfilter (`br_netfilter` /
`net.bridge.bridge-nf-call-iptables`) being active on the host.

## Port forwarding

Expose container ports on the host with `-p`:

```bash
# Single port: host 8000 → container 80
sudo crabtainer run -p 8000:80 myapp-v1

# Port ranges (equal sizes only)
sudo crabtainer run -p 10000-10100:10000-10100 myapp-v1

# Multiple forwards
sudo crabtainer run -p 8080:80 -p 8443:443 myapp-v1
```

Rules are installed with iptables `DNAT` (in `PREROUTING` and `OUTPUT`) and a
matching `POSTROUTING` `MASQUERADE`. They target the container's **primary**
network address and are removed when the container exits; the same mappings
are restored whenever the container starts again.

> [!NOTE]
> Port ranges must have **equal sizes** on both sides; mixing single ports and
> ranges in one `-p` value is rejected.

## Limits of the current implementation

* The default network's bridge, subnet, and gateway are hardcoded, so
  `172.19.0.0/16` must not collide with your LAN, Docker/podman, or VPN
  networks. Use a custom network if it does.
* Custom networks can only be IPv4 and use `/16`-sized auto-selected subnets;
  an explicit `--subnet` may use another prefix length.
* `network rm` cannot delete `default`, and no network can be deleted while an
  `Active` container uses it.
* Bridge names are generated (`crabtainer0`, `crabtainer1`, …); there is no
  option to choose a bridge name.

## Troubleshooting

* **Containers can't reach the host/loopback services:** make sure
  `net.ipv4.conf.all.route_localnet` is enabled — run
  `sudo crabtainer system init` (it writes
  `/etc/sysctl.d/99-crabtainer.conf` with
  `net.ipv4.conf.all.route_localnet = 1`).
* **No outbound connectivity:** verify IPv4 forwarding
  (`sysctl net.ipv4.ip_forward`) is enabled and the network's `MASQUERADE`
  rule exists (`iptables -t nat -L POSTROUTING`).
* **Containers on different networks can't reach each other:** that is
  intentional. Attach them to a common network with an extra `--network` flag.
* **Name resolution fails:** confirm both containers are `Active` and share a
  network (`crabtainer inspect <name>` shows `networks` and `network_ips`),
  then inspect `/etc/hosts` inside the container with
  `crabtainer exec <name> cat /etc/hosts`.
* **IP conflicts:** stop all containers, delete the affected network's
  `<base>/networks/<name>/ipam.json` (and `ipam.lock`), and let the pool
  re-seed on the next start. For the default network the path is
  `<base>/networks/default/ipam.json`.
