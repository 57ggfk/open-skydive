//! Fixed Windows permission state. No prompts, no elevation requests, no installs.
use crate::platform::{PermissionModel, PermissionState};
use crate::types::{ErrorCode, Result, SkydiveError};

/// The fixed set of native capabilities the adapter depends on.
pub const REQUIRED: &[&str] = &[
    "screen.capture.wgc",
    "accessibility.uia",
    "input.sendinput",
    "input.lowlevel_hooks",
    "overlay.layered",
    "overlay.capture_exclusion",
    "dpi.per_monitor_v2",
];

/// Reports the fixed capability state; never mutates the system.
#[derive(Clone, Copy, Debug, Default)]
pub struct WindowsPermissions;

impl WindowsPermissions {
    pub fn new() -> Self {
        Self
    }
}

impl PermissionModel for WindowsPermissions {
    fn required(&self) -> Vec<String> {
        REQUIRED.iter().map(|s| s.to_string()).collect()
    }

    fn check(&self) -> Result<Vec<PermissionState>> {
        let mut out = Vec::with_capacity(REQUIRED.len());
        for name in REQUIRED {
            let (granted, detail) = match *name {
                "screen.capture.wgc" => (
                    super::capture::WgcCapture::is_supported(),
                    "Windows Graphics Capture availability",
                ),
                "accessibility.uia" => (
                    super::uia::UiaTree::is_available(),
                    "UI Automation client availability",
                ),
                "input.sendinput" => (true, "SendInput is always present in user32"),
                "input.lowlevel_hooks" => (
                    true,
                    "low-level hooks are installed when the watcher starts",
                ),
                "overlay.layered" => (true, "layered windows are always present in user32"),
                "overlay.capture_exclusion" => (
                    true,
                    "WDA_EXCLUDEFROMCAPTURE is verified when the overlay is created",
                ),
                "dpi.per_monitor_v2" => (
                    super::display::is_per_monitor_v2(),
                    "process DPI awareness context",
                ),
                _ => (false, "unknown capability"),
            };
            out.push(PermissionState::checked(
                *name,
                granted,
                detail,
                crate::platform::capability_fix(name),
            ));
        }
        Ok(out)
    }
}

/// Fail closed when a required capability is missing.
pub fn require_all() -> Result<Vec<PermissionState>> {
    let states = WindowsPermissions.check()?;
    let missing: Vec<&PermissionState> = states.iter().filter(|s| !s.granted).collect();
    if !missing.is_empty() {
        let names: Vec<&str> = missing.iter().map(|s| s.name.as_str()).collect();
        return Err(SkydiveError::new(
            ErrorCode::PlatformUnsupported,
            format!(
                "required native capabilities are unavailable: {}",
                names.join(", ")
            ),
        ));
    }
    Ok(states)
}
