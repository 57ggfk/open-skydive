//! Takeover lifecycle: an agent-driven layer above the session.
//!
//! The session decides whether the agent may drive the machine. The takeover decides
//! whether the takeover effect is on screen, and on which display. They are separate
//! because an agent must be able to keep the effect up across many tool calls and many
//! of its own turns, and to end it only when it judges the work is done.
//!
//! Nothing here runs on a timer. The takeover ends only because the agent asked,
//! because a human pressed the island button, or because the session was closed or
//! terminated.
use crate::types::{ErrorCode, Result, SkydiveError};
use serde::{Deserialize, Serialize};

/// Where the takeover effect is in its own lifecycle.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakeoverState {
    /// No takeover was ever started. An agent that never calls the takeover tools
    /// stays here, and sees the effect exactly as it did before this layer existed.
    Idle,
    /// The effect is on screen and stays on screen.
    Active,
    /// The agent suspended the effect; it is still on screen in its paused pose.
    Paused,
    /// The agent ended the takeover. The effect is gone.
    Ended,
}

impl TakeoverState {
    pub fn as_str(self) -> &'static str {
        match self {
            TakeoverState::Idle => "idle",
            TakeoverState::Active => "active",
            TakeoverState::Paused => "paused",
            TakeoverState::Ended => "ended",
        }
    }
    /// True when this state keeps the effect on screen.
    pub fn shows_effect(self) -> bool {
        matches!(self, TakeoverState::Active | TakeoverState::Paused)
    }
}

/// The takeover an agent drives explicitly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Takeover {
    state: TakeoverState,
    target: Option<String>,
}

impl Default for Takeover {
    fn default() -> Self {
        Self::new()
    }
}

impl Takeover {
    pub fn new() -> Self {
        Self {
            state: TakeoverState::Idle,
            target: None,
        }
    }

    pub fn state(&self) -> TakeoverState {
        self.state
    }

    /// The display the effect is drawn on, once a takeover has been started.
    pub fn target(&self) -> Option<&str> {
        self.target.as_deref()
    }

    /// Start the takeover on `display`. A finished takeover may be started again.
    pub fn start(&mut self, display: &str) -> Result<()> {
        self.require_display(display)?;
        self.state = TakeoverState::Active;
        self.target = Some(display.to_owned());
        Ok(())
    }

    /// Suspend the effect. Only a running takeover can be suspended.
    pub fn pause(&mut self) -> Result<()> {
        if self.state != TakeoverState::Active {
            return Err(invalid("only a running takeover can be paused"));
        }
        self.state = TakeoverState::Paused;
        Ok(())
    }

    /// Resume a suspended takeover. Nothing else resumes.
    pub fn resume(&mut self) -> Result<()> {
        if self.state != TakeoverState::Paused {
            return Err(invalid("only a paused takeover can be resumed"));
        }
        self.state = TakeoverState::Active;
        Ok(())
    }

    /// End the takeover. The effect leaves the screen.
    pub fn end(&mut self) -> Result<()> {
        if !self.state.shows_effect() {
            return Err(invalid("no takeover is running"));
        }
        self.state = TakeoverState::Ended;
        Ok(())
    }

    /// Move the effect to another display. The takeover keeps its state.
    pub fn retarget(&mut self, display: &str) -> Result<()> {
        if !self.state.shows_effect() {
            return Err(invalid("start a takeover before choosing a display"));
        }
        self.require_display(display)?;
        self.target = Some(display.to_owned());
        Ok(())
    }

    /// Force the takeover closed because the session went away.
    ///
    /// This is the only path that ends a takeover without the agent asking, and it
    /// exists so no effect is ever left on screen with no session behind it.
    pub fn force_end(&mut self) {
        if self.state.shows_effect() {
            self.state = TakeoverState::Ended;
        }
    }

    fn require_display(&self, display: &str) -> Result<()> {
        if display.trim().is_empty() {
            return Err(SkydiveError::new(
                ErrorCode::TargetNotFound,
                "displayId must not be empty",
            ));
        }
        Ok(())
    }
}

fn invalid(message: &str) -> SkydiveError {
    SkydiveError::new(ErrorCode::InvalidRequest, message)
}

/// The visual mode the HUD draws for one combination of takeover and session state.
///
/// The takeover decides whether the effect is on screen at all; the session decides
/// which pose it takes. A terminated session always wins, because a terminal session
/// must not leave an effect behind. An idle takeover falls back to the behaviour that
/// existed before this layer, so an agent that never calls the takeover tools sees
/// exactly what it saw before.
pub fn takeover_mode(
    takeover: TakeoverState,
    session_state: &str,
    preview: bool,
) -> crate::visual::Mode {
    use crate::visual::Mode;
    if session_state == "TERMINATED" {
        return Mode::Terminated;
    }
    match takeover {
        TakeoverState::Ended => Mode::Hidden,
        TakeoverState::Paused => Mode::Paused,
        TakeoverState::Active => match session_state {
            "PAUSED" => Mode::Paused,
            _ => Mode::Active,
        },
        TakeoverState::Idle => crate::visual::mode_for(session_state, preview),
    }
}

#[cfg(test)]
mod mode_tests {
    use super::*;
    use crate::visual::Mode;

    /// An agent that never calls a takeover tool sees exactly the old behaviour.
    #[test]
    fn an_idle_takeover_behaves_exactly_as_before() {
        assert_eq!(
            takeover_mode(TakeoverState::Idle, "ACTIVE", false),
            Mode::Active
        );
        assert_eq!(
            takeover_mode(TakeoverState::Idle, "PAUSED", false),
            Mode::Paused
        );
        assert_eq!(
            takeover_mode(TakeoverState::Idle, "TERMINATED", false),
            Mode::Terminated
        );
        assert_eq!(
            takeover_mode(TakeoverState::Idle, "DRY_RUN", false),
            Mode::Hidden
        );
        assert_eq!(
            takeover_mode(TakeoverState::Idle, "DRY_RUN", true),
            Mode::Preview
        );
    }

    /// A started takeover keeps the effect on screen whatever the session is doing,
    /// and a single step never changes it.
    #[test]
    fn a_started_takeover_keeps_the_effect_on_screen() {
        for session in ["ACTIVE", "DRY_RUN"] {
            for preview in [false, true] {
                assert_eq!(
                    takeover_mode(TakeoverState::Active, session, preview),
                    Mode::Active,
                    "a running takeover must stay visible in {session}"
                );
            }
        }
    }

    /// A human pausing the session still shows the paused pose, so the island button
    /// keeps priority over the agent.
    #[test]
    fn a_human_pause_still_shows_the_paused_pose() {
        assert_eq!(
            takeover_mode(TakeoverState::Active, "PAUSED", false),
            Mode::Paused
        );
        assert_eq!(
            takeover_mode(TakeoverState::Paused, "ACTIVE", false),
            Mode::Paused
        );
    }

    /// Ending the takeover takes the effect off the screen.
    #[test]
    fn an_ended_takeover_shows_nothing() {
        for session in ["ACTIVE", "PAUSED", "DRY_RUN"] {
            assert_eq!(
                takeover_mode(TakeoverState::Ended, session, false),
                Mode::Hidden
            );
        }
    }

    /// A terminated session forces the effect off the screen whatever the takeover says.
    #[test]
    fn a_terminated_session_wins_over_a_running_takeover() {
        for takeover in [
            TakeoverState::Active,
            TakeoverState::Paused,
            TakeoverState::Idle,
        ] {
            assert_eq!(
                takeover_mode(takeover, "TERMINATED", true),
                Mode::Terminated
            );
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn started() -> Takeover {
        let mut takeover = Takeover::new();
        takeover.start("\\\\.\\DISPLAY7").unwrap();
        takeover
    }

    /// A new takeover shows nothing and has no display, so an agent that never calls
    /// the takeover tools is unaffected by this layer.
    #[test]
    fn a_new_takeover_is_idle_and_shows_nothing() {
        let takeover = Takeover::new();
        assert_eq!(takeover.state(), TakeoverState::Idle);
        assert_eq!(takeover.target(), None);
        assert!(!takeover.state().shows_effect());
    }

    /// The agent drives the whole lifecycle, and nothing else does.
    #[test]
    fn the_agent_drives_start_pause_resume_and_end() {
        let mut takeover = Takeover::new();
        takeover.start("display-a").unwrap();
        assert_eq!(takeover.state(), TakeoverState::Active);
        assert!(takeover.state().shows_effect());
        assert_eq!(takeover.target(), Some("display-a"));

        takeover.pause().unwrap();
        assert_eq!(takeover.state(), TakeoverState::Paused);
        assert!(
            takeover.state().shows_effect(),
            "a paused takeover still shows"
        );

        takeover.resume().unwrap();
        assert_eq!(takeover.state(), TakeoverState::Active);

        takeover.end().unwrap();
        assert_eq!(takeover.state(), TakeoverState::Ended);
        assert!(!takeover.state().shows_effect());
    }

    /// Starting keeps the effect up until the agent ends it; a single step never ends
    /// it, because no transition in this module depends on a step completing.
    #[test]
    fn a_started_takeover_stays_on_until_the_agent_ends_it() {
        let mut takeover = started();
        for _ in 0..100 {
            assert_eq!(takeover.state(), TakeoverState::Active);
            assert!(takeover.state().shows_effect());
        }
        takeover.end().unwrap();
        assert!(!takeover.state().shows_effect());
    }

    /// Only a running takeover pauses, only a paused one resumes, and only a shown
    /// one ends. Everything else is refused, so a stray call cannot invent a state.
    #[test]
    fn every_transition_out_of_order_is_refused() {
        let mut idle = Takeover::new();
        assert!(idle.pause().is_err());
        assert!(idle.resume().is_err());
        assert!(idle.end().is_err());
        assert!(idle.retarget("display-b").is_err());
        assert_eq!(idle.state(), TakeoverState::Idle);

        let mut active = started();
        assert!(
            active.resume().is_err(),
            "a running takeover is not resumed"
        );
        assert_eq!(active.state(), TakeoverState::Active);

        let mut paused = started();
        paused.pause().unwrap();
        assert!(paused.pause().is_err());
        assert!(paused.end().is_ok(), "a paused takeover may be ended");
        assert_eq!(paused.state(), TakeoverState::Ended);

        let mut ended = started();
        ended.end().unwrap();
        assert!(ended.end().is_err());
        assert!(ended.pause().is_err());
        assert!(ended.resume().is_err());
        assert!(ended.retarget("display-b").is_err());
    }

    /// A finished takeover may be started again, so one session can carry several
    /// separate pieces of work.
    #[test]
    fn an_ended_takeover_can_be_started_again() {
        let mut takeover = started();
        takeover.end().unwrap();
        takeover.start("display-b").unwrap();
        assert_eq!(takeover.state(), TakeoverState::Active);
        assert_eq!(takeover.target(), Some("display-b"));
    }

    /// Switching display keeps the takeover where it is in its own lifecycle.
    #[test]
    fn retargeting_keeps_the_state_and_moves_the_display() {
        let mut takeover = started();
        takeover.retarget("display-b").unwrap();
        assert_eq!(takeover.state(), TakeoverState::Active);
        assert_eq!(takeover.target(), Some("display-b"));

        takeover.pause().unwrap();
        takeover.retarget("display-c").unwrap();
        assert_eq!(takeover.state(), TakeoverState::Paused);
        assert_eq!(takeover.target(), Some("display-c"));
    }

    /// An empty display id is refused and changes nothing.
    #[test]
    fn an_empty_display_id_is_refused() {
        let mut takeover = started();
        assert!(takeover.retarget("  ").is_err());
        assert_eq!(takeover.target(), Some("\\\\.\\DISPLAY7"));
        let mut idle = Takeover::new();
        assert!(idle.start("").is_err());
        assert_eq!(idle.state(), TakeoverState::Idle);
    }

    /// Closing the session takes the takeover down with it, so no effect is left
    /// behind with no session to answer for it.
    #[test]
    fn closing_the_session_forces_the_takeover_closed() {
        let mut takeover = started();
        takeover.force_end();
        assert_eq!(takeover.state(), TakeoverState::Ended);
        assert!(!takeover.state().shows_effect());

        let mut paused = started();
        paused.pause().unwrap();
        paused.force_end();
        assert_eq!(paused.state(), TakeoverState::Ended);

        // An idle takeover is not turned into a finished one by a session close.
        let mut idle = Takeover::new();
        idle.force_end();
        assert_eq!(idle.state(), TakeoverState::Idle);
    }
}
