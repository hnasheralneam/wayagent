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

fn spawn_private_dbus(runtime_dir: &Path) -> Result<(Child, String)> {
    let mut cmd = Command::new("dbus-daemon");
    cmd.args([
        "--session",
        "--nofork",
        "--nopidfile",
        "--print-address=1",
    ])
    .env("XDG_RUNTIME_DIR", runtime_dir)
    .env_remove("DBUS_SESSION_BUS_ADDRESS")
    .env_remove("DISPLAY")
    .env_remove("WAYLAND_DISPLAY")
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    configure_child_pdeathsig(&mut cmd);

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

    configure_child_pdeathsig(&mut cmd);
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

    configure_child_pdeathsig(&mut cmd);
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
    use std::os::unix::process::CommandExt;
    let parent_pid = unsafe { libc::getpid() };
    unsafe {
        cmd.pre_exec(move || {
            // Put child in its own process group so we can kill the entire tree cleanly.
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Ask kernel to SIGTERM this child if the parent dies unexpectedly.
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Guard against the fork-to-prctl parent-death race.
            if libc::getppid() != parent_pid {
                libc::raise(libc::SIGTERM);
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
}
