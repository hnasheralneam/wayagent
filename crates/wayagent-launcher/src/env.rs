use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

#[derive(Debug, Clone)]
pub struct SessionEnvConfig {
    pub xdg_runtime_dir: PathBuf,
    pub xdg_config_home: PathBuf,
    pub xdg_data_home: PathBuf,
    pub wayland_display: String,
    pub dbus_session_bus_address: String,
    pub at_spi_bus_address: Option<String>,
    pub x11_display: Option<String>,
}

/// Ensure gtk-3.0 and gtk-4.0 settings.ini disable animations for deterministic settle detection.
pub fn ensure_gtk_settings(xdg_config_home: &Path) -> Result<()> {
    for sub in ["gtk-3.0", "gtk-4.0"] {
        let dir = xdg_config_home.join(sub);
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        let ini = dir.join("settings.ini");
        if !ini.exists() {
            fs::write(
                &ini,
                "[Settings]\ngtk-enable-animations=0\ngtk-cursor-blink=0\n",
            )
            .with_context(|| format!("write {}", ini.display()))?;
        } else {
            let existing = fs::read_to_string(&ini).unwrap_or_default();
            if !existing.contains("gtk-enable-animations") {
                let mut updated = existing;
                if !updated.contains("[Settings]") {
                    updated.push_str("\n[Settings]\n");
                } else if !updated.ends_with('\n') {
                    updated.push('\n');
                }
                updated.push_str("gtk-enable-animations=0\n");
                fs::write(&ini, updated).with_context(|| format!("update {}", ini.display()))?;
            }
        }
    }
    Ok(())
}

/// Build the sanitized environment map for all processes spawned inside the isolated session.
pub fn build_session_env(cfg: &SessionEnvConfig) -> BTreeMap<String, String> {
    let mut env = BTreeMap::new();
    env.insert(
        "XDG_RUNTIME_DIR".into(),
        cfg.xdg_runtime_dir.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_CONFIG_HOME".into(),
        cfg.xdg_config_home.to_string_lossy().into_owned(),
    );
    env.insert(
        "XDG_DATA_HOME".into(),
        cfg.xdg_data_home.to_string_lossy().into_owned(),
    );
    env.insert("WAYLAND_DISPLAY".into(), cfg.wayland_display.clone());
    env.insert(
        "DBUS_SESSION_BUS_ADDRESS".into(),
        cfg.dbus_session_bus_address.clone(),
    );
    if let Some(ref atspi) = cfg.at_spi_bus_address {
        env.insert("AT_SPI_BUS_ADDRESS".into(), atspi.clone());
    }
    if let Some(ref disp) = cfg.x11_display {
        env.insert("DISPLAY".into(), disp.clone());
    }

    // Accessibility & headless determinism
    env.insert("GTK_MODULES".into(), "gail:atk-bridge".into());
    env.insert("GTK_A11Y".into(), "atspi".into());
    env.insert("GTK_USE_PORTAL".into(), "1".into());
    env.insert("GDK_DEBUG".into(), "portals".into());
    env.insert("QT_ACCESSIBILITY".into(), "1".into());
    env.insert("ACCESSIBILITY_ENABLED".into(), "1".into());
    env.insert("NO_AT_BRIDGE".into(), "0".into());
    env.insert("GSETTINGS_BACKEND".into(), "memory".into());
    env.insert("GDK_BACKEND".into(), "wayland".into());
    // LibreOffice's Qt backend aborts when some accessibles are queried.
    env.insert("SAL_USE_VCLPLUGIN".into(), "gtk3".into());
    env.insert("GSK_RENDERER".into(), "cairo".into());
    env
}

/// Automatically append accessibility & vsync flags when launching Chromium/Electron binaries.
pub fn append_chromium_flags(cmd: &[String]) -> Vec<String> {
    let mut out = cmd.to_vec();
    let Some(bin) = cmd.first() else {
        return out;
    };
    let name = Path::new(bin)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let is_chromium = matches!(
        name.as_str(),
        "chromium"
            | "chromium-browser"
            | "google-chrome"
            | "google-chrome-stable"
            | "electron"
            | "code"
            | "brave-browser"
    ) || name.contains("chromium")
        || name.contains("electron");

    if is_chromium {
        for flag in [
            "--force-renderer-accessibility",
            "--disable-gpu-vsync",
            "--ozone-platform=wayland",
        ] {
            if !out.iter().any(|a| a == flag) {
                out.push(flag.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_chromium_flags_once() {
        let cmd = vec!["chromium".into(), "https://example.com".into()];
        let out = append_chromium_flags(&cmd);
        assert!(out.contains(&"--force-renderer-accessibility".to_string()));
        assert!(out.contains(&"--disable-gpu-vsync".to_string()));
        assert_eq!(append_chromium_flags(&out), out);
    }

    #[test]
    fn leaves_non_chromium_commands_untouched() {
        let cmd = vec!["gtk4-fixture".into(), "--title".into(), "hi".into()];
        assert_eq!(append_chromium_flags(&cmd), cmd);
    }
}
