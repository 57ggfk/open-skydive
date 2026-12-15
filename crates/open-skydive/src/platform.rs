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
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OverlayCard {
    pub summary: String,
    pub risk: String,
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
