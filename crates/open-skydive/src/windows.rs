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
    pub watcher: InputWatcher,
    pub permissions: WindowsPermissions,
}

impl WindowsPlatform {
    /// Build the platform against an existing gate. Fails closed when a required
    /// native capability is unavailable; it never fakes success.
    pub fn new(gate: Gate) -> Result<Self> {
        display::set_per_monitor_v2()?;
        // Capture, snapshots and injection cache thread-local state, so this platform
        // must be created and driven on one owner thread.
        capture::ensure_apartment()?;
        let states = permission::require_all()?;
        let _ = states;
        let watcher = InputWatcher::start(gate.clone())?;
        let overlay = WindowsOverlay::create(gate.clone())?;
        Ok(Self {
            frames: FrameService::default(),
            gate: gate.clone(),
            capture: WgcCapture::new(),
            tree: UiaTree::new(),
            injector: WindowsInjector::new(gate.clone()),
            overlay,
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
            let missing: Vec<&str> = states
                .iter()
                .filter(|s| !s.granted)
                .map(|s| s.name.as_str())
                .collect();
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
