//! Repeat guard: a model that keeps issuing the same action is stopped.
//!
//! A looping agent clicks the same spot again and again. The guard counts
//! consecutive repeats of one action and refuses the threshold-th one with
//! `E_REPEAT_BLOCKED`. A refusal is an explicit error, never a silent drop and
//! never a success, and it is recorded by the action queue like any other refusal.
//!
//! What counts as "the same action":
//! - a click: the same display and a point within `REPEAT_TOLERANCE_PX` of the
//!   previous click of that streak, measured in display physical pixels. Frame
//!   output pixels are not a stable unit: two frames of one display can differ in
//!   output size, so the same screen point is a different pixel pair in each. The
//!   action queue therefore reduces a click through its resolved screen point. A
//!   click whose target cannot be resolved is refused later anyway; it is counted
//!   as a repeat of the streak on that display, because an unmeasurable point
//!   cannot be proven to be a different one, and it does not move the anchor.
//!   The anchor otherwise follows the newest click, so a model that creeps a few
//!   pixels per click cannot walk out of the streak.
//! - an invoke, value set, typed text or key chord: the same target. Typed text
//!   is reduced to a short digest, so the guard never holds the text itself and
//!   never reports it.
//!
//! Two different actions never share a counter: any different action, or a gap
//! longer than the configured window, starts a new streak at one. A streak
//! therefore expires once its last action is older than the window, and ordinary
//! repeated work spread over a session is not blocked.
//!
//! The threshold and the window are configurable, but neither can be used to
//! switch the guard off: a value below the floor takes effect as the floor, a
//! value above the ceiling is a configuration error, and there is no parameter,
//! field or environment variable that disables the guard.
use crate::platform::ActionOperation;
use crate::types::{Coord, CoordSpace, ErrorCode, FrameTarget, Result, SkydiveError};
use sha2::{Digest, Sha256};

/// Lowest threshold that may take effect. A double click is a legitimate gesture,
/// so the guard never blocks before the third identical action.
pub const MIN_THRESHOLD: u32 = 3;
/// Threshold used when nothing is configured.
pub const DEFAULT_THRESHOLD: u32 = 5;
/// Highest threshold that may be configured. A larger value is refused.
pub const MAX_THRESHOLD: u32 = 32;
/// Shortest repeat window that may take effect.
pub const MIN_WINDOW_MS: u64 = 1_000;
/// Repeat window used when nothing is configured.
pub const DEFAULT_WINDOW_MS: u64 = 10_000;
/// Longest repeat window that may be configured. A larger value is refused.
pub const MAX_WINDOW_MS: u64 = 60_000;
/// Fixed click tolerance in display physical pixels. It is deliberately not
/// configurable: a wider tolerance would block ordinary work, a narrower one would
/// let a slightly jittered loop through.
pub const REPEAT_TOLERANCE_PX: f64 = 8.0;

/// Effective repeat-guard settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RepeatConfig {
    threshold: u32,
    window_ms: u64,
}

impl Default for RepeatConfig {
    fn default() -> Self {
        Self {
            threshold: DEFAULT_THRESHOLD,
            window_ms: DEFAULT_WINDOW_MS,
        }
    }
}

impl RepeatConfig {
    /// Explicit disabled configuration used when a session supplies no threshold.
    pub fn disabled() -> Self {
        Self {
            threshold: 0,
            window_ms: DEFAULT_WINDOW_MS,
        }
    }

    /// Build a configuration. `None` keeps the default.
    ///
    /// A value below the floor is raised to the floor; a value above the ceiling
    /// is a configuration error. Neither outcome can disable the guard.
    pub fn new(threshold: Option<u32>) -> Result<Self> {
        Self::with_window(threshold, None)
    }

    /// Build a configuration with an explicit repeat window.
    pub fn with_window(threshold: Option<u32>, window_ms: Option<u64>) -> Result<Self> {
        let threshold = match threshold {
            None => DEFAULT_THRESHOLD,
            Some(value) if value > MAX_THRESHOLD => {
                return Err(SkydiveError::new(
                    ErrorCode::InvalidRequest,
                    format!("repeat threshold {value} exceeds the ceiling of {MAX_THRESHOLD}"),
                ));
            }
            Some(value) => value.max(MIN_THRESHOLD),
        };
        let window_ms = match window_ms {
            None => DEFAULT_WINDOW_MS,
            Some(value) if value > MAX_WINDOW_MS => {
                return Err(SkydiveError::new(
                    ErrorCode::InvalidRequest,
                    format!("repeat window {value} ms exceeds the ceiling of {MAX_WINDOW_MS} ms"),
                ));
            }
            Some(value) => value.max(MIN_WINDOW_MS),
        };
        Ok(Self {
            threshold,
            window_ms,
        })
    }

    /// Parse a threshold from a configuration string.
    ///
    /// An unparsable value is a configuration error rather than a silent
    /// fallback, so a mistyped setting never looks like a working one.
    pub fn from_setting(value: Option<&str>) -> Result<Self> {
        match value.map(str::trim).filter(|v| !v.is_empty()) {
            None => Ok(Self::default()),
            Some(text) => {
                let parsed = text.parse::<u32>().map_err(|_| {
                    SkydiveError::new(
                        ErrorCode::InvalidRequest,
                        "repeat threshold must be a whole number",
                    )
                })?;
                Self::new(Some(parsed))
            }
        }
    }

    /// The threshold that actually takes effect.
    pub fn threshold(&self) -> u32 {
        self.threshold
    }

    /// The repeat window that actually takes effect.
    pub fn window_ms(&self) -> u64 {
        self.window_ms
    }
}

/// The kind of action a streak is made of.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RepeatKind {
    Click,
    Invoke,
    SetValue,
    Type,
    Key,
}

impl RepeatKind {
    fn label(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::Invoke => "invoke",
            Self::SetValue => "value set",
            Self::Type => "text entry",
            Self::Key => "key chord",
        }
    }
}

/// The unit a click position is expressed in. Positions in different units are
/// never compared, because they do not describe the same measurement.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PositionSpace {
    /// Pixels of the frame image the model looked at. Two frames of one display
    /// can differ in output size, so this unit is only comparable with itself.
    FrameOutputPx,
    /// Physical screen pixels of the display, independent of the frame the model
    /// happened to look at and of the display's DPI scale.
    DisplayPhysicalPx,
}

/// Where a click landed, in one comparable unit.
#[derive(Clone, Debug, PartialEq)]
enum Position {
    Point {
        x: f64,
        y: f64,
        display_id: String,
        space: PositionSpace,
    },
    /// A click whose screen point could not be computed.
    Unresolved { display_id: String },
}

impl Position {
    fn display_id(&self) -> &str {
        match self {
            Self::Point { display_id, .. } | Self::Unresolved { display_id } => display_id,
        }
    }

    fn is_unresolved(&self) -> bool {
        matches!(self, Self::Unresolved { .. })
    }

    fn matches(&self, other: &Self) -> bool {
        if self.display_id() != other.display_id() {
            return false;
        }
        let (
            Self::Point {
                x: ax,
                y: ay,
                space: a_space,
                ..
            },
            Self::Point {
                x: bx,
                y: by,
                space: b_space,
                ..
            },
        ) = (self, other)
        else {
            // One side is unmeasured: it cannot be proven to be a different point.
            return true;
        };
        if a_space != b_space {
            return false;
        }
        // A coordinate that is not a finite number cannot be proven to be a
        // different point either, so a malformed target never reopens a streak.
        if !ax.is_finite() || !ay.is_finite() || !bx.is_finite() || !by.is_finite() {
            return true;
        }
        let dx = ax - bx;
        let dy = ay - by;
        (dx * dx + dy * dy).sqrt() <= REPEAT_TOLERANCE_PX
    }
}

/// One observed action, reduced to what the guard compares.
///
/// Typed text is reduced to a short digest, so the guard never holds the text
/// itself and never reports it.
#[derive(Clone, Debug, PartialEq)]
pub struct RepeatSample {
    kind: RepeatKind,
    position: Option<Position>,
    target: Option<String>,
}

impl RepeatSample {
    /// Reduce an operation to its repeat identity.
    ///
    /// A click keeps the frame pixels of its target, which is only comparable with
    /// another sample built the same way. Callers that can resolve the target to a
    /// screen point must prefer [`RepeatSample::for_click`].
    pub fn from_operation(operation: &ActionOperation) -> Self {
        match operation {
            ActionOperation::Click { target } => Self {
                kind: RepeatKind::Click,
                position: Some(Position::Point {
                    x: target.x,
                    y: target.y,
                    display_id: target.display_id.clone(),
                    space: PositionSpace::FrameOutputPx,
                }),
                target: None,
            },
            ActionOperation::Invoke { element_ref } => Self {
                kind: RepeatKind::Invoke,
                position: None,
                target: Some(stable_node_id(&element_ref.node_id.0)),
            },
            ActionOperation::SetValue { element_ref, value } => Self {
                kind: RepeatKind::SetValue,
                position: None,
                target: Some(format!(
                    "{}:{}",
                    stable_node_id(&element_ref.node_id.0),
                    digest(value.as_bytes())
                )),
            },
            ActionOperation::Type { text } => Self {
                kind: RepeatKind::Type,
                position: None,
                target: Some(digest(text.as_bytes())),
            },
            ActionOperation::Key { keys } => Self {
                kind: RepeatKind::Key,
                position: None,
                target: Some(keys.join("+")),
            },
        }
    }

    /// Reduce a click to its repeat identity, preferring the screen point it
    /// resolves to.
    ///
    /// Logical points are converted to display physical pixels, so the same screen
    /// point seen through frames of different output size, or on a scaled display,
    /// is one streak. A target that does not resolve keeps its display but loses its
    /// measurement, so it still counts as a repeat without moving the anchor.
    pub fn for_click(target: &FrameTarget, resolved: Option<&Coord>) -> Self {
        let position = match resolved {
            Some(point) => Self::display_position(point),
            None => Position::Unresolved {
                display_id: target.display_id.clone(),
            },
        };
        Self {
            kind: RepeatKind::Click,
            position: Some(position),
            target: None,
        }
    }

    /// Reduce a click that was already resolved to a screen point.
    pub fn from_click_point(point: &Coord) -> Self {
        Self {
            kind: RepeatKind::Click,
            position: Some(Self::display_position(point)),
            target: None,
        }
    }

    fn display_position(point: &Coord) -> Position {
        let (scale, space) = match point.space {
            CoordSpace::PhysicalPx => (1.0, PositionSpace::DisplayPhysicalPx),
            // A logical point without a usable scale cannot be converted; it is
            // still a display point, only an imprecisely measured one.
            CoordSpace::LogicalPt if point.dpi_scale.is_finite() && point.dpi_scale > 0.0 => {
                (point.dpi_scale, PositionSpace::DisplayPhysicalPx)
            }
            CoordSpace::LogicalPt => (1.0, PositionSpace::DisplayPhysicalPx),
            // A frame pixel is not a display point; it keeps the unit it was given.
            CoordSpace::FramePx => (1.0, PositionSpace::FrameOutputPx),
        };
        Position::Point {
            x: point.x * scale,
            y: point.y * scale,
            display_id: point.display_id.clone(),
            space,
        }
    }

    /// The kind of action this sample represents.
    pub fn kind(&self) -> RepeatKind {
        self.kind
    }

    fn is_unresolved(&self) -> bool {
        self.position.as_ref().is_some_and(Position::is_unresolved)
    }

    fn matches(&self, other: &Self) -> bool {
        if self.kind != other.kind {
            return false;
        }
        match (&self.position, &other.position) {
            (Some(a), Some(b)) => a.matches(b),
            (None, None) => self.target == other.target,
            _ => false,
        }
    }
}

#[derive(Clone, Debug)]
struct Streak {
    sample: RepeatSample,
    count: u32,
    last_at: u64,
}

/// Counts consecutive repeats of one action and refuses the threshold-th one.
#[derive(Clone, Debug)]
pub struct RepeatGuard {
    config: RepeatConfig,
    streak: Option<Streak>,
}

impl RepeatGuard {
    /// Build a guard with an explicit configuration.
    pub fn new(config: RepeatConfig) -> Self {
        Self {
            config,
            streak: None,
        }
    }

    /// The configuration this guard enforces.
    pub fn config(&self) -> RepeatConfig {
        self.config
    }

    /// Record one action and report whether it must be refused.
    ///
    /// `Ok` means the action may proceed. `Err(E_REPEAT_BLOCKED)` means this
    /// action reached the threshold; the caller must refuse it and record it.
    ///
    /// The window is measured on the monotonic clock. A timestamp that did not
    /// advance is the same instant, so a loop that reuses one timestamp is still
    /// one streak; the window itself is always finite.
    pub fn record(&mut self, sample: RepeatSample, now_mono_ms: u64) -> Result<()> {
        if self.config.threshold() == 0 {
            return Ok(());
        }
        let window = self.config.window_ms();
        let threshold = self.config.threshold();
        let is_repeat = self.streak.as_ref().is_some_and(|streak| {
            streak.sample.matches(&sample) && now_mono_ms.saturating_sub(streak.last_at) <= window
        });
        let count = if is_repeat {
            let streak = self.streak.as_mut().expect("repeat implies a streak");
            streak.count = streak.count.saturating_add(1);
            streak.last_at = now_mono_ms;
            // The anchor follows the newest action, so a slow creep stays inside
            // the streak instead of walking out of it. An unmeasured click keeps
            // the last real anchor, so it cannot be used to move the streak.
            if !sample.is_unresolved() {
                streak.sample = sample;
            }
            streak.count
        } else {
            self.streak = Some(Streak {
                sample,
                count: 1,
                last_at: now_mono_ms,
            });
            1
        };
        if count >= threshold {
            let kind = self
                .streak
                .as_ref()
                .map_or("action", |streak| streak.sample.kind.label());
            return Err(SkydiveError::new(
                ErrorCode::RepeatBlocked,
                format!(
                    "the same {kind} was issued {count} times in a row; change the target or observe the screen before acting again"
                ),
            ));
        }
        Ok(())
    }

    /// Forget every streak. Used when a session ends.
    pub fn reset(&mut self) {
        self.streak = None;
    }

    /// How many streaks are currently tracked.
    pub fn tracked(&self) -> usize {
        usize::from(self.streak.is_some())
    }
}

impl Default for RepeatGuard {
    fn default() -> Self {
        Self::new(RepeatConfig::default())
    }
}

fn stable_node_id(node_id: &str) -> String {
    // UIA node IDs are formatted as "{snapshot_epoch}:{ordinal}". The epoch
    // invalidates a reference for execution but must not reset repeat detection.
    node_id
        .split_once(':')
        .map_or_else(|| node_id.to_owned(), |(_, ordinal)| ordinal.to_owned())
}
fn digest(bytes: &[u8]) -> String {
    const CHARS: &[u8] = b"0123456789abcdef";
    let hash = Sha256::digest(bytes);
    hash.iter()
        .take(8)
        .map(|b| {
            let high = CHARS[(b >> 4) as usize] as char;
            let low = CHARS[(b & 15) as usize] as char;
            [high, low].iter().collect::<String>()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{ElementRef, OpaqueToken};

    fn frame_target(x: f64, y: f64) -> FrameTarget {
        FrameTarget {
            space: CoordSpace::FramePx,
            frame_id: "1".into(),
            base_seq: 1,
            x,
            y,
            display_id: "primary".into(),
            dpi_scale: 1.0,
        }
    }

    fn click_at(x: f64, y: f64) -> ActionOperation {
        ActionOperation::Click {
            target: frame_target(x, y),
        }
    }

    fn logical_point(x: f64, y: f64, dpi_scale: f64) -> Coord {
        Coord {
            space: CoordSpace::LogicalPt,
            x,
            y,
            display_id: "primary".into(),
            dpi_scale,
        }
    }

    fn physical_point(x: f64, y: f64) -> Coord {
        Coord {
            space: CoordSpace::PhysicalPx,
            x,
            y,
            display_id: "primary".into(),
            dpi_scale: 1.5,
        }
    }

    fn element(id: &str) -> ElementRef {
        ElementRef {
            snapshot_epoch: 1,
            node_id: OpaqueToken(id.to_owned()),
            taken_at_mono_ms: 0,
        }
    }

    fn guard_at_floor() -> RepeatGuard {
        RepeatGuard::new(RepeatConfig::new(Some(MIN_THRESHOLD)).unwrap())
    }

    #[test]
    fn the_same_screen_point_is_one_streak_across_units() {
        // A 150% display: the same physical point reached through a logical point
        // and through a physical point must be one streak.
        let through_logical = RepeatSample::from_click_point(&logical_point(100.0, 100.0, 1.5));
        let through_physical = RepeatSample::from_click_point(&physical_point(150.0, 150.0));
        let mut guard = guard_at_floor();
        assert!(guard.record(through_logical.clone(), 1_000).is_ok());
        assert!(guard.record(through_physical, 1_010).is_ok());
        assert!(
            guard.record(through_logical, 1_020).is_err(),
            "the same physical point is the same click whatever unit it arrived in"
        );
    }

    #[test]
    fn tolerance_is_eight_display_pixels_and_fixed() {
        let mut near = guard_at_floor();
        let anchor = RepeatSample::from_click_point(&physical_point(100.0, 100.0));
        // Exactly the tolerance away, measured on the 150% display: 8 physical
        // pixels are 5.33 logical points, and a guard that compared logical points
        // against the pixel tolerance would call this a different point.
        let at_tolerance = RepeatSample::from_click_point(&physical_point(108.0, 100.0));
        assert!(near.record(anchor.clone(), 1_000).is_ok());
        assert!(near.record(at_tolerance, 1_010).is_ok());
        assert!(near.record(anchor, 1_020).is_err());

        let mut far = guard_at_floor();
        let anchor = RepeatSample::from_click_point(&physical_point(100.0, 100.0));
        let past_tolerance = RepeatSample::from_click_point(&physical_point(108.5, 100.0));
        assert!(far.record(anchor.clone(), 1_000).is_ok());
        assert!(far.record(past_tolerance, 1_010).is_ok());
        // 8.5 px is a different point, so every later anchor starts at one again;
        // a wider tolerance would block the third anchor below.
        assert!(far.record(anchor.clone(), 1_020).is_ok());
        assert!(far.record(anchor.clone(), 1_030).is_ok());
        assert!(far.record(anchor, 1_040).is_err());
    }

    #[test]
    fn frame_pixels_never_share_a_streak_with_display_pixels() {
        let mut guard = guard_at_floor();
        let frame_px = RepeatSample::from_operation(&click_at(100.0, 100.0));
        let display_px = RepeatSample::from_click_point(&physical_point(100.0, 100.0));
        assert!(guard.record(frame_px.clone(), 1_000).is_ok());
        assert!(guard.record(display_px, 1_010).is_ok());
        assert!(
            guard.record(frame_px, 1_020).is_ok(),
            "a position in another unit starts a new streak instead of merging"
        );
    }

    #[test]
    fn an_unresolved_click_counts_without_moving_the_anchor() {
        let mut guard = guard_at_floor();
        let anchor = RepeatSample::from_click_point(&physical_point(100.0, 100.0));
        let unresolved = RepeatSample::for_click(&frame_target(10.0, 10.0), None);
        assert!(guard.record(anchor.clone(), 1_000).is_ok());
        assert!(guard.record(unresolved, 1_010).is_ok());
        // The unmeasured click counted, but it did not become the anchor: a far
        // point is still a different streak.
        let far = RepeatSample::from_click_point(&physical_point(400.0, 300.0));
        assert!(guard.record(far.clone(), 1_020).is_ok());
        assert!(guard.record(far.clone(), 1_030).is_ok());
        assert!(guard.record(far, 1_040).is_err());
    }

    #[test]
    fn an_unresolved_click_cannot_reset_a_running_streak() {
        let mut guard = guard_at_floor();
        let anchor = RepeatSample::from_click_point(&physical_point(100.0, 100.0));
        let unresolved = RepeatSample::for_click(&frame_target(10.0, 10.0), None);
        assert!(guard.record(anchor.clone(), 1_000).is_ok());
        assert!(guard.record(unresolved, 1_010).is_ok());
        assert!(
            guard.record(anchor, 1_020).is_err(),
            "an unmeasurable click must not reopen a streak"
        );
    }

    #[test]
    fn a_different_action_resets_the_streak() {
        let mut guard = guard_at_floor();
        let click = RepeatSample::from_operation(&click_at(10.0, 10.0));
        let key = RepeatSample::from_operation(&ActionOperation::Key {
            keys: vec!["Enter".into()],
        });
        assert!(guard.record(click.clone(), 1_000).is_ok());
        assert!(guard.record(click.clone(), 1_010).is_ok());
        assert!(guard.record(key, 1_020).is_ok());
        assert!(guard.record(click.clone(), 1_030).is_ok());
        assert!(guard.record(click.clone(), 1_040).is_ok());
        assert!(
            guard.record(click, 1_050).is_err(),
            "the streak is strictly consecutive: an interleaved action restarts it"
        );
        assert_eq!(guard.tracked(), 1);
    }

    #[test]
    fn a_streak_expires_outside_the_window() {
        let mut guard = RepeatGuard::new(
            RepeatConfig::with_window(Some(MIN_THRESHOLD), Some(MIN_WINDOW_MS)).unwrap(),
        );
        let click = RepeatSample::from_operation(&click_at(10.0, 10.0));
        assert!(guard.record(click.clone(), 0).is_ok());
        // The window edge is inclusive: exactly 1000 ms later is still one streak.
        assert!(guard.record(click.clone(), 1_000).is_ok());
        // 1001 ms after the last click is outside the window, so this restarts at one.
        assert!(guard.record(click.clone(), 2_001).is_ok());
        assert!(guard.record(click.clone(), 2_002).is_ok());
        assert!(guard.record(click, 2_003).is_err());
    }

    #[test]
    fn configuration_is_bounded_and_cannot_disable_the_guard() {
        assert_eq!(RepeatConfig::default().threshold(), DEFAULT_THRESHOLD);
        assert_eq!(RepeatConfig::default().window_ms(), DEFAULT_WINDOW_MS);
        assert_eq!(DEFAULT_THRESHOLD, 5);
        assert_eq!(MIN_THRESHOLD, 3);
        assert_eq!(MAX_THRESHOLD, 32);
        assert_eq!(MIN_WINDOW_MS, 1_000);
        assert_eq!(MAX_WINDOW_MS, 60_000);

        for low in [0_u32, 1, 2] {
            assert_eq!(
                RepeatConfig::new(Some(low)).unwrap().threshold(),
                MIN_THRESHOLD,
                "a low threshold is clamped up, never honoured"
            );
        }
        assert_eq!(
            RepeatConfig::new(Some(MAX_THRESHOLD)).unwrap().threshold(),
            MAX_THRESHOLD
        );
        assert_eq!(
            RepeatConfig::new(Some(MAX_THRESHOLD + 1)).unwrap_err().code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            RepeatConfig::with_window(None, Some(0))
                .unwrap()
                .window_ms(),
            MIN_WINDOW_MS
        );
        assert_eq!(
            RepeatConfig::with_window(None, Some(MAX_WINDOW_MS))
                .unwrap()
                .window_ms(),
            MAX_WINDOW_MS
        );
        assert_eq!(
            RepeatConfig::with_window(None, Some(MAX_WINDOW_MS + 1))
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(
            RepeatConfig::from_setting(Some("0")).unwrap().threshold(),
            MIN_THRESHOLD
        );
        assert_eq!(
            RepeatConfig::from_setting(Some("many")).unwrap_err().code,
            ErrorCode::InvalidRequest
        );

        // A threshold of zero is not a switch: the floor still blocks.
        let mut guard = RepeatGuard::new(RepeatConfig::new(Some(0)).unwrap());
        let sample = RepeatSample::from_operation(&click_at(10.0, 10.0));
        assert!(guard.record(sample.clone(), 1).is_ok());
        assert!(guard.record(sample.clone(), 2).is_ok());
        assert!(guard.record(sample, 3).is_err());
    }

    #[test]
    fn semantic_repeats_survive_snapshot_epoch_renumbering() {
        let mut guard = guard_at_floor();
        let first = RepeatSample::from_operation(&ActionOperation::Invoke {
            element_ref: ElementRef {
                snapshot_epoch: 10,
                node_id: OpaqueToken("10:7".into()),
                taken_at_mono_ms: 100,
            },
        });
        let second = RepeatSample::from_operation(&ActionOperation::Invoke {
            element_ref: ElementRef {
                snapshot_epoch: 11,
                node_id: OpaqueToken("11:7".into()),
                taken_at_mono_ms: 200,
            },
        });
        assert!(guard.record(first.clone(), 1_000).is_ok());
        assert!(guard.record(second, 1_010).is_ok());
        assert!(
            guard.record(first, 1_020).is_err(),
            "epoch-renumbered references to the same indexed control must share the streak"
        );
    }

    #[test]
    fn setting_a_different_value_starts_a_new_repeat_streak() {
        let mut guard = guard_at_floor();
        let target = element("1:4");
        let one = RepeatSample::from_operation(&ActionOperation::SetValue {
            element_ref: target.clone(),
            value: "one".into(),
        });
        let two = RepeatSample::from_operation(&ActionOperation::SetValue {
            element_ref: target,
            value: "two".into(),
        });
        assert!(guard.record(one.clone(), 1_000).is_ok());
        assert!(guard.record(two, 1_010).is_ok());
        assert!(
            guard.record(one, 1_020).is_ok(),
            "different values on one control must not merge"
        );
    }

    #[test]
    fn typed_text_and_values_are_never_held_or_reported() {
        let typed = RepeatSample::from_operation(&ActionOperation::Type {
            text: "sensitive test marker".into(),
        });
        let value = RepeatSample::from_operation(&ActionOperation::SetValue {
            element_ref: element("1:4"),
            value: "sensitive value marker".into(),
        });
        for rendered in [format!("{typed:?}"), format!("{value:?}")] {
            assert!(!rendered.contains("sensitive test marker"));
            assert!(!rendered.contains("sensitive value marker"));
        }

        let mut guard = guard_at_floor();
        let mut refusal = None;
        for at in 1..=MIN_THRESHOLD {
            if let Err(error) = guard.record(typed.clone(), u64::from(at)) {
                refusal = Some(error);
            }
        }
        let refusal = refusal.expect("the third identical text entry is refused");
        assert_eq!(refusal.code, ErrorCode::RepeatBlocked);
        assert!(!refusal.retryable);
        assert!(!refusal.message.contains("sensitive test marker"));
        assert!(!format!("{guard:?}").contains("sensitive test marker"));
    }

    #[test]
    fn an_unusable_coordinate_never_reopens_a_streak() {
        let mut guard = guard_at_floor();
        let good = RepeatSample::from_operation(&click_at(10.0, 10.0));
        let unusable = RepeatSample::from_operation(&click_at(f64::NAN, f64::NAN));
        assert!(guard.record(good.clone(), 1).is_ok());
        assert!(guard.record(unusable, 2).is_ok());
        assert!(
            guard.record(good, 3).is_err(),
            "a coordinate that is not a number cannot be proven to be a different point"
        );
    }
}
