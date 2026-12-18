use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoordSpace {
    FramePx,
    LogicalPt,
    PhysicalPx,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct Coord {
    pub space: CoordSpace,
    pub x: f64,
    pub y: f64,
    pub display_id: String,
    pub dpi_scale: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct FrameTarget {
    pub space: CoordSpace,
    pub frame_id: String,
    pub base_seq: u64,
    pub x: f64,
    pub y: f64,
    pub display_id: String,
    pub dpi_scale: f64,
}

#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct OpaqueToken(pub String);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WindowRef {
    pub token: OpaqueToken,
    pub title: String,
    pub app_name: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ElementRef {
    pub snapshot_epoch: u64,
    pub node_id: OpaqueToken,
    pub taken_at_mono_ms: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Button,
    Textbox,
    Checkbox,
    Radio,
    Combobox,
    Listitem,
    Menuitem,
    Tab,
    Link,
    Slider,
    Treeitem,
    Tablecell,
    Window,
    Dialog,
    Image,
    Static,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputOrigin {
    Human,
    Injected,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RiskLevel {
    R0,
    R1,
    R2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ErrorCode {
    Unauthorized,
    TakenOver,
    ConfirmRequired,
    ConfirmDenied,
    ElementStale,
    FrameExpired,
    TargetNotFound,
    InjectFailed,
    /// The input was accepted by the system but never reached the desktop.
    InjectBlocked,
    VerifyFailed,
    BudgetExceeded,
    PathUnavailable,
    PrivacyBlocked,
    ElevatedTarget,
    SensitiveTarget,
    RepeatBlocked,
    PlatformUnsupported,
    Timeout,
    Uncertain,
    DryRun,
    InvalidRequest,
    NotImplemented,
    Internal,
}
impl ErrorCode {
    pub const ALL: &'static [ErrorCode] = &[
        ErrorCode::Unauthorized,
        ErrorCode::TakenOver,
        ErrorCode::ConfirmRequired,
        ErrorCode::ConfirmDenied,
        ErrorCode::ElementStale,
        ErrorCode::FrameExpired,
        ErrorCode::TargetNotFound,
        ErrorCode::InjectFailed,
        ErrorCode::InjectBlocked,
        ErrorCode::VerifyFailed,
        ErrorCode::BudgetExceeded,
        ErrorCode::PathUnavailable,
        ErrorCode::PrivacyBlocked,
        ErrorCode::ElevatedTarget,
        ErrorCode::SensitiveTarget,
        ErrorCode::RepeatBlocked,
        ErrorCode::PlatformUnsupported,
        ErrorCode::Timeout,
        ErrorCode::Uncertain,
        ErrorCode::DryRun,
        ErrorCode::InvalidRequest,
        ErrorCode::NotImplemented,
        ErrorCode::Internal,
    ];
    pub fn parse(code: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|e| e.as_str() == code)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "E_NOT_AUTHORIZED",
            Self::TakenOver => "E_TAKEN_OVER",
            Self::ConfirmRequired => "E_CONFIRM_REQUIRED",
            Self::ConfirmDenied => "E_CONFIRM_DENIED",
            Self::ElementStale => "E_ELEMENT_STALE",
            Self::FrameExpired => "E_FRAME_EXPIRED",
            Self::TargetNotFound => "E_TARGET_NOT_FOUND",
            Self::InjectFailed => "E_INJECT_FAILED",
            Self::InjectBlocked => "E_INJECT_BLOCKED",
            Self::VerifyFailed => "E_VERIFY_FAILED",
            Self::BudgetExceeded => "E_BUDGET_EXCEEDED",
            Self::PathUnavailable => "E_PATH_UNAVAILABLE",
            Self::PrivacyBlocked => "E_PRIVACY_BLOCKED",
            Self::ElevatedTarget => "E_ELEVATED_TARGET",
            Self::SensitiveTarget => "E_SENSITIVE_TARGET",
            Self::RepeatBlocked => "E_REPEAT_BLOCKED",
            Self::PlatformUnsupported => "E_PLATFORM_UNSUPPORTED",
            Self::Timeout => "E_TIMEOUT",
            Self::Uncertain => "E_UNCERTAIN",
            Self::DryRun => "E_DRY_RUN",
            Self::InvalidRequest => "E_INVALID_REQUEST",
            Self::NotImplemented => "E_NOT_IMPLEMENTED",
            Self::Internal => "E_INTERNAL",
        }
    }
}
impl Display for ErrorCode {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkydiveError {
    pub code: ErrorCode,
    pub message: String,
    pub retryable: bool,
}
impl SkydiveError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }
}
impl Display for SkydiveError {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for SkydiveError {}

pub type Result<T> = std::result::Result<T, SkydiveError>;
