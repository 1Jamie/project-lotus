//! Structured host/nest configuration primitives passed from JS.
//!
//! Replaces product-specific (`ATRIUM_*`) environment variable coupling with
//! explicit configuration provided by the host application.

use std::sync::RwLock;

use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NestConfig {
    /// Channel prefix for host IPC events (e.g. `"atrium"` -> `"atrium-notify"`).
    /// Defaults to `"lotus"`.
    pub ipc_prefix: String,
    /// D-Bus ScreenCast portal impl name (e.g. `"org.freedesktop.impl.portal.desktop.atrium"`).
    /// Defaults to `"org.freedesktop.impl.portal.desktop.lotus"`.
    pub portal_bus_name: String,
    /// ScreenCast ownership policy: `"auto"`, `"own"`, or `"host"`.
    pub screencast_mode: String,
    /// Force game mode on/off (`None` = auto-detect).
    pub game_mode: Option<bool>,
    /// Target refresh rate override in Hz (`None` = auto).
    pub refresh_hz: Option<u32>,
    /// Frame pacing policy (`"auto"`, `"vrr"`, `"fixed"`).
    pub pacing_mode: Option<String>,
    /// Enable pacing diagnostic logging.
    pub pacing_diag: bool,
    /// Enable JIT FrameDone pacing (`None` = default).
    pub jit_framedone: Option<bool>,
    /// Enable input diagnostic logging.
    pub input_diag: bool,
    /// Enable D-Bus notification diagnostic logging.
    pub dbus_diag: bool,
    /// Enable memory diagnostic logging.
    pub mem_diag: bool,
    /// Forward game stats IPC (`true` by default).
    pub game_stats: bool,
    /// Stats push interval in milliseconds.
    pub stats_interval_ms: Option<u64>,
    /// Saved `LD_PRELOAD` string to restore for Proton/game children.
    pub saved_ld_preload: Option<String>,
    /// Virtual game output width/height override.
    pub game_width: Option<u32>,
    pub game_height: Option<u32>,
    /// Enable/disable evdev touchscreen monitor (`None` = auto).
    pub evdev_touch: Option<bool>,
    pub evdev_touch_device_name: Option<String>,
    pub touch_viewport: Option<String>,
    pub touch_calibration_matrix: Option<String>,
    pub touch_rotation: Option<String>,
    pub touch_pointer_debounce_ms: Option<u64>,
    /// Enable/disable evdev mouse monitor (`None` = auto).
    pub evdev_mouse: Option<bool>,
    pub mouse_sensitivity: Option<f64>,
    pub input_latch_only: bool,
}

impl Default for NestConfig {
    fn default() -> Self {
        Self {
            ipc_prefix: "lotus".to_string(),
            portal_bus_name: "org.freedesktop.impl.portal.desktop.lotus".to_string(),
            screencast_mode: "auto".to_string(),
            game_mode: None,
            refresh_hz: None,
            pacing_mode: None,
            pacing_diag: false,
            jit_framedone: None,
            input_diag: false,
            dbus_diag: false,
            mem_diag: false,
            game_stats: true,
            stats_interval_ms: None,
            saved_ld_preload: None,
            game_width: None,
            game_height: None,
            evdev_touch: None,
            evdev_touch_device_name: None,
            touch_viewport: None,
            touch_calibration_matrix: None,
            touch_rotation: None,
            touch_pointer_debounce_ms: None,
            evdev_mouse: None,
            mouse_sensitivity: None,
            input_latch_only: false,
        }
    }
}

static NEST_CONFIG: Lazy<RwLock<NestConfig>> = Lazy::new(|| RwLock::new(NestConfig::default()));

pub fn get() -> NestConfig {
    NEST_CONFIG
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
}

pub fn update_from_json(json: &str) -> Result<NestConfig, String> {
    let mut parsed: NestConfig = serde_json::from_str(json).map_err(|e| e.to_string())?;
    if parsed.ipc_prefix.trim().is_empty() {
        parsed.ipc_prefix = "lotus".to_string();
    }
    if parsed.portal_bus_name.trim().is_empty() {
        parsed.portal_bus_name = "org.freedesktop.impl.portal.desktop.lotus".to_string();
    }
    let mut guard = NEST_CONFIG.write().unwrap_or_else(|e| e.into_inner());
    *guard = parsed.clone();
    Ok(parsed)
}

pub fn ipc_channel(suffix: &str) -> String {
    let guard = NEST_CONFIG.read().unwrap_or_else(|e| e.into_inner());
    format!("{}-{}", guard.ipc_prefix, suffix)
}

pub fn portal_bus_name() -> String {
    NEST_CONFIG
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .portal_bus_name
        .clone()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_json_update_work() {
        let def = NestConfig::default();
        assert_eq!(def.ipc_prefix, "lotus");
        assert_eq!(def.portal_bus_name, "org.freedesktop.impl.portal.desktop.lotus");
        assert_eq!(def.screencast_mode, "auto");
        assert!(def.game_stats);

        let updated = update_from_json(
            r#"{
                "ipcPrefix": "atrium",
                "portalBusName": "org.freedesktop.impl.portal.desktop.atrium",
                "screencastMode": "own",
                "refreshHz": 120,
                "pacingDiag": true,
                "gameStats": false
            }"#,
        )
        .expect("valid json");

        assert_eq!(updated.ipc_prefix, "atrium");
        assert_eq!(portal_bus_name(), "org.freedesktop.impl.portal.desktop.atrium");
        assert_eq!(ipc_channel("notify"), "atrium-notify");
        assert_eq!(ipc_channel("screencast-pick"), "atrium-screencast-pick");
        assert_eq!(updated.screencast_mode, "own");
        assert_eq!(updated.refresh_hz, Some(120));
        assert!(updated.pacing_diag);
        assert!(!updated.game_stats);

        // Blank strings fall back to lotus defaults
        let fallback = update_from_json(r#"{"ipcPrefix":"  ","portalBusName":""}"#).unwrap();
        assert_eq!(fallback.ipc_prefix, "lotus");
        assert_eq!(
            fallback.portal_bus_name,
            "org.freedesktop.impl.portal.desktop.lotus"
        );
        assert!(update_from_json("not-json").is_err());
    }
}
