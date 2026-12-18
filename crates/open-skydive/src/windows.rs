//! Windows native adapter for Open Skydive.
//!
//! This module owns only the native L0 surface: WGC single-frame capture, UIA
//! snapshot and control resolution, lease-validated SendInput, low-level input
//! watching, the layered consent overlay with capture exclusion, the fixed
//! permission state, and PerMonitorV2 DPI awareness. Daemon routing and IPC are
//! owned elsewhere.
//!
//! All capture and action data stay in memory. Nothing typed is logged. There is
//! no model, provider, endpoint, URL or credential in this module.
use crate::frame::FrameService;
use crate::platform::{
    AccessibilityTree, GlobalInputWatcher, InputInjector, OverlaySurface, PermissionModel,
    ScreenSource,
};
use crate::security::Gate;
use crate::types::{ErrorCode, Result, SkydiveError};
use std::io;
use std::sync::Arc;
use std::time::Instant;

pub mod capture;
pub mod display;
pub mod hud;
pub mod inject;
pub mod overlay;
pub mod permission;
pub mod uia;
pub mod watcher;

pub use capture::WgcCapture;
pub use inject::WindowsInjector;
pub use overlay::WindowsOverlay;
pub use permission::WindowsPermissions;
pub use uia::UiaTree;
pub use watcher::{ConsentSignal, InputWatcher};

pub const DPI_AWARENESS: &str = "PerMonitorV2";

/// Monotonic milliseconds used by every native timestamp.
pub(crate) fn mono_ms() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_millis() as u64
}

/// The native platform bundle. Each component implements its own core trait, so a
/// caller can use the bundle or wire components individually.
pub struct WindowsPlatform {
    pub frames: FrameService,
    pub gate: Gate,
    pub capture: WgcCapture,
    pub tree: UiaTree,
    pub injector: WindowsInjector,
    pub overlay: WindowsOverlay,
    pub hud: hud::RuntimeHud,
    pub watcher: InputWatcher,
    pub permissions: WindowsPermissions,
}

impl WindowsPlatform {
    /// Build the platform against an existing gate. Fails closed when a probed
    /// native capability is confirmed missing, and still fails closed later when a
    /// component that could not be probed is actually needed; it never fakes success.
    pub fn new(gate: Gate) -> Result<Self> {
        Self::new_with_takeover(gate, crate::takeover::TakeoverState::Idle, None)
    }

    /// Build the platform with the agent's takeover state already known.
    ///
    /// The HUD draws the takeover state, so it must know it before its first frame:
    /// a platform created after the agent ended a takeover must not show an effect.
    pub fn new_with_takeover(
        gate: Gate,
        takeover: crate::takeover::TakeoverState,
        target: Option<&str>,
    ) -> Result<Self> {
        display::set_per_monitor_v2()?;
        // Capture, snapshots and injection cache thread-local state, so this platform
        // must be created and driven on one owner thread.
        capture::ensure_apartment()?;
        let states = permission::require_all()?;
        let _ = states;
        let watcher = InputWatcher::start(gate.clone())?;
        let overlay = WindowsOverlay::create(gate.clone())?;
        let hud = hud::RuntimeHud::create_with_takeover(gate.clone(), takeover, target)?;
        Ok(Self {
            frames: FrameService::default(),
            gate: gate.clone(),
            capture: WgcCapture::new(),
            tree: UiaTree::new(),
            injector: WindowsInjector::new(gate.clone()),
            overlay,
            hud,
            watcher,
            permissions: WindowsPermissions::new(),
        })
    }

    /// Convenience constructor with a fresh gate.
    pub fn with_new_gate() -> Result<Self> {
        Self::new(Gate::new())
    }

    pub fn screen_source(&self) -> &dyn ScreenSource {
        &self.capture
    }
    pub fn input_injector(&self) -> &dyn InputInjector {
        &self.injector
    }
    pub fn overlay_surface(&self) -> &dyn OverlaySurface {
        &self.overlay
    }
    pub fn accessibility(&self) -> &dyn AccessibilityTree {
        &self.tree
    }
    pub fn input_watcher(&self) -> &dyn GlobalInputWatcher {
        &self.watcher
    }
    pub fn permission_model(&self) -> &dyn PermissionModel {
        &self.permissions
    }
}

impl Default for WindowsPlatform {
    fn default() -> Self {
        Self::with_new_gate().expect("native adapter initialization failed")
    }
}

/// Shared handle type for callers that need to hand the platform to another thread.
pub type SharedPlatform = Arc<WindowsPlatform>;

/// Drain the owner thread's message queue without blocking.
///
/// The owner thread owns the WinRT/COM apartment and the thread-local caches, so it
/// must keep pumping messages between operations. Call this from the daemon loop.
pub fn pump_messages(budget: u32) {
    use ::windows::Win32::Foundation::HWND;
    use ::windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };
    let mut message = MSG::default();
    for _ in 0..budget.max(1) {
        // SAFETY: `message` is a valid output buffer; the loop is bounded.
        let has = unsafe { PeekMessageW(&mut message, HWND::default(), 0, 0, PM_REMOVE) }.as_bool();
        if !has {
            break;
        }
        // SAFETY: dispatching a message this thread just peeked.
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

/// Native adapter entry point. The daemon body is owned by the caller; this only
/// proves the native surface can be constructed and then releases it.
pub fn run_daemon() -> io::Result<()> {
    let gate = Gate::new();
    match WindowsPlatform::new(gate) {
        Ok(platform) => {
            let states = platform.permissions.check().unwrap_or_default();
            // Same gate semantics as startup: only a probed capability that is
            // confirmed missing is a startup failure.
            let missing = permission::startup_blocking(&states);
            if !missing.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!(
                        "required native capabilities are unavailable: {}",
                        missing.join(", ")
                    ),
                ));
            }
            drop(platform);
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "native adapter is ready; the daemon loop is owned by the caller",
            ))
        }
        Err(e) => Err(io::Error::new(io::ErrorKind::Unsupported, e.to_string())),
    }
}

#[allow(dead_code)]
fn _err_probe() -> SkydiveError {
    SkydiveError::new(ErrorCode::NotImplemented, "unused")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::OverlayCard;
    use crate::types::{ErrorCode, InputOrigin};

    /// The agent's own injected click must never approve the local consent card.
    ///
    /// This drives the real overlay and the real low-level hooks: while the card is
    /// armed, the test repeatedly injects clicks into the card rectangle through the
    /// same `click_at` path the injector uses. A forgeable consent would approve
    /// here; a real one must time out with the gate still closed.
    ///
    /// The hooks are process-global, so this runs alone:
    ///
    /// ```text
    /// cargo test --lib -- --ignored --nocapture --test-threads=1 injected_click_cannot_approve_consent_card
    /// ```
    #[test]
    #[ignore = "installs real hooks and a real overlay; run alone on an idle machine"]
    fn injected_click_cannot_approve_consent_card() {
        let gate = Gate::new();
        let platform = WindowsPlatform::new(gate.clone()).expect("native adapter must start");
        assert!(!gate.drive_enabled(), "a fresh gate is dry-run");

        // The card is painted at (32,32) and is 420x96; aim at its centre.
        let card = OverlayCard {
            summary: "injected-click probe".into(),
            risk: "R2 — single action probe".into(),
            risk_reasons: vec!["test probe only".into()],
            countdown_ms: 3_000,
            expires_at_mono_ms: mono_ms().saturating_add(3_000),
        };
        let injector = std::thread::spawn(move || {
            let mut sent = 0usize;
            let deadline = std::time::Instant::now() + std::time::Duration::from_millis(2_500);
            while std::time::Instant::now() < deadline {
                if inject::click_at(32 + 210, 32 + 48).is_ok() {
                    sent += 1;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            sent
        });

        let outcome = platform
            .overlay
            .request_consent(&card, &platform.watcher, mono_ms());
        let sent = injector.join().expect("injector thread must finish");
        println!("injected clicks into the card: {sent}");
        println!("request_consent outcome: {outcome:?}");
        println!(
            "gate after probe: driveEnabled={} takenOver={} epoch={}",
            gate.drive_enabled(),
            gate.taken_over(),
            gate.epoch()
        );

        let err = outcome.expect_err("an injected click must not approve the card");
        assert_eq!(err.code, ErrorCode::ConfirmRequired);
        assert!(
            !gate.drive_enabled(),
            "driving must stay closed after injected clicks"
        );
        // Every event the hooks saw was tagged injected, so none may read as human.
        let origin = platform
            .input_watcher()
            .poll()
            .expect("the watcher answers");
        println!("last observed origin: {origin:?}");
        assert_ne!(
            origin,
            Some(InputOrigin::Human),
            "an injected click must never be classified as human"
        );
    }
}
