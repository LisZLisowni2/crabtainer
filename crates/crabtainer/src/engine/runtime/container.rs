//! Container lifecycle: spawn, run, and teardown.
//!
//! This module is the heart of the runtime. It sets up the overlay rootfs,
//! mounts pseudo-filesystems, volumes, and a generated `/etc/hosts`, creates
//! the kernel namespaces (UTS, PID, mount, network), applies cgroup limits,
//! attaches one veth per requested network (allocating an IP from each
//! network's IPAM), pivots the root, and finally execs the container command
//! through `/dev/.crabtainer_init`. Both foreground ([`run_container`]) and
//! detached ([`spawn_detach_container`]) execution live here.

use crate::engine::runtime::cgroups::{attach_process_to_cgroup, setup_cgroups};
use crate::engine::runtime::hosts;
use crate::engine::runtime::network::{Network, NetworkManager};
use crate::engine::runtime::options::{ContainerOptions, ContainerStatus};
use crate::engine::runtime::refresh::save_boot_id;
use crate::engine::runtime::volume::VolumeConfig;
use crate::engine::support::paths::CrabtainerPaths;
use nix::fcntl::OFlag;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, clone};
use nix::sys::signal::Signal;
use nix::sys::stat::Mode;
use nix::unistd::{
    ForkResult, chdir, dup2_stderr, dup2_stdin, dup2_stdout, execve, fork, sethostname, setsid,
};
use oci_spec::runtime::Spec;
use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};

/// Picks the command to run: explicit CLI arguments win, otherwise the
/// layout's default arguments are used.
fn resolve_args(args: &[String], layout_args: &[String]) -> Vec<String> {
    if args.is_empty() {
        layout_args.to_vec()
    } else {
        args.to_vec()
    }
}

/// Resolves the CPU quota to enforce: the CLI limit (in cores) wins and is
/// converted to a quota in µs against a 100 ms period; otherwise the layout's
/// quota is used, defaulting to one full period (100000).
fn resolve_cpu_limit(cpu_limit: &Option<f64>, layout_cpu_limit: Option<i64>) -> i64 {
    if let Some(cpu) = cpu_limit {
        (*cpu as i64) * 100000i64
    } else {
        layout_cpu_limit.unwrap_or(100000)
    }
}

/// Recursively copies the directory tree `src` into `dst`.
///
/// Creates `dst` first, then copies every regular file and subdirectory below
/// it, mirroring the structure. Symlinks and other entry types are skipped.
fn copy_dir_all(src: impl AsRef<Path>, dst: impl AsRef<Path>) -> std::io::Result<()> {
    fs::create_dir_all(&dst)?;

    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;

        if ty.is_dir() {
            copy_dir_all(entry.path(), dst.as_ref().join(entry.file_name()))?;
        } else if ty.is_file() {
            fs::copy(entry.path(), dst.as_ref().join(entry.file_name()))?;
        }
    }

    Ok(())
}

/// Resolves the memory limit to enforce: the CLI limit (in bytes) wins,
/// otherwise the layout's limit is used, defaulting to 1 GiB.
fn resolve_memory_limit(memory_limit: &Option<f64>, layout_memory_limit: Option<i64>) -> i64 {
    if let Some(memory) = memory_limit {
        *memory as i64
    } else {
        layout_memory_limit.unwrap_or(1024 * 1024 * 1024) // 1GB default
    }
}

/// Spawns a container in the background (detached mode, `-d`).
///
/// The container is double-forked: an intermediate child is placed in a new
/// session (`setsid`), its stdio is redirected from the host's
/// `container.log` file, and a grandchild executes the container. The
/// intermediate child — mirrored as a fork inside a blocking thread — waits
/// for the container, then tears it down: removes port-forwarding rules,
/// deletes the cgroup, unmounts the overlay, and (with `--rm`) deletes the
/// container directory.
///
/// A runtime `config.json` is written with the container marked `Active`.
/// Every requested network's bridge is ensured and an IP is leased from that
/// network's IPAM before the process is spawned; a per-container `/etc/hosts`
/// is generated as well.
///
/// # Arguments
///
/// * `opts` - Full user-supplied container options.
/// * `container_id` - Generated container id (also its directory name).
///
/// # Errors
///
/// Fails if the layout is missing, networking/IPAM setup fails, or any mount
/// or spawn step errors.
pub async fn spawn_detach_container(
    opts: ContainerOptions,
    container_id: String,
) -> Result<(), String> {
    println!("[HOST] Spawning container {}...", container_id);
    let layout_dir = CrabtainerPaths::layout_store_dir().join(&opts.layout_name);
    if !layout_dir.exists() {
        return Err(format!(
            "Layout '{}' doesn't exist! Build it first using 'crabtainer build'.",
            opts.layout_name
        ));
    }

    let nets = Network::resolve_all(&opts.networks)?;

    let mut managers: Vec<NetworkManager> = Vec::new();
    for n in &nets {
        let m = NetworkManager::new(n).await.map_err(|e| e.to_string())?;
        m.ensure_network().await.map_err(|e| e.to_string())?;
        managers.push(m);
    }

    let ips = Network::allocate_ips(&nets, &container_id).await?;
    let assigned_ip = ips[0];

    let runtime_path = CrabtainerPaths::runtime_dir().join(&container_id);
    fs::create_dir_all(&runtime_path).map_err(|e| e.to_string())?;
    let hosts_name = opts
        .container_name
        .clone()
        .unwrap_or_else(|| container_id.to_string());
    hosts::write_hosts(&runtime_path, &hosts_name, assigned_ip, &opts.networks)
        .map_err(|e| e.to_string())?;

    tokio::task::spawn_blocking(move || {
        match unsafe { fork() }.expect("[HOST] Failed to fork") {
            ForkResult::Parent { child } => {
                let pid_file = runtime_path.join("pid");
                fs::write(pid_file, child.as_raw().to_string().as_bytes()).unwrap();
                println!("[HOST] PID file written to file. {}", child);
                return Ok::<(), String>(());
            }
            ForkResult::Child => {
                setsid().expect("[HOST] Failed to setsid");

                let mut stdout = std::io::stdout();
                let stderr = std::io::stderr();
                let stdin = std::io::stdin();

                let saved_stdout = nix::unistd::dup(&stdout).unwrap();
                let saved_stderr = nix::unistd::dup(&stderr).unwrap();
                let saved_stdin = nix::unistd::dup(&stdin).unwrap();

                let log_fd = nix::fcntl::open(
                    runtime_path.join("container.log").as_path(),
                    OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_APPEND,
                    Mode::from_bits_truncate(644),
                )
                .expect("[HOST] Failed to open container.log");

                let dev_null = nix::fcntl::open(
                    PathBuf::from("/dev/null").as_path(),
                    OFlag::O_RDONLY,
                    Mode::empty(),
                )
                .expect("[HOST] Failed to open /dev/null");

                dup2_stdin(&dev_null).expect("[HOST] Failed to dup2 stdin");
                dup2_stdout(&log_fd).expect("[HOST] Failed to dup2 stdout");
                dup2_stderr(&log_fd).expect("[HOST] Failed to dup2 stderr");

                const STACK_SIZE: usize = 5 * 1024 * 1024; // 5 MB
                let layout_rootfs = layout_dir.join("rootfs");

                let layout_opts: oci_spec::runtime::Spec =
                    Spec::load(layout_dir.join("config.json")).unwrap();

                let default_args = layout_opts
                    .process()
                    .as_ref()
                    .and_then(|p| p.args().as_ref());

                let default_cpu = layout_opts
                    .linux()
                    .as_ref()
                    .and_then(|l| l.resources().as_ref())
                    .and_then(|r| r.cpu().as_ref())
                    .and_then(|c| c.quota());

                let default_memory = layout_opts
                    .linux()
                    .as_ref()
                    .and_then(|l| l.resources().as_ref())
                    .and_then(|r| r.memory().as_ref())
                    .and_then(|m| m.limit());

                let cwd = layout_opts
                    .process()
                    .as_ref()
                    .and_then(|p| p.cwd().to_str())
                    .unwrap_or("/");

                let envs_from_config = layout_opts
                    .process()
                    .as_ref()
                    .and_then(|p| p.env().to_owned())
                    .unwrap_or(vec![]);

                let args = resolve_args(&opts.args, default_args.unwrap());

                let cpu_limit = resolve_cpu_limit(&opts.cpu_limit, default_cpu);

                let memory_limit = resolve_memory_limit(&opts.memory_limit, default_memory);

                let mut envs = envs_from_config.clone();
                envs.extend(opts.envs);

                stdout
                    .write_all(
                        format!(
                            "[IPAM] Assigned IP for container {}: {}\n",
                            container_id, assigned_ip
                        )
                        .as_bytes(),
                    )
                    .unwrap();

                let container_workdir = CrabtainerPaths::runtime_dir().join(&container_id);

                let upper_dir = container_workdir.join("upper");
                let work_dir = container_workdir.join("work");
                let merged_rootfs = container_workdir.join("rootfs");

                fs::create_dir_all(&upper_dir)
                    .map_err(|e| format!("Upperdir failed to create: {}", e))?;
                fs::create_dir_all(&work_dir)
                    .map_err(|e| format!("Workdir failed to create: {}", e))?;
                fs::create_dir_all(&merged_rootfs)
                    .map_err(|e| format!("Rootfs failed to create: {}", e))?;

                let overlay_opts = format!(
                    "lowerdir={},upperdir={},workdir={}",
                    layout_rootfs.to_str().unwrap(),
                    upper_dir.to_str().unwrap(),
                    work_dir.to_str().unwrap()
                );

                mount(
                    Some("overlay"),
                    &merged_rootfs,
                    Some("overlay"),
                    MsFlags::empty(),
                    Some(overlay_opts.as_str()),
                )
                .expect("[ERROR] Failed to mount overlayfs");

                mount(
                    Some("proc"),
                    &merged_rootfs.join("proc"),
                    Some("proc"),
                    MsFlags::empty(),
                    None::<&str>,
                )
                .expect("Failed to mount /proc to container");

                mount(
                    Some("sysfs"),
                    &merged_rootfs.join("sys"),
                    Some("sysfs"),
                    MsFlags::empty(),
                    None::<&str>,
                )
                .expect("Failed to mount /sys to container");

                mount(
                    Some("/dev"),
                    &merged_rootfs.join("dev"),
                    None::<&str>,
                    MsFlags::MS_BIND,
                    None::<&str>,
                )
                .expect("Failed to mount /dev to container");

                // Volumes & bind mounts
                let container_init_path = merged_rootfs.join("dev/.crabtainer_init");
                let container_init_localization = std::env::current_exe()
                    .unwrap()
                    .parent()
                    .unwrap()
                    .join("crabtainer_init");
                fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .open(&container_init_path)
                    .expect("[ERROR] Failed to open dev/.crabtainer_init");

                mount(
                    Some(container_init_localization.to_str().unwrap()),
                    &container_init_path,
                    None::<&str>,
                    MsFlags::MS_BIND | MsFlags::MS_RDONLY,
                    None::<&str>,
                )
                .expect("[ERROR] Failed to mount init program");

                hosts::bind_hosts(&merged_rootfs, &container_workdir.join("hosts"))
                    .expect("[ERROR] Failed to mount hosts file");

                for vol in opts.volumes.iter() {
                    let splited: Vec<&str> = vol.split(':').collect();

                    let is_bind_mount = splited[0].contains("/") || splited[0].contains("~");

                    let striped = splited[1]
                        .strip_prefix("/")
                        .expect("Failed to strip volume location");
                    let container_path = merged_rootfs.join(striped);
                    // let first_part_pathbuf = PathBuf::from(splited[0]);
                    let volume_path = if is_bind_mount {
                        PathBuf::from(splited[0])
                            .canonicalize()
                            .expect("Failed to canonicalize bind mount dir")
                    } else {
                        CrabtainerPaths::volumes_dir().join(splited[0])
                    };

                    if !is_bind_mount && fs::metadata(&volume_path).is_err() {
                        fs::create_dir_all(volume_path.join("_data"))
                            .expect("Failed to create volume site dir");

                        let vol_config = VolumeConfig {
                            name: splited[0].to_string(),
                            creation_date: chrono::Utc::now(),
                        };

                        fs::write(
                            volume_path.join("config.json"),
                            serde_json::to_string_pretty(&vol_config)
                                .unwrap()
                                .as_bytes(),
                        )
                        .expect("Failed to write volume config file");

                        if fs::metadata(&container_path).is_ok() {
                            copy_dir_all(&container_path, volume_path.join("_data"))
                                .expect("Failed to copy container dir to volume");
                        }
                    }

                    if fs::metadata(&container_path).is_err() {
                        fs::create_dir_all(&container_path)
                            .expect("Failed to create container site dir");
                    }

                    mount(
                        Some(
                            volume_path
                                .join("_data")
                                .to_str()
                                .expect("Failed to convert PathBuf to &str"),
                        ),
                        &container_path,
                        None::<&str>,
                        MsFlags::MS_BIND,
                        None::<&str>,
                    )
                    .expect("Failed to mount volume");
                }

                stdout
                    .write_all(format!("[HOST] Starting container {}\n", container_id).as_bytes())
                    .unwrap();

                let final_opts = crate::engine::runtime::options::ContainerReady {
                    layout_name: opts.layout_name.clone(),
                    args: args.clone(),
                    quota: Some(cpu_limit),
                    memory_limit: Some(memory_limit),
                    restart_policy: opts.restart_policy.clone(),
                    workdir: cwd.to_string(),
                    envs: envs.clone(),
                };

                let cgroup_dir = setup_cgroups(&container_id, &final_opts)?;

                let proc_dir = merged_rootfs.join("proc");
                fs::create_dir_all(&proc_dir).ok();

                let mut stack: Vec<u8> = vec![0u8; STACK_SIZE];

                let flags = CloneFlags::CLONE_NEWUTS
                    | CloneFlags::CLONE_NEWPID
                    | CloneFlags::CLONE_NEWNS
                    | CloneFlags::CLONE_NEWNET;

                let (read_fd, write_fd) =
                    nix::unistd::pipe().expect("[HOST] Failed to create pipe");

                let child_pid = unsafe {
                    clone(
                        Box::new(|| {
                            detach_child_process(
                                &merged_rootfs,
                                &container_id,
                                &final_opts,
                                read_fd.as_raw_fd(),
                            )
                        }),
                        &mut stack[..],
                        flags,
                        Some(Signal::SIGCHLD as i32),
                    )
                    .expect("[ERROR] Failed to spawn child.")
                };

                if let Err(e) = attach_process_to_cgroup(&cgroup_dir, child_pid) {
                    eprintln!("[WARN] Failed to attach process to cgroup: {}", e);
                };

                let container_name = if let Some(name) = &opts.container_name {
                    name.clone()
                } else {
                    container_id.clone().to_string()
                };
                let cwd = layout_opts
                    .process()
                    .as_ref()
                    .and_then(|p| p.cwd().to_str())
                    .expect("[ERROR] Failed to get work dir");

                let mut runtime_config = crate::engine::runtime::options::RuntimeConfig {
                    container_name,
                    status: ContainerStatus::Active,
                    layout_name: opts.layout_name.clone(),
                    ip_address: assigned_ip,
                    workdir: PathBuf::from(cwd),
                    pid: child_pid.as_raw(),
                    boot_id: save_boot_id(),
                    restart_policy: opts.restart_policy.clone(),
                    is_detached: true,
                    cpu_limit,
                    memory_limit,
                    args: args.clone(),
                    rm: opts.rm,
                    ports: opts.ports.clone(),
                    envs: envs.clone(),
                    volumes: opts.volumes.clone(),
                    networks: opts.networks.clone(),
                    network_ips: nets
                        .iter()
                        .map(|n| n.name.clone())
                        .zip(ips.iter().copied())
                        .collect(),
                };

                fs::write(
                    container_workdir.join("config.json"),
                    serde_json::to_string_pretty(&runtime_config)
                        .unwrap()
                        .into_bytes(),
                )
                .unwrap();

                hosts::refresh_all_hosts();

                let _ = nix::unistd::write(write_fd, b"1");

                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("[ERROR] Failed to create tokio runtime");

                rt.block_on(async {
                    let ports = managers[0]
                        .handle_ports(opts.ports.clone())
                        .await
                        .expect("Failed to handle ports");
                    managers[0]
                        .add_port_forwarding(ports, assigned_ip)
                        .await
                        .expect("Failed to enable portforwarding");

                    let (conn, handle, _) = rtnetlink::new_connection().unwrap();
                    let conn_handle = tokio::spawn(conn);

                    for (i, (m, ip)) in managers.iter().zip(&ips).enumerate() {
                        let handle_clone = handle.clone();

                        let setup_res = m
                            .attach_container_with_custom_handle(
                                container_id.as_str(),
                                child_pid.as_raw(),
                                *ip,
                                handle_clone,
                                i,
                            )
                            .await;

                        if let Err(e) = setup_res {
                            eprintln!("[WARN] Failed to attach container: {}", e);
                        }
                    }

                    conn_handle.abort();
                });

                let container_workdir_clone = container_workdir.clone();

                let exit_code = rt.block_on(async move {
                    let wait_result = tokio::task::spawn_blocking(move || {
                        nix::sys::wait::waitpid(child_pid, None)
                    })
                    .await
                    .unwrap();

                    let exit_status: Result<i32, String> = match wait_result {
                        Ok(nix::sys::wait::WaitStatus::Exited(_, status)) => {
                            println!("[INFO] Container exited with code {}", status);
                            Ok(status)
                        }
                        Ok(nix::sys::wait::WaitStatus::Signaled(_, sig, _)) => {
                            Err(format!("Container process exited with signal {:?}", sig))
                        }
                        Ok(status) => {
                            println!("[INFO] Container proceed changed state: {:?}", status);
                            Ok(0)
                        }
                        Err(e) => Err(format!("[ERROR] Error waiting for child process: {:?}", e)),
                    };

                    let ports = managers[0]
                        .handle_ports(opts.ports)
                        .await
                        .expect("Failed to handle ports");
                    managers[0]
                        .remove_port_forwarding(ports, assigned_ip)
                        .await
                        .expect("Failed to enable portforwarding");

                    tokio::task::spawn_blocking(move || {
                        if let Err(e) = fs::remove_dir(&cgroup_dir) {
                            eprintln!("[WARN] Error during cgroup deletion: {}", e);
                        }

                        println!("[HOST] Umount overlayfs");
                        if let Err(e) = umount2(&merged_rootfs, MntFlags::empty()) {
                            eprintln!(
                                "[WARN] Standard umount failed ({}), trying MNT_DETACH...",
                                e
                            );
                            if let Err(e_detach) = umount2(&merged_rootfs, MntFlags::MNT_DETACH) {
                                eprintln!("[ERROR] Failed to detach overlayfs: {}", e_detach);
                            }
                        }

                        if opts.rm {
                            std::thread::sleep(std::time::Duration::from_millis(50));
                            if let Err(e) = fs::remove_dir_all(&container_workdir).map_err(|e| {
                                format!("[WARN] Failed to delete container workdir: {}", e)
                            }) {
                                eprintln!("[WARN] Failed to delete container workdir: {}", e);
                            }
                        }
                    })
                    .await
                    .unwrap();

                    Network::release_ips(&nets, &container_id).await;

                    if let Ok(code) = exit_status {
                        if code != 0 && code != 143 {
                            return Err(format!(
                                "Container process exited with exit code: {}",
                                code
                            ));
                        }

                        return Ok(code);
                    } else {
                        exit_status?;
                    }

                    Ok(0)
                });

                if exit_code.is_err() {
                    runtime_config.status = ContainerStatus::Error;
                } else if let Ok(code) = exit_code {
                    if code == 143 {
                        runtime_config.status = ContainerStatus::Stopped;
                    } else {
                        runtime_config.status = ContainerStatus::Exited;
                    }
                }

                if let Ok(config) = serde_json::to_string_pretty(&runtime_config) {
                    let _ = fs::write(container_workdir_clone.join("config.json"), config);
                }

                hosts::refresh_all_hosts();

                dup2_stdout(&saved_stdout).expect("[ERROR] Failed to restore stdout");
                dup2_stderr(&saved_stderr).expect("[ERROR] Failed to restore stderr");
                dup2_stdin(&saved_stdin).expect("[ERROR] Failed to restore stdin");

                // Kill a child process to prevent zombie process
                if let Ok(pid_str) = fs::read_to_string(container_workdir_clone.join("pid"))
                    && let Ok(pid) = pid_str.parse::<i32>()
                    && let Err(e) =
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), Signal::SIGKILL)
                {
                    eprintln!("[ERROR] Failed to kill container: {}", e);
                }
            }
        };

        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;

    Ok(())
}

/// Runs a container in the foreground, blocking until it exits.
///
/// Mirrors [`spawn_detach_container`]'s setup (named networks, per-network
/// IPAM, generated `/etc/hosts`, overlay mounts, volumes,
/// `/dev/.crabtainer_init`, cgroups, namespaces) but keeps stdio attached to
/// the caller. On exit the container's port forwarding,
/// cgroup, and overlay mount are cleaned up, `config.json` is updated with
/// the final status, and the container directory is removed when `--rm` is
/// set.
///
/// # Arguments
///
/// * `opts` - Full user-supplied container options.
/// * `container_id` - Generated container id (also its directory name).
///
/// # Errors
///
/// Returns an error string if the layout is missing, networking/IPAM setup
/// fails, the contained process errors, or any mount/spawn step fails.
pub async fn run_container(opts: ContainerOptions, container_id: String) -> Result<(), String> {
    const STACK_SIZE: usize = 5 * 1024 * 1024; // 5 MB
    let layout_dir = CrabtainerPaths::layout_store_dir().join(&opts.layout_name);
    if !layout_dir.exists() {
        return Err(format!(
            "Layout '{}' doesn't exist! Build it first using 'crabtainer build'.",
            opts.layout_name
        ));
    }

    println!("[HOST] Running a container...");
    let nets = Network::resolve_all(&opts.networks)?;

    let mut managers: Vec<NetworkManager> = Vec::new();
    for n in &nets {
        let m = NetworkManager::new(n).await.map_err(|e| e.to_string())?;
        m.ensure_network().await.map_err(|e| e.to_string())?;
        managers.push(m);
    }

    let ips = Network::allocate_ips(&nets, &container_id).await?;
    let assigned_ip = ips[0];

    let layout_rootfs = layout_dir.join("rootfs");

    let layout_opts: oci_spec::runtime::Spec = Spec::load(layout_dir.join("config.json")).unwrap();

    let default_args = layout_opts
        .process()
        .as_ref()
        .and_then(|p| p.args().as_ref());

    let default_cpu = layout_opts
        .linux()
        .as_ref()
        .and_then(|l| l.resources().as_ref())
        .and_then(|r| r.cpu().as_ref())
        .and_then(|c| c.quota());

    let default_memory = layout_opts
        .linux()
        .as_ref()
        .and_then(|l| l.resources().as_ref())
        .and_then(|r| r.memory().as_ref())
        .and_then(|m| m.limit());

    let cwd = layout_opts
        .process()
        .as_ref()
        .and_then(|p| p.cwd().to_str())
        .unwrap_or("/");

    let envs_from_config = layout_opts
        .process()
        .as_ref()
        .and_then(|p| p.env().to_owned())
        .unwrap_or(vec![]);

    let args = resolve_args(&opts.args, default_args.unwrap());

    let cpu_limit = resolve_cpu_limit(&opts.cpu_limit, default_cpu);

    let memory_limit = resolve_memory_limit(&opts.memory_limit, default_memory);

    let mut envs = envs_from_config.clone();
    envs.extend(opts.envs);

    println!(
        "[IPAM] Assigned IP for container {}: {}",
        container_id, assigned_ip
    );

    let ports = managers[0]
        .handle_ports(opts.ports.clone())
        .await
        .expect("Failed to handle ports");
    managers[0]
        .add_port_forwarding(ports, assigned_ip)
        .await
        .expect("Failed to create port forwarding");

    let container_workdir = CrabtainerPaths::runtime_dir().join(&container_id);
    fs::create_dir_all(&container_workdir)
        .map_err(|e| format!("Container workdir failed to create: {}", e))?;

    let hosts_name = opts
        .container_name
        .clone()
        .unwrap_or_else(|| container_id.to_string());
    hosts::write_hosts(&container_workdir, &hosts_name, assigned_ip, &opts.networks)
        .map_err(|e| e.to_string())?;

    let upper_dir = container_workdir.join("upper");
    let work_dir = container_workdir.join("work");
    let merged_rootfs = container_workdir.join("rootfs");

    fs::create_dir_all(&upper_dir).map_err(|e| format!("Upperdir failed to create: {}", e))?;
    fs::create_dir_all(&work_dir).map_err(|e| format!("Workdir failed to create: {}", e))?;
    fs::create_dir_all(&merged_rootfs).map_err(|e| format!("Rootfs failed to create: {}", e))?;

    let overlay_opts = format!(
        "lowerdir={},upperdir={},workdir={}",
        layout_rootfs.to_str().unwrap(),
        upper_dir.to_str().unwrap(),
        work_dir.to_str().unwrap()
    );

    println!("[HOST] Mounting");

    // Mounts
    mount(
        Some("overlay"),
        &merged_rootfs,
        Some("overlay"),
        MsFlags::empty(),
        Some(overlay_opts.as_str()),
    )
    .expect("[ERROR] Failed to mount overlayfs");

    mount(
        Some("proc"),
        &merged_rootfs.join("proc"),
        Some("proc"),
        MsFlags::empty(),
        None::<&str>,
    )
    .expect("Failed to mount /proc to container");

    mount(
        Some("sysfs"),
        &merged_rootfs.join("sys"),
        Some("sysfs"),
        MsFlags::empty(),
        None::<&str>,
    )
    .expect("Failed to mount /sys to container");

    mount(
        Some("/dev"),
        &merged_rootfs.join("dev"),
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .expect("Failed to mount /dev to container");

    // Volumes & bind mounts
    let container_init_path = merged_rootfs.join("dev/.crabtainer_init");
    let container_init_localization = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .join("crabtainer_init");
    fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .open(&container_init_path)
        .expect("[ERROR] Failed to open dev/.crabtainer_init");

    mount(
        Some(container_init_localization.to_str().unwrap()),
        &container_init_path,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_RDONLY,
        None::<&str>,
    )
    .expect("[ERROR] Failed to mount init program");

    hosts::bind_hosts(&merged_rootfs, &container_workdir.join("hosts"))
        .expect("[ERROR] Failed to mount hosts file");

    for vol in opts.volumes.iter() {
        let splited: Vec<&str> = vol.split(':').collect();

        let is_bind_mount = splited[0].contains("/") || splited[0].contains("~");

        let striped = splited[1]
            .strip_prefix("/")
            .expect("Failed to strip volume location");
        let container_path = merged_rootfs.join(striped);
        // let first_part_pathbuf = PathBuf::from(splited[0]);
        let volume_path = if is_bind_mount {
            PathBuf::from(splited[0])
                .canonicalize()
                .expect("Failed to canonicalize bind mount dir")
        } else {
            CrabtainerPaths::volumes_dir()
                .join(splited[0])
                .join("_data")
        };

        if !is_bind_mount && fs::metadata(&volume_path).is_err() {
            fs::create_dir_all(&volume_path).expect("Failed to create volume site dir");
            if fs::metadata(&container_path).is_ok() {
                copy_dir_all(&container_path, &volume_path)
                    .expect("Failed to copy container dir to volume");
            }

            let vol_config = VolumeConfig {
                name: splited[0].to_string(),
                creation_date: chrono::Utc::now(),
            };

            fs::write(
                volume_path.join("config.json"),
                serde_json::to_string_pretty(&vol_config)
                    .unwrap()
                    .as_bytes(),
            )
            .expect("Failed to write volume config file");
        }

        if fs::metadata(&container_path).is_err() {
            fs::create_dir_all(&container_path).expect("Failed to create container site dir");
        }

        mount(
            Some(
                volume_path
                    .to_str()
                    .expect("Failed to convert PathBuf to &str"),
            ),
            &container_path,
            None::<&str>,
            MsFlags::MS_BIND,
            None::<&str>,
        )
        .expect("Failed to mount volume");
    }

    println!("[HOST] Starting container {}", container_id);

    let final_opts = crate::engine::runtime::options::ContainerReady {
        layout_name: opts.layout_name.clone(),
        args: args.clone(),
        quota: Some(cpu_limit),
        memory_limit: Some(memory_limit),
        restart_policy: opts.restart_policy.clone(),
        workdir: cwd.to_string(),
        envs: envs.clone(),
    };

    let cgroup_dir = setup_cgroups(&container_id, &final_opts)?;

    let proc_dir = merged_rootfs.join("proc");
    fs::create_dir_all(&proc_dir).ok();

    let mut stack: Vec<u8> = vec![0u8; STACK_SIZE];

    let flags = CloneFlags::CLONE_NEWUTS
        | CloneFlags::CLONE_NEWPID
        | CloneFlags::CLONE_NEWNS
        | CloneFlags::CLONE_NEWNET;

    let child_pid = unsafe {
        clone(
            Box::new(|| child_process(&merged_rootfs, &container_id, &final_opts)),
            &mut stack[..],
            flags,
            Some(Signal::SIGCHLD as i32),
        )
        .expect("[ERROR] Failed to spawn child.")
    };

    if let Err(e) = attach_process_to_cgroup(&cgroup_dir, child_pid) {
        eprintln!("[WARN] Failed to attach process to cgroup: {}", e);
    };

    let container_name = if let Some(name) = &opts.container_name {
        name.clone()
    } else {
        container_id.to_string()
    };

    let mut runtime_config = crate::engine::runtime::options::RuntimeConfig {
        container_name,
        status: ContainerStatus::Active,
        layout_name: opts.layout_name.clone(),
        ip_address: assigned_ip,
        workdir: PathBuf::from(cwd),
        pid: child_pid.as_raw(),
        boot_id: save_boot_id(),
        restart_policy: opts.restart_policy.clone(),
        is_detached: false,
        args: args.clone(),
        cpu_limit,
        memory_limit,
        rm: opts.rm,
        ports: opts.ports.clone(),
        envs: envs.clone(),
        volumes: opts.volumes.clone(),
        networks: opts.networks.clone(),
        network_ips: nets
            .iter()
            .map(|n| n.name.clone())
            .zip(ips.iter().copied())
            .collect(),
    };

    fs::write(
        container_workdir.join("config.json"),
        serde_json::to_string_pretty(&runtime_config)
            .unwrap()
            .into_bytes(),
    )
    .unwrap();

    hosts::refresh_all_hosts();

    for (i, (m, ip)) in managers.iter().zip(&ips).enumerate() {
        m.attach_container(container_id.as_str(), child_pid.as_raw(), *ip, i)
            .await
            .map_err(|e| e.to_string())?;
    }

    std::thread::spawn(move || {
        let mut signals = signal_hook::iterator::Signals::new([
            signal_hook::consts::SIGINT,
            signal_hook::consts::SIGTERM,
        ])
        .expect("[CRITICAL] Failed to register signals");

        for sig in signals.forever() {
            let signal = match sig {
                signal_hook::consts::SIGINT => Signal::SIGINT,
                signal_hook::consts::SIGTERM => Signal::SIGTERM,
                _ => continue,
            };

            println!("[HOST] Sending kill signal to child.");

            if let Err(err) = nix::sys::signal::kill(child_pid, signal) {
                eprintln!("[ERROR] Failed to send signal to child: {}", err);
            };
        }
    });

    let is_error =
        tokio::task::spawn_blocking(move || match nix::sys::wait::waitpid(child_pid, None) {
            Ok(nix::sys::wait::WaitStatus::Exited(_, status)) => {
                println!("[INFO] Container exited with code {}", status);
                if status != 0 {
                    eprintln!("[INFO] Container process failed with exit code: {}", status,);
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Ok(nix::sys::wait::WaitStatus::Signaled(_, sig, _)) => {
                eprintln!("Container process exited with signal {:?}", sig);
                Ok(true)
            }
            Ok(status) => {
                println!("[INFO] Container proceed changed state: {:?}", status);
                Ok(false)
            }
            Err(e) => Err(format!("[ERROR] Error waiting for child process: {:?}", e)),
        })
        .await
        .map_err(|e| format!("[ERROR] Error waiting for child process: {}", e))??;

    let ports2 = managers[0]
        .handle_ports(opts.ports.clone())
        .await
        .expect("Failed to handle ports");
    managers[0]
        .remove_port_forwarding(ports2, assigned_ip)
        .await
        .expect("Failed to remove port forwarding");

    Network::release_ips(&nets, &container_id).await;
    if let Err(e) = fs::remove_dir(&cgroup_dir) {
        eprintln!("[WARN] Error during cgroup deletion: {}", e);
    }

    println!("[HOST] Umounting");

    if let Err(e) = umount2(&merged_rootfs, MntFlags::MNT_DETACH) {
        eprintln!("[WARN] Failed to umount: {}", e);
    }

    if is_error {
        runtime_config.status = ContainerStatus::Error;
    } else {
        runtime_config.status = ContainerStatus::Exited;
    }

    fs::write(
        container_workdir.join("config.json"),
        serde_json::to_string_pretty(&runtime_config)
            .unwrap()
            .into_bytes(),
    )
    .unwrap();

    hosts::refresh_all_hosts();

    if opts.rm {
        fs::remove_dir_all(&container_workdir)
            .map_err(|e| format!("[WARN] Failed to delete container workdir: {}", e))?;
    }

    println!("[HOST] Container stopped");

    Ok(())
}

/// Child-process entry point for detached containers.
///
/// Unlike [`child_process`] it first blocks on the `sync_raw_fd` pipe until
/// the parent signals (after `config.json` and network setup) that it may
/// continue, then delegates to [`child_process`].
fn detach_child_process(
    rootfs: &Path,
    container_id: &String,
    options: &crate::engine::runtime::options::ContainerReady,
    sync_raw_fd: RawFd,
) -> isize {
    let mut buf = [0u8; 1];
    let sync_read_fd = unsafe { OwnedFd::from_raw_fd(sync_raw_fd) };

    if let Err(e) = nix::unistd::read(&sync_read_fd, &mut buf) {
        eprintln!(
            "[child] Failed sync pipe read (errno {}): {}",
            e, container_id
        );
        std::process::exit(1);
    }

    child_process(rootfs, container_id, options)
}

/// The cloned child that becomes PID 1 inside the container.
///
/// Runs inside the fresh namespaces and performs the container setup:
///
/// 1. sets the container hostname,
/// 2. makes the mount namespace private and bind-mounts the rootfs,
/// 3. `pivot_root`s into the rootfs and unmounts/removes the old root,
/// 4. chdirs into the workdir and writes `resolv.conf`,
/// 5. `execve`s `/dev/.crabtainer_init` with the container's args and envs.
///
/// Returns the process exit code (`0`) — the actual `execve` replaces the
/// process image, so this is only reached on failure paths.
fn child_process(
    rootfs: &Path,
    container_id: &String,
    options: &crate::engine::runtime::options::ContainerReady,
) -> isize {
    sethostname(container_id).ok();

    if let Err(e) = mount(
        None::<&str>,
        "/",
        None::<&str>,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None::<&str>,
    ) {
        eprintln!("[CHILD ERROR] Failed to mount / on MS_PRIVATE: {}", e);
        return 1;
    }

    if let Err(e) = mount(
        Some(rootfs),
        rootfs,
        None::<&str>,
        MsFlags::MS_BIND | MsFlags::MS_REC,
        None::<&str>,
    ) {
        eprintln!("[CHILD ERROR] Failed to mount old_root: {}", e);
        return 1;
    }

    let old_root_dir = rootfs.join(".oldroot");
    if let Err(e) = fs::create_dir_all(&old_root_dir) {
        eprintln!("[CHILD ERROR] Failed to create old root: {}", e);
        return 1;
    }

    if let Err(e) = chdir(rootfs) {
        eprintln!("[CHILD ERROR] Failed to chdir root: {}", e);
        return 1;
    }

    if let Err(e) = nix::unistd::pivot_root(".", ".oldroot") {
        eprintln!("[CHILD ERROR] Failed to pivot root: {}", e);
        return 1;
    }

    if let Err(e) = chdir(options.workdir.as_str()) {
        eprintln!("[CHILD ERROR] Failed to chdir to workdir: {}", e);
        return 1;
    }

    fs::write(
        "/etc/resolv.conf",
        "nameserver 1.1.1.1\nnameserver 8.8.8.8\n".as_bytes(),
    )
    .expect("[ERROR] Failed to write resolv.conf file");

    umount2("/.oldroot", MntFlags::MNT_DETACH)
        .map_err(|e| eprintln!("[CHILD WARN] Failed to umount .oldroot: {}", e))
        .ok();

    let old_root_path = Path::new("/.oldroot");
    if let Err(e) = fs::remove_dir_all(old_root_path) {
        eprintln!("[WARN] Failed to remove old root: {}", e);
    }

    if options.args.is_empty() {
        eprintln!("[CHILD ERROR] No command specified for container execution.");
        std::process::exit(1);
    }

    let cmd_cstring: CString = CString::new("/dev/.crabtainer_init").unwrap();
    let mut args_cstring: Vec<CString> = vec![cmd_cstring.clone()];

    args_cstring.extend(
        options
            .args
            .iter()
            .map(|arg| {
                CString::new(arg.as_str()).expect("[CHILD ERROR] Failed to convert arg to CString")
            })
            .collect::<Vec<CString>>(),
    );

    let mut envs_cstring: Vec<CString> = vec![];
    envs_cstring.extend(
        options
            .envs
            .iter()
            .map(|e| {
                CString::new(e.as_str()).expect("[CHILD ERROR] Failed to convert env to CString")
            })
            .collect::<Vec<CString>>(),
    );

    match execve(&cmd_cstring, &args_cstring, &envs_cstring) {
        Ok(_) => 0,
        Err(e) => {
            eprintln!("[CHILD ERROR] Failed to exec container command: {}", e);
            std::process::exit(127);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// Empty CLI args fall back to the layout args.
    fn resolve_args_layout_args_when_command_args_empty() {
        let layout_args: Vec<String> = vec!["-lh".to_string()];
        assert_eq!(resolve_args(&Vec::new(), &layout_args), vec!["-lh"]);
    }

    #[test]
    /// Both empty arg sources yield an empty result.
    fn resolve_args_empty_layout_args_and_empty_command_args() {
        assert!(resolve_args(&Vec::new(), &Vec::new()).is_empty());
    }

    #[test]
    /// Provided CLI args take precedence over layout args.
    fn resolve_args_prefers_provided_args() {
        let args: Vec<String> = vec!["-lh".to_string()];
        assert_eq!(
            resolve_args(&Vec::from(["aux".to_string()]), &args),
            vec!["aux"]
        );
    }

    #[test]
    /// `resolve_cpu_limit` converts a CLI core count to a quota.
    fn resolve_cpu_limit_uses_cli_quota_when_given() {
        assert_eq!(resolve_cpu_limit(&Some(2.0), None), 200000);
    }

    #[test]
    /// Without a CLI limit the layout quota is used.
    fn resolve_cpu_limit_uses_layout_quota_when_no_cli() {
        assert_eq!(resolve_cpu_limit(&None, Some(50000)), 50000);
    }

    #[test]
    /// Without any limit a full 100000 µs period is used.
    fn resolve_cpu_limit_defaults_when_nothing_given() {
        assert_eq!(resolve_cpu_limit(&None, None), 100000);
    }

    #[test]
    /// A CLI limit wins over the layout quota.
    fn resolve_cpu_limit_cli_takes_precedence_over_layout() {
        assert_eq!(resolve_cpu_limit(&Some(2.0), Some(50000)), 200000);
    }

    #[test]
    /// `resolve_memory_limit` uses the CLI value when given.
    fn resolve_memory_limit_uses_cli_limit_when_given() {
        assert_eq!(resolve_memory_limit(&Some(512.0), None), 512);
    }

    #[test]
    /// Without a CLI limit the layout memory limit is used.
    fn resolve_memory_limit_uses_layout_limit_when_no_cli() {
        assert_eq!(resolve_memory_limit(&None, Some(1024)), 1024);
    }

    #[test]
    /// Without any limit 1 GiB is used.
    fn resolve_memory_limit_defaults_when_nothing_given() {
        assert_eq!(resolve_memory_limit(&None, None), 1024 * 1024 * 1024);
    }

    #[test]
    /// A CLI limit wins over the layout memory limit.
    fn resolve_memory_limit_cli_takes_precedence_over_layout() {
        assert_eq!(resolve_memory_limit(&Some(512.0), Some(1024)), 512);
    }
}
