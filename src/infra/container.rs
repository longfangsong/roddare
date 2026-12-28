//! Container lifecycle via runc: bundle preparation, detached start/stop, and
//! exit observation (ADR 0005).
//!
//! This is *mechanism*: it answers "how do I run this rootfs as an isolated
//! process on this Machine", never "should this Instance be running" — that
//! decision lives in [`crate::domain::keeper::restart`] and is orchestrated by
//! [`crate::application::keeper`].
//!
//! runc is invoked as an external binary rather than embedded as a library.
//! The OCI runtime spec it consumes is generated here, so the compliance bar
//! is "runc accepts our bundles", not full spec conformance (ADR 0005).
//!
//! Lifecycle model: `runc create` + `runc start` launch the container detached
//! and return immediately; [`state`] then reports its state by parsing
//! `runc list --format json`. The Keeper drives restarts from those
//! observations. Nothing here blocks or supervises — one short-lived command
//! per action, which also means a Keeper restart loses no state: runc's own
//! records under `/run/roddare/runc` survive it (ADR 0003).
//!
//! For Instances the Keeper starts, `runc run --keep` is wrapped in a detached
//! shell that writes the Instance's stdout and stderr to its capped log file and
//! saves the exit code to a file the Keeper reads on its next reconciliation.
//! The wrapper is in its own session, so the Instance and its exit status
//! survive a Keeper restart; a restarted Keeper adopts the running Instance from
//! runc's state under `/run/roddare/runc` (ADR 0003).

use super::logs::open_log_append;
use anyhow::{Context, Result, bail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Where runc keeps its per-container state. Survives Keeper restarts.
const RUNC_ROOT: &str = "/run/roddare/runc";

/// Where the OCI image specification puts an image's `StopSignal` in the runtime
/// config. The bundle outlives the Keeper, so [`stop`] finds it there.
const STOP_SIGNAL_ANNOTATION: &str = "org.opencontainers.image.stopSignal";
/// What asks a program to end when its image does not say.
const DEFAULT_STOP_SIGNAL: &str = "SIGTERM";

/// What [`state`] found out about one container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContainerState {
    /// The container exists and its init process is running.
    Running,
    /// The container exists but has exited. runc does not record the exit code
    /// (see module docs), so no code is carried here.
    Exited,
    /// No record: the container was never created here, or was deleted.
    Missing,
}

/// A path on the Machine bind-mounted into the Instance: a Volume's directory,
/// or a Declared File.
pub struct BindMount {
    /// The directory or file on the Machine holding the content.
    pub source: PathBuf,
    /// Where it appears inside the Instance.
    pub destination: String,
    /// Read-only mounts are the Instance's Declared Files (PRD 0006); Volumes
    /// stay writable.
    pub read_only: bool,
}

/// A host device node exposed in an Instance at the path its Service declares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDevice {
    /// Where it appears inside the Instance: the path the Service declared.
    pub path: String,
    /// The resolved host device node to bind-mount from.
    pub source: PathBuf,
    /// `c` for a character device, `b` for a block device.
    pub kind: &'static str,
    pub major: u64,
    pub minor: u64,
    pub file_mode: u32,
    pub uid: u32,
    pub gid: u32,
}

/// Resolve the host device nodes a Service declares. Each path must exist,
/// resolve through symlinks to a character or block device, and carries the
/// major/minor numbers and ownership its OCI entry needs.
pub fn resolve_devices(paths: &[String]) -> Result<Vec<HostDevice>> {
    paths.iter().map(|path| resolve_device(path)).collect()
}

/// Resolve one declared device path on this Machine.
#[cfg(unix)]
pub fn resolve_device(path: &str) -> Result<HostDevice> {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let source = std::fs::canonicalize(path)
        .with_context(|| format!("device {path} does not exist or cannot be resolved"))?;
    let metadata = std::fs::metadata(&source).with_context(|| format!("reading device {path}"))?;
    let file_type = metadata.file_type();
    let kind = if file_type.is_char_device() {
        "c"
    } else if file_type.is_block_device() {
        "b"
    } else {
        bail!("device {path} is not a character or block device");
    };
    let rdev = metadata.rdev();
    Ok(HostDevice {
        path: path.to_string(),
        source,
        kind,
        major: libc::major(rdev as libc::dev_t) as u64,
        minor: libc::minor(rdev as libc::dev_t) as u64,
        file_mode: metadata.mode() & 0o7777,
        uid: metadata.uid(),
        gid: metadata.gid(),
    })
}

#[cfg(not(unix))]
pub fn resolve_device(path: &str) -> Result<HostDevice> {
    bail!("device {path}: host devices are only supported on Unix")
}

/// Everything needed to start one Instance, assembled by the caller.
pub struct ContainerSpec<'a> {
    /// Service name; doubles as the runc container id and bundle directory name.
    pub service: &'a str,
    /// Extracted rootfs directory (from [`super::image::pull`]).
    pub rootfs: &'a Path,
    /// Which image `rootfs` is from (from [`super::image::Image::id`]).
    pub image_id: &'a str,
    /// Full argv for the container's init process, already composed from the
    /// image's entrypoint/cmd and the Service's declaration. `None` means
    /// neither declares a command; a placeholder keeps the container alive
    /// instead of crash-looping.
    pub args: Option<&'a [String]>,
    /// Environment variables, as `K=V` pairs, already merged from the image's
    /// config and the Service's declaration.
    pub env: &'a [(String, String)],
    /// Numeric ids the init process runs as (resolved from the image's `User`
    /// and the declaration by the caller).
    pub user: (u32, u32),
    /// Working directory of the init process.
    pub cwd: &'a str,
    /// Path of the network namespace this Instance runs in
    /// (`/run/netns/<name>`, from [`super::network`]). runc joins it instead of
    /// creating a fresh one, so the veth and addresses survive.
    pub netns_path: &'a Path,
    /// Address to write into the container's `/etc/resolv.conf`. Today this is
    /// the Machine's DNS proxy; Step 6 wires the proxy itself up.
    pub dns_server: &'a str,
    /// The Instance's IPv4 bridge address, written into its `/etc/hosts` next
    /// to its hostname.
    pub ipv4: &'a str,
    /// The Instance's IPv6 bridge address, also written into `/etc/hosts`;
    /// absent on an IPv4-only Machine.
    pub ipv6: Option<&'a str>,
    /// This Instance's writable-layer directory: the overlay's `upper/` and
    /// `work/` live inside it, and deleting it discards the writable layer. So
    /// does starting on another image than the layer was made on.
    pub overlay_dir: &'a Path,
    /// The Volumes mounted into this Instance, each already prepared on disk.
    pub mounts: &'a [BindMount],
    /// Host devices declared by the Service, already resolved on this Machine.
    pub devices: &'a [HostDevice],
    /// Extra Linux capabilities to add to the container beyond the defaults.
    pub cap_add: &'a [String],
    /// Size of the Instance's `/dev/shm` tmpfs, e.g. `2g`; absent for 64MB.
    pub shm_size: Option<&'a str>,
    /// Resource limits by Linux name (e.g. `memlock`, `nofile`), with soft and
    /// hard set to the same value. `-1` means unlimited.
    pub ulimits: &'a BTreeMap<String, i64>,
    /// The signal that asks the program to end, if the image names one.
    pub stop_signal: Option<&'a str>,
}

/// Create and start one Instance detached. Fails if a container with this id
/// already exists — the caller checks or removes first (the Keeper's
/// reconcile loop does exactly that).
///
/// The Keeper uses [`create_and_start_logged`]; this remains for a direct start
/// without log capture (for example a future verification tool).
#[allow(dead_code)]
pub fn create_and_start(spec: &ContainerSpec<'_>) -> Result<()> {
    let bundle = prepare_bundle(spec)?;

    let config = generate_spec(spec, &bundle.join("resolv.conf"), &bundle.join("hosts"));
    std::fs::write(
        bundle.join("config.json"),
        serde_json::to_string_pretty(&config)?,
    )
    .context("writing OCI config.json")?;

    run_runc(&["create", spec.service], &bundle)?;
    run_runc(&["start", spec.service], &bundle)?;
    Ok(())
}

/// Create and start one Instance while capturing its stdout/stderr into
/// `log_path` (capped by [`super::logs::LOG_CAP_BYTES`]) and saving its exit
/// code into `exit_code_path` when it exits. The wrapper and the container
/// outlive a Keeper restart, so the exit status is still recorded if the
/// Keeper is down when the Instance exits.
pub fn create_and_start_logged(
    spec: &ContainerSpec<'_>,
    log_path: &Path,
    exit_code_path: &Path,
) -> Result<()> {
    // The wait below recognises the new container by its id alone, so one that is
    // already there would pass for it.
    if state(spec.service)? != ContainerState::Missing {
        bail!("a container '{}' already exists", spec.service);
    }
    let bundle = prepare_bundle(spec)?;
    let config = generate_spec(spec, &bundle.join("resolv.conf"), &bundle.join("hosts"));
    std::fs::write(
        bundle.join("config.json"),
        serde_json::to_string_pretty(&config)?,
    )
    .context("writing OCI config.json")?;

    if let Some(parent) = exit_code_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    // The wrapper runs with the bundle as its working directory, so give it an
    // absolute path even if the state dir was configured relative to ours.
    let exit_code_path = std::path::absolute(exit_code_path)
        .with_context(|| format!("resolving {}", exit_code_path.display()))?;
    let _ = std::fs::remove_file(&exit_code_path);
    let log_file = open_log_append(log_path)?;
    log_file.set_len(0)?;
    let stdout = log_file
        .try_clone()
        .context("cloning log file for stdout")?;
    let stderr = log_file
        .try_clone()
        .context("cloning log file for stderr")?;

    // A tiny shell wrapper is what makes the exit status outlive the Keeper:
    // it waits for `runc run` and writes the code to a file, independently of
    // any thread in this process. `--keep` keeps a stopped container visible to
    // `runc list` until the Keeper removes it, so an Instance that exits
    // immediately is still observed as Exited rather than as a failed start.
    // The wrapper gets its own session so a terminal signal to the Keeper does
    // not take the Instance down with it (ADR 0003).
    const WRAPPER: &str = r#""$1" --root "$2" run --keep "$3"
status=$?
tmp="$4.tmp.$$"
printf '%s\n' "$status" > "$tmp" && mv -f "$tmp" "$4"
exit "$status"
"#;
    let mut cmd = Command::new("/bin/sh");
    cmd.args(["-c", WRAPPER, "sh", "runc", RUNC_ROOT, spec.service])
        .arg(&exit_code_path)
        .current_dir(&bundle)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe and only touches this new child.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let mut child = cmd
        .spawn()
        .context("spawning runc run wrapper (is runc installed?)")?;

    // Wait until runc has created the container (or already exited). Polling
    // `runc list` avoids racing the short-lived runc process on fast exits.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut last_error = None;
    loop {
        match state(spec.service) {
            Ok(ContainerState::Running) | Ok(ContainerState::Exited) => break,
            Ok(ContainerState::Missing) => {}
            Err(e) => last_error = Some(e),
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // The wrapper can exit just before `runc list` reflects the
                // container. Check once more before calling this a start
                // failure.
                match state(spec.service) {
                    Ok(ContainerState::Running) | Ok(ContainerState::Exited) => break,
                    Ok(ContainerState::Missing) => {
                        bail!(
                            "runc run exited before creating container '{}' ({status})",
                            spec.service
                        );
                    }
                    Err(e) => return Err(e.context(format!("starting '{}'", spec.service))),
                }
            }
            Ok(None) => {}
            Err(e) => return Err(e).context("waiting for runc run wrapper"),
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            if let Some(e) = last_error {
                return Err(e.context(format!("timed out starting '{}'", spec.service)));
            }
            bail!("timed out starting container '{}'", spec.service);
        }
        thread::sleep(Duration::from_millis(20));
    }

    // Reap the wrapper while the Keeper is alive. The wrapper writes the exit
    // code itself, so this is only about avoiding a zombie; if the Keeper exits
    // first, the detached wrapper still records the status.
    let _ = thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Read the exit code saved by [`create_and_start_logged`], if the Instance
/// has exited and the file is present.
pub fn read_exit_code(path: &Path) -> Option<i64> {
    std::fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// What happened to the container's init process, read from `runc list`.
pub fn state(service: &str) -> Result<ContainerState> {
    // runc keeps its records under /run, which a reboot wipes: after one, the
    // directory is gone and `runc list` fails rather than reporting nothing.
    // Making it means the answer is "no containers" and the Keeper rebuilds
    // every Instance from its own state dir (ADR 0003).
    std::fs::create_dir_all(RUNC_ROOT)
        .with_context(|| format!("creating runc's state directory {RUNC_ROOT}"))?;
    let output = Command::new("runc")
        .args(["--root", RUNC_ROOT, "list", "--format", "json"])
        .output()
        .context("spawning runc list (is runc installed?)")?;
    if !output.status.success() {
        bail!(
            "`runc list` failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    let entries = parse_list(&output.stdout)?;

    for entry in entries {
        if entry["id"].as_str() == Some(service) {
            return Ok(match entry["status"].as_str() {
                Some("running") | Some("created") | Some("paused") => ContainerState::Running,
                Some("stopped") => ContainerState::Exited,
                other => bail!("unexpected runc status {other:?} for '{service}'"),
            });
        }
    }
    Ok(ContainerState::Missing)
}

/// The entries of `runc list --format json`. runc prints `null` when it holds
/// no containers at all, which is not an empty array to a JSON parser.
fn parse_list(output: &[u8]) -> Result<Vec<serde_json::Value>> {
    let listed: serde_json::Value =
        serde_json::from_slice(output).context("parsing runc list output")?;
    match listed {
        serde_json::Value::Array(entries) => Ok(entries),
        serde_json::Value::Null => Ok(Vec::new()),
        other => bail!("unexpected runc list output: {other}"),
    }
}

/// The parts of an Instance's OCI config that `runc exec` must match.
pub struct ExecSpec {
    pub bundle: PathBuf,
    pub user: String,
    pub cwd: String,
    pub env: Vec<String>,
}

/// Read the stamped container config for an Instance so an exec process can
/// join it with the same user, working directory and environment.
pub fn exec_spec(service: &str) -> Result<ExecSpec> {
    let bundle = bundle_dir(service);
    let config_path = bundle.join("config.json");
    let config_text = std::fs::read_to_string(&config_path)
        .with_context(|| format!("reading {}", config_path.display()))?;
    let config: serde_json::Value =
        serde_json::from_str(&config_text).context("parsing OCI config.json")?;
    let process = &config["process"];
    let uid = process["user"]["uid"].as_u64().unwrap_or(0);
    let gid = process["user"]["gid"].as_u64().unwrap_or(0);
    let cwd = process["cwd"].as_str().unwrap_or("/").to_string();
    let env: Vec<String> = process["env"]
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(ExecSpec {
        bundle,
        user: format!("{uid}:{gid}"),
        cwd,
        env,
    })
}

/// One spawned `runc exec` process and, for a TTY run, the PTY master its
/// merged output must be read from.
pub struct SpawnedExec {
    pub child: tokio::process::Child,
    pub tty_master: Option<std::fs::File>,
}

/// Spawn `runc exec` with piped stdio so its output can be streamed while it
/// runs and its stdin fed incrementally. `interactive` keeps stdin open for the
/// caller; otherwise the command sees an empty stdin and cannot block on it.
/// For a TTY run, runc's output side is attached to a PTY slave so `runc exec
/// --tty` finds a console even when the Keeper itself has no terminal.
pub fn spawn_exec(
    service: &str,
    command: &[String],
    tty: bool,
    interactive: bool,
) -> Result<SpawnedExec> {
    let spec = exec_spec(service)?;
    let mut cmd = tokio::process::Command::new("runc");
    cmd.args(["--root", RUNC_ROOT, "exec"]);
    if tty {
        cmd.arg("--tty");
    }
    cmd.args(["--user", &spec.user, "--cwd", &spec.cwd]);
    for entry in &spec.env {
        cmd.args(["--env", entry]);
    }
    cmd.arg(service);
    cmd.args(command);
    cmd.current_dir(&spec.bundle);
    cmd.stdin(if interactive {
        std::process::Stdio::piped()
    } else {
        std::process::Stdio::null()
    });
    let tty_master = if tty {
        let (master, slave) = open_pty()?;
        let slave_err = slave.try_clone().context("cloning PTY slave for stderr")?;
        cmd.stdout(std::process::Stdio::from(slave));
        cmd.stderr(std::process::Stdio::from(slave_err));
        Some(master)
    } else {
        cmd.stdout(std::process::Stdio::piped());
        cmd.stderr(std::process::Stdio::piped());
        None
    };
    let child = cmd
        .spawn()
        .context("spawning runc exec (is it installed?)")?;
    Ok(SpawnedExec { child, tty_master })
}

#[cfg(unix)]
fn open_pty() -> Result<(std::fs::File, std::fs::File)> {
    use std::os::fd::FromRawFd;
    let mut master = -1;
    let mut slave = -1;
    let status = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if status != 0 {
        bail!(
            "allocating a PTY failed: {}",
            std::io::Error::last_os_error()
        );
    }
    let winsize = libc::winsize {
        ws_row: 24,
        ws_col: 80,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        let _ = libc::ioctl(master, libc::TIOCSWINSZ, &winsize);
        let _ = libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC);
        let _ = libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC);
    }
    let master = unsafe { std::fs::File::from_raw_fd(master) };
    let slave = unsafe { std::fs::File::from_raw_fd(slave) };
    Ok((master, slave))
}

#[cfg(not(unix))]
fn open_pty() -> Result<(std::fs::File, std::fs::File)> {
    bail!("tty exec is only supported on Unix")
}

/// Ask a running container to end by itself, and wait until it has or `grace` is
/// over. Returns whether it is no longer running; if it still is, [`remove`] ends
/// it by force. One that cannot be asked is not waited for.
pub async fn stop(service: &str, grace: Duration) -> Result<bool> {
    if state(service)? != ContainerState::Running {
        return Ok(true);
    }
    let signal = stop_signal(service);
    if let Err(e) = run_runc_quiet(&["kill", service, &signal]) {
        // It may have ended just now, or runc does not know the image's signal.
        if state(service)? != ContainerState::Running {
            return Ok(true);
        }
        if signal == DEFAULT_STOP_SIGNAL {
            return Err(e);
        }
        run_runc_quiet(&["kill", service, DEFAULT_STOP_SIGNAL])?;
    }
    let deadline = Instant::now() + grace;
    while state(service)? == ContainerState::Running {
        if Instant::now() >= deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(true)
}

/// The signal the container's image wants to be stopped with.
fn stop_signal(service: &str) -> String {
    std::fs::read(bundle_dir(service).join("config.json"))
        .ok()
        .and_then(|config| serde_json::from_slice::<serde_json::Value>(&config).ok())
        .and_then(|config| {
            let signal = config["annotations"][STOP_SIGNAL_ANNOTATION].as_str()?;
            Some(signal.to_string())
        })
        .unwrap_or_else(|| DEFAULT_STOP_SIGNAL.to_string())
}

/// Delete one container, killing it if it still runs, then remove its bundle. A container that does
/// not exist is fine; one that is still there afterwards is an error, and its
/// bundle is left alone. The unmount must happen before the bundle is deleted, or
/// `remove_dir_all` would delete the container's files through the mount point.
pub fn remove(service: &str) -> Result<()> {
    let bundle = bundle_dir(service);
    let deleted = run_runc_quiet(&["delete", "--force", service]);
    // What counts is whether it is gone, not what the command said: runc gives up
    // on a process that does not die, such as one stuck in disk I/O.
    if state(service)? != ContainerState::Missing {
        deleted?;
        bail!("container '{service}' is still there after `runc delete --force`");
    }

    unmount_rootfs(&bundle)?;
    if bundle.exists() {
        std::fs::remove_dir_all(&bundle)
            .with_context(|| format!("removing bundle {}", bundle.display()))?;
    }
    Ok(())
}

/// Detach the bundle's rootfs mount. A container that is still running holds
/// it, so a plain unmount can fail; the lazy one detaches it from the tree at
/// once, which is what keeps the `remove_dir_all` that follows from deleting
/// the container's own files (and leaving whiteouts in the writable layer).
fn unmount_rootfs(bundle: &Path) -> Result<()> {
    let rootfs = bundle.join("rootfs");
    if !rootfs.exists() {
        return Ok(());
    }
    let status = Command::new("umount")
        .arg(&rootfs)
        .status()
        .context("spawning umount")?;
    if !status.success() {
        // Busy or already unmounted: lazy covers the first, and a no-op the
        // second.
        let _ = Command::new("umount").arg("-l").arg(&rootfs).status();
    }
    Ok(())
}

// ---- internals -------------------------------------------------------------

fn bundle_dir(service: &str) -> PathBuf {
    PathBuf::from("/run/roddare/bundles").join(service)
}

/// Prepare the bundle directory: clear leftovers, stack an overlay on the
/// image store's rootfs so the Instance gets a writable layer of its own, and
/// write this container's private resolv.conf and hosts. Those two live in the
/// bundle (not inside the rootfs) and are mounted over `/etc/resolv.conf` and
/// `/etc/hosts` by the OCI spec.
///
/// The overlay's `upper/` and `work/` live in the Instance's own directory
/// (`spec.overlay_dir`), not in the bundle: the bundle is on tmpfs, and overlay
/// needs upper and work on a real filesystem. Deleting the Instance directory
/// is what discards the writable layer; see also [`prepare_overlay`].
fn prepare_bundle(spec: &ContainerSpec<'_>) -> Result<PathBuf> {
    let bundle = bundle_dir(spec.service);

    if bundle.exists() {
        // A previous run may have left the rootfs mounted; detach it first so
        // remove_dir_all cannot delete the container's files through it.
        unmount_rootfs(&bundle)?;
        std::fs::remove_dir_all(&bundle)
            .with_context(|| format!("clearing stale bundle {}", bundle.display()))?;
    }
    crate::infra::utils::create_private_dir(&bundle)?;
    std::fs::create_dir_all(bundle.join("rootfs"))?;

    let (upper, work) = prepare_overlay(spec.overlay_dir, spec.image_id)?;
    let options = format!(
        "lowerdir={},upperdir={},workdir={}",
        spec.rootfs.display(),
        upper.display(),
        work.display()
    );
    let status = Command::new("mount")
        .args([
            "-t",
            "overlay",
            "overlay",
            "-o",
            &options,
            &bundle.join("rootfs").to_string_lossy(),
        ])
        .status()
        .context("spawning mount -t overlay")?;
    if !status.success() {
        bail!(
            "mount -t overlay -o {options} {} failed",
            bundle.join("rootfs").display()
        );
    }

    std::fs::write(
        bundle.join("resolv.conf"),
        format!(
            "nameserver {}\nsearch roddare\noptions ndots:5\n",
            spec.dns_server
        ),
    )
    .context("writing resolv.conf")?;

    let mut hosts = format!(
        "127.0.0.1 localhost\n::1 localhost\n{} roddare-{}\n",
        spec.ipv4, spec.service
    );
    if let Some(ipv6) = spec.ipv6 {
        hosts.push_str(&format!("{ipv6} roddare-{}\n", spec.service));
    }
    std::fs::write(bundle.join("hosts"), hosts).context("writing hosts")?;

    Ok(bundle)
}

/// Make the overlay's `upper/` and `work/` ready to go on top of one image.
///
/// A restart keeps the writable layer, unless `latest` names another image by now.
/// What the Instance changed in the old image would then hide files of the new one,
/// a mix that neither the image nor the Instance ever had, so it starts without.
fn prepare_overlay(overlay_dir: &Path, image_id: &str) -> Result<(PathBuf, PathBuf)> {
    crate::infra::utils::create_private_dir(overlay_dir)?;
    let upper = overlay_dir.join("upper");
    let work = overlay_dir.join("work");
    let made_on = overlay_dir.join("image");
    let recorded = match std::fs::read_to_string(&made_on) {
        Ok(recorded) => Some(recorded),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).with_context(|| format!("reading {}", made_on.display())),
    };
    if recorded.as_deref() != Some(image_id) {
        // Without a record the layer is from a version that kept none. Its image is
        // unknown, and most likely the same.
        if let Some(old) = recorded {
            eprintln!(
                "roddare: the image changed from {old} to {image_id}; discarding the writable layer {}",
                upper.display()
            );
            for dir in [&upper, &work] {
                if dir.exists() {
                    std::fs::remove_dir_all(dir)
                        .with_context(|| format!("discarding {}", dir.display()))?;
                }
            }
        }
        // Only now, so that discarding starts over if it was interrupted.
        crate::infra::private_file::write_private(&made_on, image_id.as_bytes())
            .with_context(|| format!("writing {}", made_on.display()))?;
    }
    for dir in [&upper, &work] {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating overlay directory {}", dir.display()))?;
    }
    Ok((upper, work))
}

/// The capabilities a small container normally has (Docker's defaults). An
/// empty set leaves root unable to bind privileged ports, chown, or setuid,
/// which breaks the ingress gateway and stock images such as nginx.
const CAPABILITIES: [&str; 14] = [
    "CAP_AUDIT_WRITE",
    "CAP_CHOWN",
    "CAP_DAC_OVERRIDE",
    "CAP_FOWNER",
    "CAP_FSETID",
    "CAP_KILL",
    "CAP_MKNOD",
    "CAP_NET_BIND_SERVICE",
    "CAP_NET_RAW",
    "CAP_SETFCAP",
    "CAP_SETGID",
    "CAP_SETPCAP",
    "CAP_SETUID",
    "CAP_SYS_CHROOT",
];

/// The device nodes every Instance gets, as (path, major, minor). They are
/// bind-mounted from the Machine's `/dev` and allowed by the device cgroup;
/// `/dev/net/tun` is what a Service that opens a tun device (WireGuard in
/// userspace, OpenVPN) needs.
const DEVICES: [(&str, u64, u64); 7] = [
    ("/dev/null", 1, 3),
    ("/dev/net/tun", 10, 200),
    ("/dev/zero", 1, 5),
    ("/dev/full", 1, 7),
    ("/dev/random", 1, 8),
    ("/dev/urandom", 1, 9),
    ("/dev/tty", 5, 0),
];

/// The intermediate directories under `/dev` that device paths need, shallowest
/// first and without duplicates.
fn device_parent_dirs<'a>(paths: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut parents = Vec::new();
    for path in paths {
        let mut current = Path::new(path).parent();
        while let Some(parent) = current {
            let text = parent.to_string_lossy();
            if text == "/dev" || !text.starts_with("/dev/") {
                break;
            }
            if !parents.iter().any(|p| p == &text) {
                parents.push(text.to_string());
            }
            current = parent.parent();
        }
    }
    parents.sort_by(|a, b| {
        a.matches('/')
            .count()
            .cmp(&b.matches('/').count())
            .then_with(|| a.cmp(b))
    });
    parents
}

/// Generate a minimal OCI runtime spec. Compliance bar: runc 1.x accepts it
/// (verified on the target Machines), not full spec conformance.
fn generate_spec(spec: &ContainerSpec<'_>, resolv_conf: &Path, hosts: &Path) -> serde_json::Value {
    let args: Vec<String> = match spec.args {
        Some(args) => args.to_vec(),
        // Neither the Service nor the image declares a command: a placeholder
        // that stays alive. An instantly-exiting container would read as a crash
        // and send the Keeper into its restart back-off loop.
        None => vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "echo 'roddare: no command declared for this Service' && sleep infinity".to_string(),
        ],
    };
    let env: Vec<String> = spec.env.iter().map(|(k, v)| format!("{k}={v}")).collect();
    let mut all_devices: Vec<HostDevice> = DEVICES
        .iter()
        .map(|(path, major, minor)| HostDevice {
            path: (*path).to_string(),
            source: PathBuf::from(path),
            kind: "c",
            major: *major,
            minor: *minor,
            file_mode: 0o666,
            uid: 0,
            gid: 0,
        })
        .collect();
    for device in spec.devices {
        if !all_devices.iter().any(|fixed| fixed.path == device.path) {
            all_devices.push(device.clone());
        }
    }
    let linux_devices: Vec<serde_json::Value> = all_devices
        .iter()
        .map(|device| {
            serde_json::json!({
                "path": device.path, "type": device.kind,
                "major": device.major, "minor": device.minor,
                "fileMode": device.file_mode, "uid": device.uid, "gid": device.gid
            })
        })
        .collect();
    let mut device_rules = vec![serde_json::json!({"allow": false, "access": "rwm"})];
    for device in &all_devices {
        device_rules.push(serde_json::json!({
            "allow": true, "type": device.kind,
            "major": device.major, "minor": device.minor, "access": "rwm"
        }));
    }
    let mut capabilities: Vec<String> = CAPABILITIES.iter().map(|c| c.to_string()).collect();
    for capability in spec.cap_add {
        if let Some(name) = roddare_sdk::canonical_capability(capability)
            && !capabilities.contains(&name)
        {
            capabilities.push(name);
        }
    }
    let shm_size = spec
        .shm_size
        .and_then(roddare_sdk::parse_size)
        .map(|bytes| format!("size={bytes}"))
        .unwrap_or_else(|| "size=65536k".to_string());
    let mut mounts = serde_json::json!([
            {"destination": "/proc", "type": "proc", "source": "proc"},
            {"destination": "/dev", "type": "tmpfs", "source": "tmpfs",
             "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]},
            {"destination": "/dev/pts", "type": "devpts", "source": "devpts",
             "options": ["nosuid", "noexec", "newinstance", "ptmxmode=0666", "mode=0620", "gid=5"]},
            {"destination": "/dev/shm", "type": "tmpfs", "source": "shm",
             "options": ["nosuid", "noexec", "nodev", "mode=1777", shm_size]},
            {"destination": "/sys", "type": "sysfs", "source": "sysfs",
             "options": ["nosuid", "noexec", "nodev", "ro"]},
            {"destination": "/etc/resolv.conf", "type": "bind",
             "source": resolv_conf.to_string_lossy(),
             "options": ["rbind", "rprivate"]},
            {"destination": "/etc/hosts", "type": "bind",
             "source": hosts.to_string_lossy(),
             "options": ["rbind", "rprivate"]}
    ]);
    let mounts = mounts.as_array_mut().expect("a JSON array");
    // A nested device path such as /dev/snd/controlC0 needs its parent
    // directory to exist inside the fresh /dev tmpfs before the bind mount.
    let existing_destinations: Vec<String> = mounts
        .iter()
        .filter_map(|m| m["destination"].as_str().map(str::to_string))
        .collect();
    for parent in device_parent_dirs(all_devices.iter().map(|d| d.path.as_str())) {
        if existing_destinations.iter().any(|dest| dest == &parent) {
            continue;
        }
        mounts.push(serde_json::json!({
            "destination": parent, "type": "tmpfs", "source": "tmpfs",
            "options": ["nosuid", "strictatime", "mode=755", "size=65536k"]
        }));
    }
    // The standard device nodes the host already has: an empty /dev tmpfs
    // breaks every image that redirects to /dev/null or reads /dev/urandom, and
    // a tun device needs /dev/net/tun to exist. Declared host devices are
    // bind-mounted at the same path, read-write.
    for device in &all_devices {
        mounts.push(serde_json::json!({
            "destination": device.path, "type": "bind",
            "source": device.source.to_string_lossy(),
            "options": ["rbind", "rprivate", "rw", "nosuid", "noexec"]
        }));
    }
    // The Volumes the Service declares (directories, writable) and its Declared
    // Files (single files, read-only): each is a bind mount where the operator
    // asked for it.
    for mount in spec.mounts {
        let options: &[&str] = if mount.read_only {
            &["rbind", "rprivate", "ro"]
        } else {
            &["rbind", "rprivate"]
        };
        mounts.push(serde_json::json!({
            "destination": mount.destination,
            "type": "bind",
            "source": mount.source.to_string_lossy(),
            "options": options
        }));
    }

    let mut rlimits: BTreeMap<String, i64> = BTreeMap::new();
    rlimits.insert("RLIMIT_NOFILE".to_string(), 65536);
    for (name, value) in spec.ulimits {
        if let Some(kind) = roddare_sdk::canonical_rlimit(name) {
            rlimits.insert(kind, *value);
        }
    }
    let rlimits: Vec<serde_json::Value> = rlimits
        .into_iter()
        .map(|(kind, value)| {
            let value = match value {
                -1 => u64::MAX,
                value if value >= 0 => value as u64,
                _ => 0,
            };
            serde_json::json!({"type": kind, "hard": value, "soft": value})
        })
        .collect();
    let mut config = serde_json::json!({
        "ociVersion": "1.0.2",
        "process": {
            "terminal": false,
            "user": {"uid": spec.user.0, "gid": spec.user.1},
            "args": args,
            "env": env,
            "cwd": spec.cwd,
            "capabilities": {
                "bounding": &capabilities,
                "effective": &capabilities,
                "inheritable": &capabilities,
                "permitted": &capabilities
            },
            "rlimits": rlimits
        },
        // The rootfs is an overlay stacked on the shared image store (see
        // `prepare_bundle`), so the container writes to its own layer.
        "root": {"path": "rootfs", "readonly": false},
        "hostname": format!("roddare-{}", spec.service),
        "mounts": mounts,
        "linux": {
            // The network namespace is pre-built by infra::network; runc joins
            // it instead of creating a fresh one, so the veth/addresses survive.
            "namespaces": [
                {"type": "pid"},
                {"type": "network", "path": spec.netns_path.to_string_lossy()},
                {"type": "ipc"},
                {"type": "uts"},
                {"type": "mount"}
            ],
            "devices": linux_devices,
            // The device cgroup denies everything by default, and the nodes
            // above are not added to its allowlist automatically: each one
            // needs its own allow rule or opening it fails with EPERM.
            "resources": {"devices": device_rules},
            "maskedPaths": [
                "/proc/kcore", "/proc/latency_stats", "/proc/timer_list",
                "/proc/sched_debug"
            ],
            "readonlyPaths": ["/proc/asound", "/proc/bus", "/proc/fs",
                             "/proc/irq", "/proc/sys", "/proc/sysrq-trigger"]
        }
    });
    if let Some(signal) = spec.stop_signal {
        config["annotations"] = serde_json::json!({STOP_SIGNAL_ANNOTATION: signal});
    }
    config
}

#[allow(dead_code)]
fn run_runc(args: &[&str], bundle: &Path) -> Result<()> {
    let status = Command::new("runc")
        .args(["--root", RUNC_ROOT])
        .args(args)
        .current_dir(bundle)
        .status()
        .context("spawning runc (is it installed?)")?;
    if !status.success() {
        bail!("`runc {}` exited with {:?}", args.join(" "), status.code());
    }
    Ok(())
}

fn run_runc_quiet(args: &[&str]) -> Result<()> {
    let output = Command::new("runc")
        .args(["--root", RUNC_ROOT])
        .args(args)
        .output()
        .context("spawning runc")?;
    if !output.status.success() {
        bail!(
            "`runc {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_writable_layer_is_kept_until_the_image_is_another_one() {
        let overlay =
            std::env::temp_dir().join(format!("roddare-overlay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&overlay);
        let changed = overlay.join("upper/changed");
        // As an older version left it: a layer, and no word on its image.
        std::fs::create_dir_all(overlay.join("upper")).unwrap();
        std::fs::write(&changed, "").unwrap();

        prepare_overlay(&overlay, "sha256-1").unwrap();
        prepare_overlay(&overlay, "sha256-1").unwrap();
        assert!(changed.exists());

        let (upper, work) = prepare_overlay(&overlay, "sha256-2").unwrap();
        assert!(!changed.exists());
        assert!(upper.is_dir() && work.is_dir());

        std::fs::write(&changed, "").unwrap();
        prepare_overlay(&overlay, "sha256-2").unwrap();
        assert!(changed.exists());
        std::fs::remove_dir_all(&overlay).unwrap();
    }

    static EMPTY_ULIMITS: BTreeMap<String, i64> = BTreeMap::new();

    fn spec<'a>(args: Option<&'a [String]>, env: &'a [(String, String)]) -> ContainerSpec<'a> {
        ContainerSpec {
            service: "web",
            rootfs: Path::new("/store/rootfs"),
            image_id: "store",
            args,
            env,
            user: (65532, 65532),
            cwd: "/config",
            netns_path: Path::new("/run/netns/roddare-web"),
            dns_server: "10.200.0.1",
            ipv4: "10.1.0.5",
            ipv6: Some("fe00:1::5"),
            overlay_dir: Path::new("/var/lib/roddare/instances/web/overlay"),
            mounts: &[],
            devices: &[],
            cap_add: &[],
            shm_size: None,
            ulimits: &EMPTY_ULIMITS,
            stop_signal: None,
        }
    }

    #[test]
    fn spec_joins_the_prebuilt_netns_and_mounts_resolv_conf() {
        let env = [("PORT".to_string(), "80".to_string())];
        let command = vec![
            "nginx".to_string(),
            "-g".to_string(),
            "daemon off;".to_string(),
        ];
        let s = spec(Some(&command), &env);
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );

        let namespaces = config["linux"]["namespaces"].as_array().unwrap();
        let network = namespaces
            .iter()
            .find(|n| n["type"] == "network")
            .expect("network namespace entry");
        assert_eq!(network["path"], "/run/netns/roddare-web");

        let mounts = config["mounts"].as_array().unwrap();
        let resolv = mounts
            .iter()
            .find(|m| m["destination"] == "/etc/resolv.conf")
            .expect("resolv.conf mount");
        assert_eq!(resolv["source"], "/run/roddare/bundles/web/resolv.conf");

        // Declared command wins over the placeholder.
        assert_eq!(config["process"]["args"][0], "nginx");
        // Env from the Service declaration is present.
        let env = config["process"]["env"].as_array().unwrap();
        assert!(env.iter().any(|e| e == "PORT=80"));
        // The caller's user and working directory reach the spec.
        assert_eq!(config["process"]["user"]["uid"], 65532);
        assert_eq!(config["process"]["user"]["gid"], 65532);
        assert_eq!(config["process"]["cwd"], "/config");
    }

    #[test]
    fn spec_gives_the_container_normal_container_capabilities() {
        let env: [(String, String); 0] = [];
        let s = spec(None, &env);
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );
        let capabilities = &config["process"]["capabilities"];
        for set in ["bounding", "effective", "inheritable", "permitted"] {
            let caps = capabilities[set].as_array().unwrap();
            for required in [
                "CAP_NET_BIND_SERVICE",
                "CAP_CHOWN",
                "CAP_SETUID",
                "CAP_SETGID",
            ] {
                assert!(
                    caps.iter().any(|c| c == required),
                    "{set} is missing {required}"
                );
            }
        }
    }

    #[test]
    fn spec_adds_declared_capabilities_to_every_capability_set() {
        let env: [(String, String); 0] = [];
        let cap_add = ["SYS_ADMIN".to_string(), "CAP_NET_ADMIN".to_string()];
        let s = ContainerSpec {
            cap_add: &cap_add,
            ..spec(None, &env)
        };
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );
        let capabilities = &config["process"]["capabilities"];
        for set in ["bounding", "effective", "inheritable", "permitted"] {
            let caps = capabilities[set].as_array().unwrap();
            for required in ["CAP_SYS_ADMIN", "CAP_NET_ADMIN", "CAP_CHOWN"] {
                assert!(
                    caps.iter().any(|c| c == required),
                    "{set} is missing {required}"
                );
            }
            // Defaults that are already present are not duplicated.
            assert_eq!(
                caps.iter().filter(|c| *c == "CAP_CHOWN").count(),
                1,
                "{set} duplicates CAP_CHOWN"
            );
        }
    }

    #[test]
    fn spec_gives_the_container_a_writable_root_and_a_usable_filesystem() {
        let env: [(String, String); 0] = [];
        let s = spec(None, &env);
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );
        // The rootfs is an overlay: the container may write to its own layer.
        assert_eq!(config["root"]["readonly"], false);
        // A network service needs more than 1024 open files.
        assert_eq!(config["process"]["rlimits"][0]["hard"], 65536);
        assert_eq!(config["process"]["rlimits"][0]["soft"], 65536);

        let mounts = config["mounts"].as_array().unwrap();
        let mount = |destination: &str| {
            mounts
                .iter()
                .find(|m| m["destination"] == destination)
                .unwrap_or_else(|| panic!("no mount at {destination}"))
        };
        // An empty /dev tmpfs breaks every image that uses /dev/null or
        // /dev/urandom, and Services that open a tun device need /dev/net/tun:
        // the standard nodes are there, plus pts and shm.
        for device in [
            "/dev/null",
            "/dev/net/tun",
            "/dev/zero",
            "/dev/full",
            "/dev/random",
            "/dev/urandom",
            "/dev/tty",
        ] {
            assert_eq!(mount(device)["type"], "bind");
            assert_eq!(mount(device)["source"], device);
            assert!(
                config["linux"]["devices"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|d| d["path"] == device),
                "linux.devices is missing {device}"
            );
        }
        let tun = config["linux"]["devices"]
            .as_array()
            .unwrap()
            .iter()
            .find(|d| d["path"] == "/dev/net/tun")
            .unwrap();
        assert_eq!(tun["type"], "c");
        assert_eq!(tun["major"], 10);
        assert_eq!(tun["minor"], 200);
        // The deny-all device cgroup needs an explicit allow per node, or
        // runc cannot even reopen /dev/null while starting the container.
        let rules = config["linux"]["resources"]["devices"].as_array().unwrap();
        assert_eq!(rules[0]["allow"], false);
        for (path, major, minor) in DEVICES {
            assert!(
                rules.iter().any(|r| r["allow"] == true
                    && r["type"] == "c"
                    && r["major"] == major
                    && r["minor"] == minor
                    && r["access"] == "rwm"),
                "no device cgroup allow rule for {path} ({major}:{minor})"
            );
        }
        assert_eq!(mount("/dev/pts")["type"], "devpts");
        assert_eq!(mount("/dev/shm")["type"], "tmpfs");
        // /sys is readable but not writable.
        assert_eq!(mount("/sys")["type"], "sysfs");
        assert!(
            mount("/sys")["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "ro")
        );
        // /etc/hosts is roddare's, like resolv.conf.
        assert_eq!(
            mount("/etc/hosts")["source"],
            "/run/roddare/bundles/web/hosts"
        );
    }

    #[test]
    fn spec_uses_the_declared_shm_size_and_ulimits() {
        let env: [(String, String); 0] = [];
        let ulimits = BTreeMap::from([("memlock".to_string(), -1), ("nofile".to_string(), 1024)]);
        let s = ContainerSpec {
            shm_size: Some("2g"),
            ulimits: &ulimits,
            ..spec(None, &env)
        };
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );
        let mounts = config["mounts"].as_array().unwrap();
        let shm = mounts
            .iter()
            .find(|m| m["destination"] == "/dev/shm")
            .unwrap();
        assert!(
            shm["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == &format!("size={}", 2u64 * 1024 * 1024 * 1024))
        );

        let rlimits = config["process"]["rlimits"].as_array().unwrap();
        let limit = |kind: &str| {
            rlimits
                .iter()
                .find(|r| r["type"] == kind)
                .unwrap_or_else(|| panic!("no rlimit {kind}"))
        };
        assert_eq!(limit("RLIMIT_MEMLOCK")["soft"], u64::MAX);
        assert_eq!(limit("RLIMIT_MEMLOCK")["hard"], u64::MAX);
        assert_eq!(limit("RLIMIT_NOFILE")["soft"], 1024);
        assert_eq!(limit("RLIMIT_NOFILE")["hard"], 1024);
        // The default NOFILE is replaced, not duplicated.
        assert_eq!(
            rlimits
                .iter()
                .filter(|r| r["type"] == "RLIMIT_NOFILE")
                .count(),
            1
        );
    }

    #[test]
    fn spec_mounts_the_declared_volumes_at_their_paths() {
        let env: [(String, String); 0] = [];
        let mounts = [BindMount {
            source: PathBuf::from("/var/lib/roddare/volumes/data"),
            destination: "/config".to_string(),
            read_only: false,
        }];
        let s = ContainerSpec {
            mounts: &mounts,
            ..spec(None, &env)
        };
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );
        let mounts = config["mounts"].as_array().unwrap();
        let volume = mounts
            .iter()
            .find(|m| m["destination"] == "/config")
            .expect("volume mount");
        assert_eq!(volume["type"], "bind");
        assert_eq!(volume["source"], "/var/lib/roddare/volumes/data");
        // A Volume stays writable: the Instance's data lives there.
        assert!(
            !volume["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "ro")
        );
    }

    #[test]
    fn spec_mounts_a_declared_file_read_only() {
        let env: [(String, String); 0] = [];
        let mounts = [BindMount {
            source: PathBuf::from("/var/lib/roddare/instances/web/files/0"),
            destination: "/etc/app/config.yaml".to_string(),
            read_only: true,
        }];
        let s = ContainerSpec {
            mounts: &mounts,
            ..spec(None, &env)
        };
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );
        let mounts = config["mounts"].as_array().unwrap();
        let file = mounts
            .iter()
            .find(|m| m["destination"] == "/etc/app/config.yaml")
            .expect("declared file mount");
        assert_eq!(file["type"], "bind");
        assert_eq!(file["source"], "/var/lib/roddare/instances/web/files/0");
        assert!(
            file["options"]
                .as_array()
                .unwrap()
                .iter()
                .any(|o| o == "ro")
        );
    }

    #[test]
    fn spec_mounts_declared_host_devices_with_their_oci_entries_and_cgroup_rules() {
        let env: [(String, String); 0] = [];
        let devices = [
            HostDevice {
                path: "/dev/video0".to_string(),
                source: PathBuf::from("/dev/video0"),
                kind: "c",
                major: 81,
                minor: 0,
                file_mode: 0o660,
                uid: 0,
                gid: 44,
            },
            HostDevice {
                path: "/dev/snd/controlC0".to_string(),
                source: PathBuf::from("/dev/snd/controlC0"),
                kind: "c",
                major: 116,
                minor: 0,
                file_mode: 0o660,
                uid: 0,
                gid: 29,
            },
        ];
        let s = ContainerSpec {
            devices: &devices,
            ..spec(None, &env)
        };
        let config = generate_spec(
            &s,
            Path::new("/run/roddare/bundles/web/resolv.conf"),
            Path::new("/run/roddare/bundles/web/hosts"),
        );

        let mounts = config["mounts"].as_array().unwrap();
        let mount = |destination: &str| {
            mounts
                .iter()
                .find(|m| m["destination"] == destination)
                .unwrap_or_else(|| panic!("no mount at {destination}"))
        };
        let video = mount("/dev/video0");
        assert_eq!(video["type"], "bind");
        assert_eq!(video["source"], "/dev/video0");
        let options = video["options"].as_array().unwrap();
        for required in ["rbind", "rprivate", "rw", "nosuid", "noexec"] {
            assert!(options.iter().any(|o| o == required), "{required} missing");
        }
        // Nested device paths get their parent directory inside /dev.
        assert_eq!(mount("/dev/snd")["type"], "tmpfs");
        assert_eq!(mount("/dev/snd/controlC0")["type"], "bind");

        let linux_devices = config["linux"]["devices"].as_array().unwrap();
        let video_entry = linux_devices
            .iter()
            .find(|d| d["path"] == "/dev/video0")
            .expect("linux.devices entry for /dev/video0");
        assert_eq!(video_entry["type"], "c");
        assert_eq!(video_entry["major"], 81);
        assert_eq!(video_entry["minor"], 0);
        assert_eq!(video_entry["fileMode"], 0o660);
        assert_eq!(video_entry["uid"], 0);
        assert_eq!(video_entry["gid"], 44);

        let rules = config["linux"]["resources"]["devices"].as_array().unwrap();
        assert_eq!(rules[0]["allow"], false);
        assert!(rules.iter().any(|r| r["allow"] == true
            && r["type"] == "c"
            && r["major"] == 81
            && r["minor"] == 0
            && r["access"] == "rwm"));
    }

    #[cfg(unix)]
    #[test]
    fn host_devices_are_resolved_through_symlinks_and_must_be_device_nodes() {
        use std::os::unix::fs::{MetadataExt, symlink};

        // The numbers belong to the host: Linux and macOS number /dev/null
        // differently, so read them here rather than naming them.
        let rdev = std::fs::metadata("/dev/null").unwrap().rdev();
        let numbers = (
            libc::major(rdev as libc::dev_t) as u64,
            libc::minor(rdev as libc::dev_t) as u64,
        );

        let null = resolve_device("/dev/null").unwrap();
        assert_eq!(null.path, "/dev/null");
        assert_eq!(null.source, PathBuf::from("/dev/null"));
        assert_eq!(null.kind, "c");
        assert_eq!((null.major, null.minor), numbers);

        let dir = std::env::temp_dir().join(format!("roddare-device-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("null-link");
        symlink("/dev/null", &link).unwrap();
        let resolved = resolve_device(link.to_str().unwrap()).unwrap();
        assert_eq!(resolved.path, link.to_str().unwrap());
        assert_eq!(resolved.source, PathBuf::from("/dev/null"));
        assert_eq!((resolved.major, resolved.minor), numbers);

        let regular = dir.join("regular");
        std::fs::write(&regular, "x").unwrap();
        let err = resolve_device(regular.to_str().unwrap()).unwrap_err();
        assert!(
            err.to_string().contains("not a character or block device"),
            "{err}"
        );

        let missing = dir.join("missing");
        let err = resolve_device(missing.to_str().unwrap()).unwrap_err();
        assert!(err.to_string().contains("does not exist"), "{err}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn spec_without_command_uses_a_placeholder_that_stays_alive() {
        // A container with no command must not exit instantly (the Keeper would
        // read it as a crash and restart-loop); the placeholder sleeps.
        let env: [(String, String); 0] = [];
        let s = spec(None, &env);
        let config = generate_spec(&s, Path::new("/x/resolv.conf"), Path::new("/x/hosts"));
        let args = config["process"]["args"].as_array().unwrap();
        assert!(
            args.iter()
                .any(|a| a.as_str().is_some_and(|s| s.contains("sleep")))
        );
    }

    // state() shells out to runc and is exercised end-to-end on the target
    // Machines (see scripts/e2e.py); unit-testing it here would only test that
    // this dev machine happens to have runc installed.

    #[test]
    fn runc_list_reading_null_means_no_containers() {
        // runc prints `null` for an empty list, which is not an empty array.
        assert!(parse_list(b"null").unwrap().is_empty());
        assert!(parse_list(b"[]").unwrap().is_empty());
        assert_eq!(
            parse_list(br#"[{"id":"web","status":"running"}]"#)
                .unwrap()
                .len(),
            1
        );
        assert!(parse_list(b"not json").is_err());
    }
}
