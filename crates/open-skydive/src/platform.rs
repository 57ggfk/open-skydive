use crate::frame::RawFrame;
use crate::types::{Coord, ElementRef, ErrorCode, InputOrigin, Result, SkydiveError, WindowRef};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub display_id: String,
    pub logical_width: u32,
    pub logical_height: u32,
    pub physical_width: u32,
    pub physical_height: u32,
    pub dpi_scale: f64,
    pub primary: bool,
    /// Top-left corner of this display on the virtual desktop, in physical pixels.
    /// A display left of or above the primary one has a negative origin.
    pub physical_x: i32,
    pub physical_y: i32,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct A11yNode {
    pub element_ref: ElementRef,
    pub role: Option<String>,
    pub name: Option<String>,
    pub value: Option<String>,
    pub rect: Option<Coord>,
    pub actions: Vec<String>,
    pub sensitive: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct A11ySnapshot {
    pub epoch: u64,
    pub taken_at_mono_ms: u64,
    pub nodes: Vec<A11yNode>,
    pub coverage: f32,
    pub truncated: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedAction {
    pub token: String,
    pub action_hash: String,
    pub epoch: u64,
    pub expires_at_mono_ms: u64,
    pub operation: ActionOperation,
    pub resolved: Option<crate::types::Coord>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActionOperation {
    Click {
        target: crate::types::FrameTarget,
    },
    Type {
        text: String,
    },
    Key {
        keys: Vec<String>,
    },
    Invoke {
        element_ref: ElementRef,
    },
    SetValue {
        element_ref: ElementRef,
        value: String,
    },
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct InjectResult {
    pub delivered: bool,
    pub resolved: Option<Coord>,
    pub error: Option<SkydiveError>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PermissionState {
    pub name: String,
    pub granted: bool,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

/// One non-executed remediation line for a known capability check.
/// The strings are static, endpoint-free and credential-free; no fix is automatic.
pub fn capability_fix(name: &str) -> &'static str {
    match name {
        "screen.capture.wgc" => {
            "Install Windows updates that provide Windows Graphics Capture, then restart the application."
        }
        "accessibility.uia" => {
            "Use a Windows desktop session with UI Automation available; reopen the target application if its accessibility tree is unavailable."
        }
        "input.sendinput" => {
            "Use the dedicated local machine-acceptance procedure to verify input delivery; this self-check never injects input."
        }
        "input.lowlevel_hooks" => {
            "Start the local watcher through normal native-platform startup, then query path_capabilities again; this self-check never installs hooks."
        }
        "overlay.layered" => {
            "Create the local native overlay through normal application startup and verify its layered-window initialization; this self-check does not create a window."
        }
        "overlay.capture_exclusion" => {
            "Create the local overlay through normal application startup and verify SetWindowDisplayAffinity succeeds; the self-check does not create or display a card."
        }
        "dpi.per_monitor_v2" => {
            "Restart Open Skydive in a PerMonitorV2-aware process; DPI awareness cannot be changed after native windows are created."
        }
        _ => {
            "Check the Windows capability details and restore the missing capability; this report does not change system settings."
        }
    }
}

impl PermissionState {
    /// Construct a capability check. Fix text is present only on a failed check and
    /// remains descriptive data; callers must never execute it automatically.
    pub fn checked(
        name: impl Into<String>,
        granted: bool,
        detail: impl Into<String>,
        fix: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            granted,
            detail: detail.into(),
            fix: (!granted).then(|| fix.into()),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayCard {
    pub summary: String,
    pub risk: String,
    pub risk_reasons: Vec<String>,
    pub countdown_ms: u64,
    pub expires_at_mono_ms: u64,
}

pub trait ScreenSource: Send + Sync {
    fn displays(&self) -> Result<Vec<DisplayInfo>>;
    fn grab(&self, display_id: &str) -> Result<RawFrame>;
}
pub trait InputInjector: Send + Sync {
    fn inject(&self, action: &SignedAction, now_mono_ms: u64) -> Result<InjectResult>;
    fn release_all(&self) -> Result<()>;
    fn pointer_position(&self) -> Result<Coord>;
}
pub trait OverlaySurface: Send + Sync {
    fn show_confirmation(&self, card: &OverlayCard) -> Result<bool>;
    fn clear_all(&self) -> Result<()>;
}
pub trait AccessibilityTree: Send + Sync {
    fn snapshot(&self, window: Option<&WindowRef>, max_nodes: usize) -> Result<A11ySnapshot>;
    fn invoke(&self, element: &ElementRef) -> Result<()>;
    fn set_value(&self, element: &ElementRef, value: &str) -> Result<()>;
}
pub trait GlobalInputWatcher: Send + Sync {
    fn poll(&self) -> Result<Option<InputOrigin>>;
    fn can_distinguish_injected(&self) -> bool;
}
pub trait PermissionModel: Send + Sync {
    fn required(&self) -> Vec<String>;
    fn check(&self) -> Result<Vec<PermissionState>>;
}

/// Re-resolve one previously observed control against a fresh snapshot.
///
/// An element reference expires as soon as a new snapshot renumbers every node, so a
/// reference captured earlier must be looked up again before it is used. Only an
/// unambiguous match counts: same role, same name, still within `tolerance_px` of where it
/// was observed, and exactly one such candidate. Anything else returns `None` so the
/// caller refuses the action instead of driving a different control.
///
/// No interface approval is involved: authorization is agreed in the conversation between
/// agent and user and recorded as session mode plus confirmations.
pub fn rebind_element(
    observed: &A11yNode,
    fresh: &[A11yNode],
    tolerance_px: f64,
) -> Option<ElementRef> {
    let seen = observed.rect.as_ref()?;
    if !tolerance_px.is_finite() || tolerance_px < 0.0 {
        return None;
    }
    let mut match_epoch: Option<ElementRef> = None;
    for candidate in fresh {
        if candidate.sensitive || candidate.role != observed.role || candidate.name != observed.name
        {
            continue;
        }
        let Some(rect) = candidate.rect.as_ref() else {
            continue;
        };
        if rect.display_id != seen.display_id || (rect.dpi_scale - seen.dpi_scale).abs() > 0.001 {
            continue;
        }
        if (rect.x - seen.x).abs() > tolerance_px || (rect.y - seen.y).abs() > tolerance_px {
            continue;
        }
        if match_epoch.is_some() {
            // Two controls fit the same description: the approved target is ambiguous.
            return None;
        }
        match_epoch = Some(candidate.element_ref.clone());
    }
    match_epoch
}
pub fn fail_closed_semantic_risk(
    role: Option<&str>,
    name: Option<&str>,
) -> crate::types::RiskLevel {
    let _ = (role, name);
    // M0 conservatively treats all mutations as R2 until policy calibration.
    crate::types::RiskLevel::R2
}

pub fn unsupported<T>(message: &str) -> Result<T> {
    Err(SkydiveError::new(ErrorCode::PlatformUnsupported, message))
}

pub fn signed_action_bytes(
    operation: &ActionOperation,
    resolved: &Option<Coord>,
) -> Result<Vec<u8>> {
    serde_json::to_vec(&(operation, resolved))
        .map_err(|_| SkydiveError::new(ErrorCode::InvalidRequest, "invalid action payload"))
}
