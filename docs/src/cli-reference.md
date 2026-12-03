# CLI Reference

All commands must be run as **root** (or via `sudo`); the binary refuses to
start otherwise. Run `sudo crabtainer --help` for usage summaries at any time.

Global syntax:

```text
crabtainer <command> [options]
```

---

## `run` — Create and start a container

```text
crabtainer run [OPTIONS] <LAYOUT> [-c <COMMAND>] [ARGS]...
```

Runs a container from a previously built layout.

| Option | Description |
| --- | --- |
| `<LAYOUT>` | Layout tag to run (positional). |
| `-d, --detach` | Run in the background and print the container ID. Output is redirected to `containers/<id>/container.log`. |
| `--rm` | Remove the container directory after it exits. |
| `-n, --name <NAME>` | Assign a human-friendly name (must be unique). |
| `-C, --cpu-limit <CORES>` | Maximum CPU limit in cores, e.g. `1.5`. |
| `-M, --memory-limit <BYTES>` | Maximum memory limit. The value is written to the cgroup's `memory.max` as a raw byte count, e.g. `-M 536870912` for 512 MiB. |
| `-p, --port <HOST_CONTAINER>` | Forward a port (repeatable), e.g. `-p 8000:80`. See [Networking](networking.md). |
| `-e, --env <KEY=VALUE>` | Set an environment variable (repeatable). |
| `-v, --volume <SRC:DST>` | Mount a named volume or host path (repeatable). See [Storage and Volumes](storage-and-volumes.md). |
| `--network <NAME>` | Attach the container to a network (repeatable; defaults to `default`). The first network is primary. See [Networking](networking.md). |
| `-r, --restart <POLICY>` | Restart policy: `never` (default), `on-failure`, `unless-stopped`, `always`. See [Managing Containers](lifecycle.md). |
| `-c, --command <CMD>` | Override the container's command. Trailing arguments are passed to it. |

Examples:

```bash
# Foreground run with the layout's default command
sudo crabtainer run myapp-v1

# Detached, named, with limits, port forwarding, env and a volume
sudo crabtainer run -d --name production-app \
  -C 2.0 -M 536870912 -p 8080:80 \
  -e MODE=release -v data:/app/data \
  myapp-v1

# Attach to a custom network (the first one is primary)
sudo crabtainer run --network backend myapp-v1

# Run a custom command
sudo crabtainer run --name debug myapp-v1 -c /bin/sh echo hello
```

---

## `build` — Build a layout from a Crabtainerfile

```text
crabtainer build [-f <FILE>] -t <TAG>
```

Builds a layout (rootfs + OCI config) from a `Crabtainerfile`.

| Option | Description |
| --- | --- |
| `-f, --file <FILE>` | Path to the Crabtainerfile. Defaults to `./Crabtainerfile`. |
| `-t, --tag <TAG>` | Tag assigned to the built layout. |

If a layout with that tag already exists, Crabtainer prints a warning and
builds into the existing directory (it does not remove the old contents
first). Remove the layout beforehand for a clean rebuild.

```bash
sudo crabtainer build -f Crabtainerfile -t myapp-v1
```

---

## `ps` — List containers

```text
crabtainer ps
```

Refreshes container states (detects crashed/rebooted containers) and prints a
table of `ID`, `NAME`, `LAYOUT`, and `STATUS`.

---

## `start` — Start a stopped container

```text
crabtainer start <NAME>
```

Starts a stopped container again with its original options (layout, args,
limits, ports, volumes, networks). Detached containers are re-spawned
detached.

---

## `restart` — Restart an active container

```text
crabtainer restart <NAME>
```

Stops and then starts an **active** container, reusing its stored options.
Containers that are not active are rejected; use `start` for those.

---

## `stop` — Stop an active container

```text
crabtainer stop <NAME>
```

Sends `SIGTERM` to the container's root process. The container's init
(`crabtainer_init`) forwards the signal to the containerized command.
Nothing happens if the container is not `Active`.

---

## `rm` — Remove containers

```text
crabtainer rm <NAME|".">
```

Removes the runtime directory of a stopped/exited container. Active
containers must be stopped first.

The special value `.` removes **all** stopped and exited containers after a
`y/n` confirmation.

---

## `exec` — Execute a command inside a container

```text
crabtainer exec [-i] [-t] <NAME> <CMD> [ARGS]...
```

Joins the container's network, PID, and mount namespaces and runs a command
inside it.

| Option | Description |
| --- | --- |
| `-i, --interactive` | Forward host stdin to the process. |
| `-t, --tty` | Allocate a PTY and run a full terminal session. |

```bash
sudo crabtainer exec -it myapp /bin/sh
sudo crabtainer exec myapp env
```

---

## `inspect` — Show container details

```text
crabtainer inspect <NAME>
```

Prints the container's persisted `config.json` (runtime state).

---

## `logs` — Show container logs

```text
crabtainer logs <NAME>
```

Opens the container's `container.log` in `less`. Only detached containers
(`run -d`) produce a log file.

---

## `image` — Manage images

```text
crabtainer image <ACTION>
```

| Action | Description |
| --- | --- |
| `image ls` | List downloaded images with their sizes. |
| `image pull <IMAGE> <ALIAS> [-o]` | Download an image from a registry (e.g. Docker Hub) under `<ALIAS>`. `-o, --overriding` replaces an existing image with the same alias. |
| `image rm <NAME\|".">` | Remove an image; `.` removes all images after confirmation. |
| `image inspect <NAME>` | Print the image config in JSON. |

```bash
sudo crabtainer image pull ubuntu:24.04 ubuntu
sudo crabtainer image ls
```

---

## `layout` — Manage layouts

```text
crabtainer layout <ACTION>
```

| Action | Description |
| --- | --- |
| `layout ls` | List built layouts with their sizes. |
| `layout rm <TAG\|".">` | Remove a layout. Refuses when a container still uses it; `.` removes all unused layouts after confirmation. |
| `layout inspect <TAG>` | Print the layout's OCI spec (`config.json`) in JSON. |
| `layout publish <TAG> <NAME>` | Convert layout `<TAG>` into an image stored under the alias `<NAME>`. |

---

## `volume` — Manage volumes

```text
crabtainer volume <ACTION>
```

| Action | Description |
| --- | --- |
| `volume create <NAME>` | Create a new named volume. |
| `volume ls` | List volumes and their sizes. |
| `volume rm <NAME>` | Delete a volume directory. |
| `volume prune` | **Not implemented** — currently a no-op stub. |
| `volume inspect <NAME>` | Print the volume's spec in JSON. |

---

## `network` — Manage networks

```text
crabtainer network <ACTION>
```

| Action | Description |
| --- | --- |
| `network create <NAME> [--subnet <CIDR>]` | Create a named bridge network. Without `--subnet`, the first free `/16` in `172.20.0.0/16`–`172.31.0.0/16` is used and the bridge is the next free `crabtainer<N>`. |
| `network ls` | List networks with their bridge and subnet (always includes `default`). |
| `network rm <NAME>` | Delete a network. The `default` network cannot be removed, and a network in use by an `Active` container is refused. |

See [Networking](networking.md) for details.

---

## `system` — System-level configuration

```text
crabtainer system <ACTION>
```

| Action | Description |
| --- | --- |
| `system init` | Write the system configuration: enables `net.ipv4.conf.all.route_localnet` via `/etc/sysctl.d/99-crabtainer.conf` and, on systemd hosts, installs the `crabtainer-autostart.service` unit. |
| `system autostart` | Start all detached containers whose restart policy says they should be running (runs automatically on boot via the systemd unit). |
| `system prune` | **Not implemented** — currently a no-op stub. |
