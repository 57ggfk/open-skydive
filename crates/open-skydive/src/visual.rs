//! Native HUD view model. No frame pixels or input text are retained here.
use crate::types::{ErrorCode, Result, SkydiveError};
use serde_json::Value;

pub const ISLAND_WIDTH: i32 = 600;
pub const ISLAND_HEIGHT: i32 = 80;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HudState {
    pub text: String,
    pub pointer: Option<(i32, i32)>,
    pub click: bool,
}
impl Default for HudState {
    fn default() -> Self {
        Self {
            text: "Ready to assist".into(),
            pointer: None,
            click: false,
        }
    }
}
impl HudState {
    pub fn update(&mut self, args: &Value) -> Result<()> {
        let mut next = self.clone();
        if let Some(text) = args.get("text") {
            let text = text
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.chars().count() <= 256)
                .ok_or_else(|| invalid("text must contain 1..256 characters"))?;
            next.text = text.into();
        }
        if args.get("pointerX").is_some() || args.get("pointerY").is_some() {
            let coord = |name| {
                args.get(name)
                    .and_then(Value::as_i64)
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| {
                        invalid("pointerX and pointerY must both be physical-pixel integers")
                    })
            };
            next.pointer = Some((coord("pointerX")?, coord("pointerY")?));
        }
        next.click = match args.get("click") {
            Some(v) => v
                .as_bool()
                .ok_or_else(|| invalid("click must be boolean"))?,
            None => false,
        };
        *self = next;
        Ok(())
    }
}
fn invalid(message: &str) -> SkydiveError {
    SkydiveError::new(ErrorCode::InvalidRequest, message)
}
/// Island-local physical pixels. Non-button content never triggers a control.
pub fn control_at(x: i32, y: i32) -> Option<&'static str> {
    if !(12..68).contains(&y) {
        return None;
    }
    match x {
        448..=511 => Some("pause"),
        528..=591 => Some("terminate"),
        _ => None,
    }
}
/// A continuously changing cyan/violet border, bounded to one 1.8-second cycle.
pub fn border_color(now_ms: u64) -> (u8, u8, u8) {
    let wave = ((now_ms % 1800) as f64 / 1800.0 * std::f64::consts::TAU).sin();
    ((180.0 + 60.0 * wave) as u8, (130.0 - 60.0 * wave) as u8, 90)
}
