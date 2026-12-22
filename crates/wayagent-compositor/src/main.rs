use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result};
use calloop::EventLoop;
use clap::Parser;
use smithay::reexports::wayland_server::{Display, ListeningSocket};
use tokio::signal::unix::{signal, SignalKind};
use tracing::info;
use wayagent_compositor::ipc::{run_ipc_server, IpcContext};
use wayagent_compositor::{CompositorCommand, CompositorConfig, WayAgentState};
use wayagent_launcher::{IsolatedSession, SessionOptions};

#[derive(Debug, Parser)]
#[command(name = "wayagentd", about = "Headless AI-native Wayland compositor")]
struct Args {
    #[arg(long, default_value = "wayagent-0")]
    wayland_display: String,

    #[arg(long)]
    runtime_dir: Option<PathBuf>,

    #[arg(long)]
    profile_dir: Option<PathBuf>,

    #[arg(long)]
    enable_xwayland: bool,

    /// Skip spawning private dbus-daemon/at-spi if already launched by wayagent-launcher.
    #[arg(long)]
    no_bootstrap: bool,

    /// Address the human takeover viewer listens on (port 0 picks a free port).
    #[arg(long, default_value = "127.0.0.1:0")]
    takeover_bind: std::net::SocketAddr,

    /// Base URL to put in takeover links, e.g. http://localhost:8788 for a published port.
    #[arg(long)]
    takeover_public_url: Option<url::Url>,

    /// Allow a non-loopback --takeover-bind. Traffic is unencrypted: prefer an SSH tunnel or TLS proxy.
    #[arg(long)]
    allow_remote_takeover: bool,
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let args = Args::parse();

    // Reap session buses orphaned by earlier SIGKILLed wayagentd/launcher
    // parents (PR_SET_PDEATHSIG is cleared by the SELinux domain transition on
    // dbus-daemon exec, so the parent-death net cannot be relied on).
    let sweep = wayagent_launcher::sweep_orphaned_sessions();
    if sweep.groups_killed > 0 || sweep.stale_dirs_removed > 0 {
        info!(
            orphaned_buses = sweep.orphaned_buses,
            groups_killed = sweep.groups_killed,
            processes_killed = sweep.processes_killed,
            stale_dirs_removed = sweep.stale_dirs_removed,
            "swept orphaned wayagent sessions"
        );
    }

    let takeover_config = wayagent_takeover::TakeoverConfig::new(
        args.takeover_bind,
        args.takeover_public_url.clone(),
        args.allow_remote_takeover,
    )?;

    // Dedicated tokio worker pool (never run D-Bus / IPC / encoding on calloop)
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .thread_name("wayagent-tokio")
        .build()?;

    // Register SIGINT/SIGTERM handlers early so signals during bootstrap are caught cleanly.
    let (mut sigint, mut sigterm) = rt.block_on(async {
        Ok::<_, std::io::Error>((
            signal(SignalKind::interrupt())?,
            signal(SignalKind::terminate())?,
        ))
    })?;

    let mut owned_session: Option<IsolatedSession> = None;
    let (runtime_dir, session_env) = if args.no_bootstrap {
        let dir = args
            .runtime_dir
            .or_else(|| std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from))
            .context("XDG_RUNTIME_DIR or --runtime-dir required with --no-bootstrap")?;
        let mut env = BTreeMap::new();
        for key in [
            "XDG_RUNTIME_DIR",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "DBUS_SESSION_BUS_ADDRESS",
            "AT_SPI_BUS_ADDRESS",
            "GTK_MODULES",
            "GTK_A11Y",
            "GTK_USE_PORTAL",
            "QT_ACCESSIBILITY",
            "ACCESSIBILITY_ENABLED",
            "NO_AT_BRIDGE",
            "GSETTINGS_BACKEND",
            "GDK_BACKEND",
        ] {
            if let Ok(v) = std::env::var(key) {
                env.insert(key.to_string(), v);
            }
        }
        env.insert("WAYLAND_DISPLAY".into(), args.wayland_display.clone());
        (dir, env)
    } else {
        let session = rt.block_on(IsolatedSession::start(SessionOptions {
            runtime_dir: args.runtime_dir.clone(),
            profile_dir: args.profile_dir.clone(),
            wayland_display: args.wayland_display.clone(),
            enable_xwayland: args.enable_xwayland,
            start_atspi: true,
        }))?;
        let dir = session.env_config.xdg_runtime_dir.clone();
        let env = session.env_map();
        owned_session = Some(session);
        (dir, env)
    };

    std::env::set_var("XDG_RUNTIME_DIR", &runtime_dir);
    let socket_path = runtime_dir.join("wayagent.sock");

    let mut event_loop: EventLoop<WayAgentState> = EventLoop::try_new()?;
    let loop_handle = event_loop.handle();

    let display: Display<WayAgentState> = Display::new()?;
    let display_handle = display.handle();

    // Bind Wayland listening socket inside isolated XDG_RUNTIME_DIR
    let wl_socket_path = runtime_dir.join(&args.wayland_display);
    if wl_socket_path.exists() {
        let _ = std::fs::remove_file(&wl_socket_path);
    }
    let listening_socket = ListeningSocket::bind_absolute(wl_socket_path.clone())
        .with_context(|| format!("bind Wayland socket {}", wl_socket_path.display()))?;
    info!(
        wayland_socket = %wl_socket_path.display(),
        ipc_socket = %socket_path.display(),
        "wayagentd Wayland compositor started"
    );

    let event_tx = wayagent_compositor::events::EventBus::new(256);
    let (cmd_tx, cmd_rx) = calloop::channel::channel::<CompositorCommand>();

    let cfg = CompositorConfig {
        runtime_dir: runtime_dir.clone(),
        wayland_display: args.wayland_display.clone(),
        socket_path: socket_path.clone(),
        enable_xwayland: args.enable_xwayland,
        session_env: session_env.clone(),
    };

    let mut state = WayAgentState::new(display_handle.clone(), loop_handle.clone(), cfg, event_tx.clone())?;

    // Register Wayland display source on calloop
    loop_handle.insert_source(
        calloop::generic::Generic::new(display, calloop::Interest::READ, calloop::Mode::Level),
        |_, display, state| {
            // SAFETY: display is not dropped while registered
            unsafe {
                let _ = display.get_mut().dispatch_clients(state);
            }
            Ok(calloop::PostAction::Continue)
        },
    )?;

    // Register ListeningSocket for new Wayland clients
    loop_handle.insert_source(
        calloop::generic::Generic::new(
            listening_socket,
            calloop::Interest::READ,
            calloop::Mode::Level,
        ),
        |_, socket, state| {
            while let Ok(Some(stream)) = socket.accept() {
                if let Err(e) = state
                    .display_handle
                    .insert_client(stream, Arc::new(wayagent_compositor::state::ClientState::default()))
                {
                    tracing::warn!(error = %e, "failed to insert Wayland client");
                }
            }
            Ok(calloop::PostAction::Continue)
        },
    )?;

    // Register tokio -> calloop command channel
    loop_handle
        .insert_source(cmd_rx, |event, _, state| {
            if let calloop::channel::Event::Msg(cmd) = event {
                state.handle_command(cmd);
            }
        })
        .map_err(|e| anyhow::anyhow!("insert cmd_rx: {e}"))?;

    // Spawn tokio IPC server + AT-SPI2 bridge + headless D-Bus portal on worker pool
    let dbus_addr = session_env.get("DBUS_SESSION_BUS_ADDRESS").cloned();
    let atspi_addr = session_env.get("AT_SPI_BUS_ADDRESS").cloned();

    let portal = if let Some(ref addr) = dbus_addr {
        match rt.block_on(wayagent_portal::PortalManager::start(
            addr,
            event_tx.sender(),
            session_env.clone(),
        )) {
            Ok(p) => Some(p),
            Err(e) => {
                tracing::warn!(error = %e, "failed to start wayagent-portal");
                None
            }
        }
    } else {
        None
    };

    let a11y = if let Some(ref addr) = atspi_addr {
        match rt.block_on(wayagent_a11y::A11yBridge::connect(addr)) {
            Ok(a) => Some(a),
            Err(e) => {
                tracing::warn!(error = %e, "failed to connect wayagent-a11y");
                None
            }
        }
    } else {
        None
    };

    let ipc_ctx = Arc::new(IpcContext {
        socket_path: socket_path.clone(),
        cmd_tx,
        event_tx,
        session_env,
        a11y,
        portal,
        takeover: tokio::sync::Mutex::new(None),
        takeover_config,
    });
    rt.spawn(async move {
        if let Err(e) = run_ipc_server(ipc_ctx).await {
            tracing::error!(error = %e, "IPC server terminated");
        }
    });

    // Main calloop event loop (blocks cleanly with 0% CPU when idle!)
    let loop_signal = event_loop.get_signal();
    rt.spawn(async move {
        tokio::select! {
            _ = sigint.recv() => info!("received SIGINT; shutting down compositor"),
            _ = sigterm.recv() => info!("received SIGTERM; shutting down compositor"),
        }
        loop_signal.stop();
        loop_signal.wakeup();
    });

    event_loop.run(None, &mut state, |state| {
        state.popups.cleanup();
        let _ = state.display_handle.flush_clients();
    })?;
    info!("compositor event loop stopped");

    let _ = std::fs::remove_file(&socket_path);
    let _ = std::fs::remove_file(&wl_socket_path);

    if let Some(mut s) = owned_session {
        s.shutdown();
        info!("isolated session shut down");
    }
    // Launched apps receive SIGTERM via PR_SET_PDEATHSIG when this process exits.
    // Do not wait for background tasks during runtime teardown.
    rt.shutdown_background();
    Ok(())
}
