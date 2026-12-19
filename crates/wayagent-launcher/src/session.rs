use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt;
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
        let (runtime_dir, runtime_dir_owned) = match opts.runtime_dir {
            Some(dir) => {
                fs::create_dir_all(&dir)?;
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
                (dir, false)
            }
            None => {
                let suffix: u64 = rand::rng().random();
                let dir = PathBuf::from(format!("/tmp/wayagent-{suffix:016x}"));
                fs::create_dir_all(&dir)?;
                fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
                (dir, true)
            }
        };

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
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .context("read DBUS_SESSION_BUS_ADDRESS from dbus-daemon")?;
    let addr = line.trim().to_string();
    if addr.is_empty() {
        let _ = child.kill();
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

#[cfg(target_os = "linux")]
pub fn configure_child_pdeathsig(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe {
        cmd.pre_exec(|| {
            // Put child in its own process group so we can kill the entire tree cleanly.
            let _ = libc::setpgid(0, 0);
            // Ask kernel to SIGTERM this child if the parent dies unexpectedly.
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
}

#[cfg(not(target_os = "linux"))]
pub fn configure_child_pdeathsig(_cmd: &mut Command) {}

fn terminate_process_group(child: &mut Child) {
    #[cfg(target_os = "linux")]
    {
        let pid = child.id() as libc::pid_t;
        unsafe {
            let _ = libc::kill(-pid, libc::SIGTERM);
        }
        for _ in 0..20 {
            if let Ok(Some(_)) = child.try_wait() {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        unsafe {
            let _ = libc::kill(-pid, libc::SIGKILL);
        }
        let _ = child.wait();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}
