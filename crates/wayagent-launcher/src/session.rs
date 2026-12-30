use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use rand::Rng;
use tracing::{debug, info, warn};

use crate::env::{build_session_env, ensure_gtk_settings, SessionEnvConfig};

#[derive(Debug, Clone)]
pub struct SessionOptions {
    pub runtime_dir: Option<PathBuf>,
    pub profile_dir: Option<PathBuf>,
    pub wayland_display: String,
    pub enable_xwayland: bool,
    pub start_atspi: bool,
}

impl Default for SessionOptions {
    fn default() -> Self {
        Self {
            runtime_dir: None,
            profile_dir: None,
            wayland_display: "wayagent-0".into(),
            enable_xwayland: false,
            start_atspi: true,
        }
    }
}

pub struct IsolatedSession {
    pub env_config: SessionEnvConfig,
    runtime_dir_owned: bool,
    dbus_child: Option<Child>,
    atspi_child: Option<Child>,
    registryd_child: Option<Child>,
}

impl IsolatedSession {
    pub async fn start(opts: SessionOptions) -> Result<Self> {
        let (runtime_dir, runtime_dir_owned) = prepare_runtime_dir(opts.runtime_dir)?;

        let (xdg_config_home, xdg_data_home) = match opts.profile_dir {
            Some(ref profile) => (profile.join("config"), profile.join("data")),
            None => (runtime_dir.join("config"), runtime_dir.join("data")),
        };
        fs::create_dir_all(&xdg_config_home)?;
        fs::create_dir_all(&xdg_data_home)?;
        ensure_gtk_settings(&xdg_config_home)?;

        // 1. Spawn private dbus-daemon
        let (dbus_child, dbus_address) = spawn_private_dbus(&runtime_dir)?;
        info!(address = %dbus_address, "started private dbus-daemon");

        let mut session = Self {
            env_config: SessionEnvConfig {
                xdg_runtime_dir: runtime_dir.clone(),
                xdg_config_home,
                xdg_data_home,
                wayland_display: opts.wayland_display,
                dbus_session_bus_address: dbus_address.clone(),
                at_spi_bus_address: None,
                x11_display: None,
            },
            runtime_dir_owned,
            dbus_child: Some(dbus_child),
            atspi_child: None,
            registryd_child: None,
        };

        // Verify D-Bus reachability via zbus
        let conn = zbus::connection::Builder::address(dbus_address.as_str())?
            .build()
            .await
            .context("connect to private session D-Bus")?;
        let bus_proxy = zbus::fdo::DBusProxy::new(&conn).await?;
        let _id = bus_proxy.get_id().await.context("ping private D-Bus")?;
        debug!("verified private session D-Bus reachability");

        // 2. Spawn private at-spi-bus-launcher if requested and installed
        if opts.start_atspi {
            if let Some(launcher_bin) = find_at_spi_launcher() {
                let atspi_child = spawn_at_spi(&launcher_bin, &session.env_config)?;
                session.atspi_child = Some(atspi_child);

                // Wait for org.a11y.Bus on the private session bus
                match wait_for_atspi_address(&conn).await {
                    Ok(addr) => {
                        info!(atspi_address = %addr, "private AT-SPI2 bus ready");
                        session.env_config.at_spi_bus_address = Some(addr);
                        // Enable accessibility status properties on org.a11y.Status
                        if let Err(e) = enable_a11y_status(&conn).await {
                            warn!(error = %e, "could not set org.a11y.Status properties");
                        }
                        // D-Bus activation of org.a11y.atspi.Registry relies on a systemd
                        // user unit; where that is unavailable (containers, minimal installs)
                        // every app silently fails to register and the a11y tree stays empty.
                        // Spawn the registry daemon ourselves on the private session bus.
                        match find_at_spi_registryd() {
                            Some(bin) => match spawn_registryd(&bin, &session.env_config) {
                                Ok(child) => {
                                    info!(bin = %bin.display(), "spawned private at-spi2-registryd");
                                    session.registryd_child = Some(child);
                                }
                                Err(e) => warn!(error = %e, "failed to spawn at-spi2-registryd"),
                            },
                            None => warn!(
                                "at-spi2-registryd binary not found; relying on D-Bus activation"
                            ),
                        }
                    }
                    Err(e) => {
                        warn!(error = %e, "at-spi-bus-launcher did not advertise org.a11y.Bus in time");
                    }
                }
            } else {
                warn!("at-spi-bus-launcher binary not found; AT-SPI2 bridge will be unavailable");
            }
        }

        Ok(session)
    }

    pub fn env_map(&self) -> std::collections::BTreeMap<String, String> {
        build_session_env(&self.env_config)
    }

    pub fn wayagent_socket_path(&self) -> PathBuf {
        self.env_config.xdg_runtime_dir.join("wayagent.sock")
    }

    pub fn shutdown(&mut self) {
        if let Some(mut child) = self.registryd_child.take() {
            terminate_process_group(&mut child);
        }
        if let Some(mut child) = self.atspi_child.take() {
            terminate_process_group(&mut child);
        }
        if let Some(mut child) = self.dbus_child.take() {
            terminate_process_group(&mut child);
        }
        // D-Bus activated helpers such as dconf-service detach from our process
        // group (reparenting to systemd --user on the host), so killing the bus
        // process group alone is not a guarantee. Reap any stragglers that still
        // carry this private session's bus address in their environment.
        let mut markers = vec![format!(
            "DBUS_SESSION_BUS_ADDRESS={}",
            self.env_config.dbus_session_bus_address
        )];
        if let Some(addr) = &self.env_config.at_spi_bus_address {
            markers.push(format!("AT_SPI_BUS_ADDRESS={addr}"));
        }
        terminate_session_clients(&markers);
        if self.runtime_dir_owned {
            let _ = fs::remove_dir_all(&self.env_config.xdg_runtime_dir);
        }
    }
}

impl Drop for IsolatedSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Set on the private bus, and so inherited by the services it activates. The
/// orphan sweep only ever signals processes that carry it.
const SESSION_MARKER: &str = "WAYAGENT_PRIVATE_SESSION";

fn spawn_private_dbus(runtime_dir: &Path) -> Result<(Child, String)> {
    let mut cmd = Command::new("dbus-daemon");
    cmd.args([
        "--session",
        "--nofork",
        "--nopidfile",
        "--print-address=1",
    ])
    .env("XDG_RUNTIME_DIR", runtime_dir)
    .env(SESSION_MARKER, "1")
    .env_remove("DBUS_SESSION_BUS_ADDRESS")
    .env_remove("DISPLAY")
    .env_remove("WAYLAND_DISPLAY")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    // If the owner dies abruptly (even during startup), SIGKILL guarantees the
    // private bus cannot outlive the session. Client helpers exit when the bus
    // socket closes.
    configure_child_pdeathsig_with_signal(&mut cmd, libc::SIGKILL);

    let mut child = cmd.spawn().context("spawn dbus-daemon")?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow!("missing dbus-daemon stdout"))?;

    // Wait up to 5s for dbus-daemon to write its address so startup cannot block forever.
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut pfd = libc::pollfd {
            fd: stdout.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pfd, 1, 5000) };
        if ready <= 0 {
            terminate_process_group(&mut child);
            return Err(anyhow!(
                "timed out waiting for DBUS_SESSION_BUS_ADDRESS from dbus-daemon"
            ));
        }
    }

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    if let Err(e) = reader.read_line(&mut line) {
        terminate_process_group(&mut child);
        return Err(e).context("read DBUS_SESSION_BUS_ADDRESS from dbus-daemon");
    }
    let addr = line.trim().to_string();
    if addr.is_empty() {
        terminate_process_group(&mut child);
        return Err(anyhow!("dbus-daemon printed empty address"));
    }
    Ok((child, addr))
}

fn find_at_spi_launcher() -> Option<PathBuf> {
    let candidates = [
        "/usr/libexec/at-spi-bus-launcher",
        "/usr/lib/at-spi2-core/at-spi-bus-launcher",
        "/usr/lib/at-spi-bus-launcher",
    ];
    for path in candidates {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn spawn_at_spi(launcher_bin: &Path, cfg: &SessionEnvConfig) -> Result<Child> {
    let mut cmd = Command::new(launcher_bin);
    cmd.arg("--launch-immediately")
        .env("XDG_RUNTIME_DIR", &cfg.xdg_runtime_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", &cfg.dbus_session_bus_address)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("AT_SPI_BUS_ADDRESS")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    configure_child_pdeathsig_with_signal(&mut cmd, libc::SIGKILL);
    cmd.spawn().context("spawn at-spi-bus-launcher")
}

fn find_at_spi_registryd() -> Option<PathBuf> {
    let candidates = [
        "/usr/libexec/at-spi2-registryd",
        "/usr/lib/at-spi2-core/at-spi2-registryd",
        "/usr/lib/at-spi2-registryd",
    ];
    for path in candidates {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

fn spawn_registryd(bin: &Path, cfg: &SessionEnvConfig) -> Result<Child> {
    let mut cmd = Command::new(bin);
    cmd.env("XDG_RUNTIME_DIR", &cfg.xdg_runtime_dir)
        .env("DBUS_SESSION_BUS_ADDRESS", &cfg.dbus_session_bus_address)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(addr) = &cfg.at_spi_bus_address {
        cmd.env("AT_SPI_BUS_ADDRESS", addr);
    }

    configure_child_pdeathsig_with_signal(&mut cmd, libc::SIGKILL);
    cmd.spawn().context("spawn at-spi2-registryd")
}

async fn wait_for_atspi_address(conn: &zbus::Connection) -> Result<String> {
    for _ in 0..40 {
        let reply = conn
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.a11y.Bus"),
                "GetAddress",
                &(),
            )
            .await;
        if let Ok(msg) = reply {
            if let Ok(addr) = msg.body().deserialize::<String>() {
                if !addr.is_empty() {
                    return Ok(addr);
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Err(anyhow!("timed out waiting for org.a11y.Bus.GetAddress"))
}

async fn enable_a11y_status(conn: &zbus::Connection) -> Result<()> {
    for prop in ["IsEnabled", "ScreenReaderEnabled"] {
        let _ = conn
            .call_method(
                Some("org.a11y.Bus"),
                "/org/a11y/bus",
                Some("org.freedesktop.DBus.Properties"),
                "Set",
                &("org.a11y.Status", prop, zbus::zvariant::Value::from(true)),
            )
            .await;
    }
    Ok(())
}

/// Create/validate a private 0700 runtime directory without following symlinks or
/// accepting directories owned by another user.
pub fn prepare_runtime_dir(explicit: Option<PathBuf>) -> Result<(PathBuf, bool)> {
    match explicit {
        Some(dir) => {
            if let Ok(meta) = fs::symlink_metadata(&dir) {
                if meta.file_type().is_symlink() {
                    return Err(anyhow!(
                        "refusing to use symlinked runtime dir {}",
                        dir.display()
                    ));
                }
                if !meta.is_dir() {
                    return Err(anyhow!(
                        "runtime dir path is not a directory: {}",
                        dir.display()
                    ));
                }
            } else {
                fs::DirBuilder::new()
                    .recursive(true)
                    .mode(0o700)
                    .create(&dir)
                    .with_context(|| format!("create runtime dir {}", dir.display()))?;
            }
            verify_and_chmod_dir_nofollow(&dir)?;
            Ok((dir, false))
        }
        None => {
            for _ in 0..16 {
                let suffix: u64 = rand::rng().random();
                let dir = PathBuf::from(format!("/tmp/wayagent-{suffix:016x}"));
                match fs::DirBuilder::new().mode(0o700).create(&dir) {
                    Ok(()) => {
                        verify_and_chmod_dir_nofollow(&dir)?;
                        return Ok((dir, true));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => {
                        return Err(e)
                            .with_context(|| format!("create runtime dir {}", dir.display()))
                    }
                }
            }
            Err(anyhow!("failed to allocate unique runtime dir after retries"))
        }
    }
}

#[cfg(unix)]
fn verify_and_chmod_dir_nofollow(dir: &Path) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let cpath = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| anyhow!("runtime dir contains NUL byte: {}", dir.display()))?;
    let fd = unsafe {
        libc::open(
            cpath.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        let err = std::io::Error::last_os_error();
        return Err(anyhow!(
            "open runtime dir {} (O_NOFOLLOW|O_DIRECTORY): {err}",
            dir.display()
        ));
    }

    let res = (|| -> Result<()> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            return Err(std::io::Error::last_os_error()).context("fstat runtime dir");
        }
        if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
            return Err(anyhow!("runtime dir is not a directory: {}", dir.display()));
        }
        let euid = unsafe { libc::geteuid() };
        if st.st_uid != euid {
            return Err(anyhow!(
                "runtime dir {} owned by uid {} (expected {})",
                dir.display(),
                st.st_uid,
                euid
            ));
        }
        if unsafe { libc::fchmod(fd, 0o700) } != 0 {
            return Err(std::io::Error::last_os_error()).context("fchmod runtime dir 0700");
        }
        Ok(())
    })();

    unsafe {
        libc::close(fd);
    }
    res
}

#[cfg(target_os = "linux")]
pub fn configure_child_pdeathsig(cmd: &mut Command) {
    configure_child_pdeathsig_with_signal(cmd, libc::SIGTERM);
}

/// Like [`configure_child_pdeathsig`], but lets session infrastructure choose a
/// stronger parent-death signal (SIGKILL for private buses/helpers that must not
/// outlive the session).
#[cfg(target_os = "linux")]
pub fn configure_child_pdeathsig_with_signal(cmd: &mut Command, sig: libc::c_int) {
    use std::os::unix::process::CommandExt;
    let parent_pid = unsafe { libc::getpid() };
    unsafe {
        cmd.pre_exec(move || {
            // Put child in its own process group so we can kill the entire tree cleanly.
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Ask kernel to signal this child if the parent dies unexpectedly.
            if libc::prctl(libc::PR_SET_PDEATHSIG, sig) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Guard against the fork-to-prctl parent-death race.
            if libc::getppid() != parent_pid {
                libc::raise(sig);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "parent exited before exec",
                ));
            }
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub fn configure_child_pdeathsig(_cmd: &mut Command) {}

#[cfg(not(target_os = "linux"))]
pub fn configure_child_pdeathsig_with_signal(_cmd: &mut Command, _sig: i32) {}

/// Terminate any leftover processes whose environment still points at one of the
/// private session buses. D-Bus activated helpers (notably dconf-service) can
/// double-fork/setsid and escape both our process group and our child tree.
#[cfg(target_os = "linux")]
fn terminate_session_clients(env_markers: &[String]) {
    if env_markers.is_empty() {
        return;
    }
    let self_pid = std::process::id() as libc::pid_t;
    let parent_pid = unsafe { libc::getppid() };
    let mut pids: Vec<libc::pid_t> = Vec::new();
    if let Ok(entries) = fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<libc::pid_t>().ok())
            else {
                continue;
            };
            if pid <= 1 || pid == self_pid || pid == parent_pid {
                continue;
            }
            let Ok(environ) = fs::read(entry.path().join("environ")) else {
                continue;
            };
            let matches = environ.split(|byte| *byte == 0).any(|entry| {
                std::str::from_utf8(entry)
                    .map(|kv| env_markers.iter().any(|marker| marker == kv))
                    .unwrap_or(false)
            });
            if matches {
                pids.push(pid);
            }
        }
    }
    if pids.is_empty() {
        return;
    }
    for pid in &pids {
        unsafe {
            libc::kill(*pid, libc::SIGTERM);
        }
    }
    for _ in 0..20 {
        if pids.iter().all(|pid| !process_is_alive(*pid)) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    for pid in &pids {
        unsafe {
            libc::kill(*pid, libc::SIGKILL);
        }
    }
}

/// A zombie still answers `kill(pid, 0)` with success but holds no resources.
#[cfg(target_os = "linux")]
fn process_is_alive(pid: libc::pid_t) -> bool {
    if unsafe { libc::kill(pid, 0) } != 0 {
        return false;
    }
    match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .map(|state| state != "Z")
            .unwrap_or(false),
        Err(_) => false,
    }
}

#[cfg(not(target_os = "linux"))]
fn terminate_session_clients(_env_markers: &[String]) {}

/// Terminate a process group (`-pgid`) with SIGTERM, waiting until both the direct child
/// (if provided) and all descendants in the process group have exited, escalating to SIGKILL
/// after a grace period.
pub fn terminate_process_group_pid(pgid: u32, mut child: Option<&mut Child>) {
    #[cfg(target_os = "linux")]
    {
        let pgid = pgid as libc::pid_t;
        if pgid <= 0 {
            return;
        }
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGTERM);
        }
        let mut child_reaped = child.is_none();
        for _ in 0..20 {
            if !child_reaped {
                if let Some(ref mut c) = child {
                    if let Ok(Some(_)) = c.try_wait() {
                        child_reaped = true;
                    }
                }
            }
            let group_alive = unsafe {
                if libc::kill(-pgid, 0) == 0 {
                    true
                } else {
                    std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
                }
            };
            if child_reaped && !group_alive {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        unsafe {
            let _ = libc::kill(-pgid, libc::SIGKILL);
        }
        if !child_reaped {
            if let Some(c) = child {
                let _ = c.wait();
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pgid;
        if let Some(c) = child {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

pub fn terminate_process_group(child: &mut Child) {
    let pid = child.id();
    terminate_process_group_pid(pid, Some(child));
}

/// Terminate a direct child gracefully: SIGTERM first, wait up to `grace` for
/// it to exit on its own, then escalate to SIGKILL and reap.
///
/// Only the child PID is signaled (never its process group): test harnesses
/// spawn `wayagentd` inside their own process group, and `wayagentd`'s SIGTERM
/// handler tears down its isolated session (private bus, AT-SPI launcher,
/// registryd, and their D-Bus-activated services) via `IsolatedSession::shutdown`.
///
/// This must be preferred over an instant `Child::kill()` (SIGKILL): on
/// SIGKILL the destructor never runs, and the PR_SET_PDEATHSIG safety net is
/// unreliable — on SELinux-enforcing systems the exec of `dbus-daemon`
/// transitions to the dbusd_t domain and the kernel clears `pdeath_signal` on
/// such LSM-unsafe execs, so the orphaned bus and its activated services
/// (e.g. dconf-service) survive and reparent to the user's systemd --user.
pub fn terminate_child_gracefully(child: &mut Child, grace: Duration) {
    #[cfg(target_os = "linux")]
    {
        let pid = child.id() as libc::pid_t;
        unsafe {
            let _ = libc::kill(pid, libc::SIGTERM);
        }
        let deadline = std::time::Instant::now() + grace;
        loop {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => {}
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = grace;
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(target_os = "linux")]
fn bus_is_orphaned(ppid: u32, parent_cmdline: std::io::Result<Vec<u8>>) -> bool {
    match parent_cmdline {
        // The parent is outside this PID namespace: nothing is known about it.
        _ if ppid == 0 => false,
        Ok(cmd) => !String::from_utf8_lossy(&cmd).contains("wayagent"),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

/// `wayagent-` plus the 16 hex digits that `prepare_runtime_dir` generates.
#[cfg(target_os = "linux")]
fn is_generated_runtime_dir(name: &str) -> bool {
    name.strip_prefix("wayagent-")
        .is_some_and(|id| id.len() == 16 && id.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// Result of [`sweep_orphaned_sessions`].
#[derive(Debug, Default)]
pub struct SweepReport {
    pub orphaned_buses: usize,
    pub groups_killed: usize,
    pub processes_killed: usize,
    pub stale_dirs_removed: usize,
}

/// Sweep up orphaned isolated-session processes left behind when a
/// `wayagentd`/`wayagent-launcher` parent was SIGKILLed.
///
/// Background: each isolated session spawns a private `dbus-daemon` (exact
/// argv `dbus-daemon --session --nofork --nopidfile --print-address=1`) in its
/// own process group, plus D-Bus-activated services (dconf-service, at-spi)
/// in the same group. When the parent is SIGKILLed, `Drop` never runs and the
/// PR_SET_PDEATHSIG net is unreliable (see [`terminate_child_gracefully`]), so
/// the whole group is reparented to the user's systemd --user and leaks.
///
/// Safety rules:
/// - Only processes that carry [`SESSION_MARKER`] in their environment are
///   considered, so other programs' private buses are never touched.
/// - Only the leader of a process group counts as a bus: `dbus-daemon` forks for
///   every service it activates, and that fork has the same argv and environment.
/// - A private bus is orphaned only when its parent is known not to be a
///   wayagent process. PID 1 gets no special treatment: in a container
///   `wayagentd` itself is PID 1.
/// - Activated services (dconf-service, at-spi*) are only killed when their
///   process-group leader is dead.
/// - The caller's own process group is never signaled.
///
/// Also removes runtime directories that wayagent generated itself
/// (`/tmp/wayagent-<16 hex digits>`), older than 5 minutes, whose socket
/// refuses connections. Directories named by the user are kept: they can hold
/// application profiles.
#[cfg(target_os = "linux")]
pub fn sweep_orphaned_sessions() -> SweepReport {
    use std::collections::BTreeSet;
    use std::os::unix::net::UnixStream;

    let mut report = SweepReport::default();
    let self_pgrp = unsafe { libc::getpgrp() } as u32;

    struct ProcInfo {
        pid: u32,
        ppid: u32,
        pgrp: u32,
        argv: Vec<String>,
    }

    fn read_proc(pid: u32) -> Option<ProcInfo> {
        let base = format!("/proc/{pid}");
        let cmdline = std::fs::read(format!("{base}/cmdline")).ok()?;
        let argv: Vec<String> = cmdline
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect();
        if argv.is_empty() {
            return None;
        }
        let stat = std::fs::read_to_string(format!("{base}/stat")).ok()?;
        // comm (field 2) may contain spaces/parens; fields after the last ')' are
        // state ppid pgrp ...
        let rparen = stat.rfind(')')?;
        let fields: Vec<&str> = stat[rparen + 1..].split_whitespace().collect();
        let ppid = fields.get(1)?.parse().ok()?;
        let pgrp = fields.get(2)?.parse().ok()?;
        Some(ProcInfo {
            pid,
            ppid,
            pgrp,
            argv,
        })
    }

    fn is_wayagent_bus(argv: &[String]) -> bool {
        argv.len() == 5
            && argv[0].ends_with("dbus-daemon")
            && argv[1] == "--session"
            && argv[2] == "--nofork"
            && argv[3] == "--nopidfile"
            && argv[4] == "--print-address=1"
    }

    fn has_session_marker(pid: u32) -> bool {
        let marker = format!("{SESSION_MARKER}=1");
        std::fs::read(format!("/proc/{pid}/environ"))
            .is_ok_and(|env| env.split(|&b| b == 0).any(|kv| kv == marker.as_bytes()))
    }

    let mut procs: Vec<ProcInfo> = Vec::new();
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            if let Some(info) = read_proc(pid) {
                procs.push(info);
            }
        }
    }

    let mut kill_groups: BTreeSet<u32> = BTreeSet::new();

    // Pass 1: orphaned private buses (parent dead or not a wayagent process).
    for p in &procs {
        // While it starts a service, the bus runs a fork of itself with the same command
        // line. The parent of that is the bus, which says nothing about the session.
        if p.pid != p.pgrp || !is_wayagent_bus(&p.argv) || !has_session_marker(p.pid) {
            continue;
        }
        let parent = std::fs::read(format!("/proc/{}/cmdline", p.ppid));
        let orphaned = bus_is_orphaned(p.ppid, parent);
        if orphaned {
            report.orphaned_buses += 1;
            if p.pgrp > 1 && p.pgrp != self_pgrp {
                kill_groups.insert(p.pgrp);
            }
        }
    }

    // Pass 2: activated services whose process-group leader is already dead.
    let live_pids: BTreeSet<u32> = procs.iter().map(|p| p.pid).collect();
    for p in &procs {
        let base = p.argv[0].rsplit('/').next().unwrap_or("");
        if base != "dconf-service" && !base.starts_with("at-spi") {
            continue;
        }
        if p.pgrp <= 1 || p.pgrp == self_pgrp || live_pids.contains(&p.pgrp) {
            // Group leader alive: either a live session (spared) or an
            // orphaned bus already handled in pass 1.
            continue;
        }
        if has_session_marker(p.pid) {
            kill_groups.insert(p.pgrp);
        }
    }

    // Terminate: SIGTERM to each orphaned group, brief grace, then SIGKILL.
    for &pgrp in &kill_groups {
        unsafe {
            let _ = libc::kill(-(pgrp as libc::pid_t), libc::SIGTERM);
        }
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let any_alive = kill_groups
            .iter()
            .any(|&g| unsafe { libc::kill(-(g as libc::pid_t), 0) == 0 });
        if !any_alive || std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    for &pgrp in &kill_groups {
        unsafe {
            let _ = libc::kill(-(pgrp as libc::pid_t), libc::SIGKILL);
        }
    }
    report.groups_killed = kill_groups.len();
    report.processes_killed = procs
        .iter()
        .filter(|p| kill_groups.contains(&p.pgrp))
        .count();

    // Stale runtime dirs of daemons that are gone.
    if let Ok(entries) = std::fs::read_dir("/tmp") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_generated_runtime_dir(&name) {
                continue;
            }
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_dir() {
                continue;
            }
            let Ok(modified) = meta.modified() else { continue };
            if modified
                .elapsed()
                .map(|d| d < Duration::from_secs(300))
                .unwrap_or(false)
            {
                continue;
            }
            // Only a refused connection proves that the daemon is gone.
            let refused = UnixStream::connect(entry.path().join("wayagent.sock"))
                .is_err_and(|e| e.kind() == std::io::ErrorKind::ConnectionRefused);
            if !refused {
                continue;
            }
            if std::fs::remove_dir_all(entry.path()).is_ok() {
                report.stale_dirs_removed += 1;
            }
        }
    }

    report
}

#[cfg(not(target_os = "linux"))]
pub fn sweep_orphaned_sessions() -> SweepReport {
    SweepReport::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn prepare_runtime_dir_rejects_symlink_without_chmod() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let base = PathBuf::from(format!("/tmp/wayagent-l5-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let target = base.join("target");
        let link = base.join("link");
        fs::create_dir_all(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&target, &link).unwrap();

        let err = prepare_runtime_dir(Some(link.clone()));
        assert!(err.is_err(), "symlinked runtime dir must be rejected");
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "symlink target permissions must not be altered");

        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sweep_spares_live_sessions_and_user_directories() {
        use std::io::{Error, ErrorKind};
        // wayagentd is PID 1 in the container images.
        assert!(!bus_is_orphaned(1, Ok(b"/usr/local/bin/wayagentd\0".to_vec())));
        assert!(!bus_is_orphaned(42, Ok(b"wayagent-launcher\0".to_vec())));
        assert!(!bus_is_orphaned(0, Err(Error::from(ErrorKind::NotFound))));
        assert!(!bus_is_orphaned(42, Err(Error::from(ErrorKind::PermissionDenied))));
        assert!(bus_is_orphaned(1, Ok(b"/sbin/init\0".to_vec())));
        assert!(bus_is_orphaned(42, Err(Error::from(ErrorKind::NotFound))));

        assert!(is_generated_runtime_dir("wayagent-0123456789abcdef"));
        assert!(!is_generated_runtime_dir("wayagent-rt"));
        assert!(!is_generated_runtime_dir("wayagent-my-project-notes"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sweep_spares_a_live_bus_that_is_starting_a_service() {
        let dir = PathBuf::from(format!("/tmp/wayagent-sweep-test-{}", std::process::id()));
        let services = dir.join("dbus-1/services");
        fs::create_dir_all(&services).unwrap();
        fs::write(
            services.join("org.wayagent.Slow.service"),
            "[D-BUS Service]\nName=org.wayagent.Slow\nExec=/bin/sleep 30\n",
        )
        .unwrap();
        // XDG_RUNTIME_DIR/dbus-1/services is searched for services.
        let (mut bus, address) = spawn_private_dbus(&dir).unwrap();
        let mut request = Command::new("dbus-send")
            .arg(format!("--bus={address}"))
            .args(["--print-reply", "--dest=org.freedesktop.DBus", "/org/freedesktop/DBus"])
            .args(["org.freedesktop.DBus.StartServiceByName", "string:org.wayagent.Slow", "uint32:0"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        // The fork: a second process with the command line of the bus in its group.
        let forked = || {
            fs::read_dir("/proc").unwrap().flatten().any(|entry| {
                let read = |file| fs::read_to_string(entry.path().join(file)).unwrap_or_default();
                let stat = read("stat");
                let parent = stat.rsplit_once(')').and_then(|(_, rest)| rest.split_whitespace().nth(1));
                parent == Some(&bus.id().to_string()) && read("cmdline").contains("--print-address=1")
            })
        };
        let started = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            forked()
        });
        sweep_orphaned_sessions();
        let alive = matches!(bus.try_wait(), Ok(None));
        terminate_process_group(&mut bus);
        let _ = request.kill();
        let _ = request.wait();
        let _ = fs::remove_dir_all(&dir);
        assert!(started, "the bus did not fork for the service");
        assert!(alive, "the sweep killed the bus of a live session");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_child_gracefully_sigterms_and_reaps() {
        let mut cmd = Command::new("sleep");
        cmd.arg("60");
        let mut child = cmd.spawn().expect("spawn sleep");
        let start = std::time::Instant::now();
        terminate_child_gracefully(&mut child, Duration::from_secs(5));
        // SIGTERM kills sleep immediately; must not wait out the grace period.
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_child_gracefully_escalates_to_sigkill() {
        // SIGTERM-ignoring child must be SIGKILLed after the grace period.
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "trap '' TERM; sleep 60"]);
        let mut child = cmd.spawn().expect("spawn sh");
        std::thread::sleep(Duration::from_millis(100)); // let the trap install
        let start = std::time::Instant::now();
        terminate_child_gracefully(&mut child, Duration::from_millis(500));
        let elapsed = start.elapsed();
        assert!(elapsed >= Duration::from_millis(500), "waited full grace: {elapsed:?}");
        assert!(elapsed < Duration::from_secs(5), "escalated promptly: {elapsed:?}");
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_process_group_kills_sigterm_ignoring_grandchild() {
        // Spawn a leader that spawns a SIGTERM-ignoring grandchild and exits immediately
        // when the leader receives SIGTERM.
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "trap 'exit 0' TERM; (trap '' TERM; exec sleep 60) & echo $!; wait",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        configure_child_pdeathsig(&mut cmd);

        let mut child = cmd.spawn().expect("spawn sh");
        let mut reader = BufReader::new(child.stdout.take().unwrap());
        let mut pid_line = String::new();
        reader.read_line(&mut pid_line).unwrap();
        let grandchild_pid: libc::pid_t = pid_line.trim().parse().expect("grandchild pid");

        // Give the grandchild a moment to install `trap '' TERM`
        std::thread::sleep(Duration::from_millis(100));
        terminate_process_group(&mut child);

        // Grandchild must be dead (ESRCH) once init/subreaper reaps the SIGKILLed process.
        let mut dead = false;
        for _ in 0..50 {
            if unsafe { libc::kill(grandchild_pid, 0) != 0 } {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            dead,
            "SIGTERM-ignoring grandchild must be killed by SIGKILL escalation"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_session_clients_kills_helper_by_private_bus_marker() {
        let addr = format!(
            "unix:path=/tmp/wayagent-test-marker-{}-{}",
            std::process::id(),
            rand::rng().random::<u64>()
        );
        let marker = format!("DBUS_SESSION_BUS_ADDRESS={addr}");
        let mut cmd = Command::new("sleep");
        cmd.arg("60")
            .env("DBUS_SESSION_BUS_ADDRESS", &addr)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let mut child = cmd.spawn().expect("spawn sleep");
        let pid = child.id() as libc::pid_t;

        terminate_session_clients(&[marker]);

        let mut dead = false;
        for _ in 0..50 {
            if !process_is_alive(pid) {
                dead = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = child.wait();
        assert!(dead, "helper carrying the private bus address must be terminated");
    }
}
