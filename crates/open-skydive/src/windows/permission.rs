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
                "input.sendinput" => (
                    false,
                    "unavailable: actual input delivery requires real injection, so the read-only self-check does not claim it works",
                ),
                "input.lowlevel_hooks" => {
                    let running = super::watcher::InputWatcher::is_running();
                    (
                        running,
                        if running {
                            "low-level mouse and keyboard hooks are both installed in this process"
                        } else {
                            "unavailable: low-level hooks are not currently installed; the self-check does not install them"
                        },
                    )
                }
                "overlay.layered" => (
                    false,
                    "unavailable: the read-only self-check does not create a native overlay window to probe layered-window support",
                ),
                "overlay.capture_exclusion" => (
                    false,
                    "unavailable: capture exclusion is only verified on a created overlay window; the read-only self-check creates none",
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

/// Capabilities the read-only self-check can actually probe on this machine.
/// Everything else stays unverified and must never block startup on its own.
pub const PROBED: &[&str] = &[
    "screen.capture.wgc",
    "accessibility.uia",
    "dpi.per_monitor_v2",
];

/// Names of probed capabilities that are confirmed missing. Only these block
/// native startup; an unverified capability never does.
pub fn startup_blocking(states: &[PermissionState]) -> Vec<String> {
    states
        .iter()
        .filter(|s| !s.granted && PROBED.contains(&s.name.as_str()))
        .map(|s| s.name.clone())
        .collect()
}

/// Fail closed when a probed capability is confirmed missing.
///
/// A capability the read-only self-check cannot verify stays `granted: false` in the
/// report and still fails closed at the moment an action depends on it, but it does
/// not by itself make native startup fail.
pub fn require_all() -> Result<Vec<PermissionState>> {
    let states = WindowsPermissions.check()?;
    let names = startup_blocking(&states);
    if !names.is_empty() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::InputInjector;
    use crate::security::Gate;

    #[test]
    fn startup_gate_keeps_unverified_capabilities_unavailable_and_action_gated() {
        let states = WindowsPermissions.check().unwrap();
        let blocking = startup_blocking(&states);
        for name in [
            "input.sendinput",
            "input.lowlevel_hooks",
            "overlay.layered",
            "overlay.capture_exclusion",
        ] {
            let state = states
                .iter()
                .find(|item| item.name == name)
                .expect("reported");
            assert!(
                !blocking.iter().any(|item| item == name),
                "{name} must not block native startup"
            );
            if name == "input.lowlevel_hooks" {
                assert!(
                    !state.granted || super::super::watcher::InputWatcher::is_running(),
                    "{name} may only be granted while both hooks are actually installed"
                );
            } else {
                assert!(
                    !state.granted,
                    "{name} must never be reported granted without a live probe"
                );
            }
        }
        // Startup is allowed, but an action that depends on SendInput is still refused:
        // the injector revalidates the signed lease and the drive gate for every event.
        let gate = Gate::new();
        let injector = super::super::inject::WindowsInjector::new(gate.clone());
        let action = crate::platform::SignedAction {
            token: "not a signed lease".into(),
            action_hash: String::new(),
            epoch: 0,
            expires_at_mono_ms: 0,
            operation: crate::platform::ActionOperation::Key {
                keys: vec!["Enter".into()],
            },
            resolved: None,
        };
        let error = injector.inject(&action, 0).unwrap_err();
        assert_eq!(
            error.code,
            ErrorCode::Unauthorized,
            "an unsigned action must be refused even though startup was allowed"
        );
    }

    #[test]
    fn startup_gate_blocks_only_probed_capabilities() {
        let probed_missing = PermissionState::checked(
            "screen.capture.wgc",
            false,
            "unavailable: Windows Graphics Capture is not supported",
            "fix",
        );
        let unprobed_missing = PermissionState::checked(
            "input.sendinput",
            false,
            "unavailable: delivery is not verified by the read-only self-check",
            "fix",
        );
        let granted = PermissionState::checked("accessibility.uia", true, "available", "fix");
        let blocking = startup_blocking(&[probed_missing, unprobed_missing, granted]);
        assert_eq!(
            blocking,
            vec!["screen.capture.wgc".to_owned()],
            "a probed capability that is confirmed missing must block startup; an unverified one must not"
        );
    }

    #[test]
    fn capabilities_without_a_safe_live_probe_are_unavailable_with_fixes() {
        let checked = WindowsPermissions.check().unwrap();
        for name in [
            "input.sendinput",
            "input.lowlevel_hooks",
            "overlay.layered",
            "overlay.capture_exclusion",
        ] {
            let state = checked
                .iter()
                .find(|item| item.name == name)
                .expect("required capability is reported");
            if name == "input.lowlevel_hooks" {
                assert_eq!(
                    state.granted,
                    super::super::watcher::InputWatcher::is_running(),
                    "hook state must reflect whether both hooks are actually installed"
                );
            } else {
                assert!(
                    !state.granted,
                    "{name} cannot be granted without a safe live probe"
                );
            }
            if state.granted {
                assert!(
                    state.fix.is_none(),
                    "verified capability has no remediation fix"
                );
            } else {
                assert!(
                    state.detail.to_ascii_lowercase().contains("unavailable")
                        || state.detail.to_ascii_lowercase().contains("not verified"),
                    "{name} must explain its unverified state: {}",
                    state.detail
                );
                assert!(
                    state
                        .fix
                        .as_deref()
                        .is_some_and(|fix| !fix.trim().is_empty()),
                    "{name} must include a remediation instruction"
                );
            }
        }
    }
}
