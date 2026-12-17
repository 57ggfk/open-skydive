use crate::types::{ErrorCode, InputOrigin, Result, SkydiveError};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedLease {
    pub action_hash: String,
    pub epoch: u64,
    pub expires_at_mono_ms: u64,
    pub signature: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct GateStatus {
    pub state: String,
    pub stop_reason: Option<String>,
    pub stop_at_mono_ms: Option<u64>,
    pub epoch: u64,
    pub drive_enabled: bool,
    pub resumable: bool,
}

#[derive(Default)]
struct GateState {
    epoch: AtomicU64,
    /// Physical input pauses the session only when the caller opted in.
    pause_on_human_input: std::sync::atomic::AtomicBool,
    /// Set when the agent opened the session; per-action interface confirmation is not required.
    agent_session: std::sync::atomic::AtomicBool,
    /// status in the low byte, stable stop reason id in the next byte.
    control: AtomicU64,
    stop_at_mono_ms: AtomicU64,
}
#[derive(Clone)]
pub struct Gate {
    key: [u8; 32],
    state: Arc<GateState>,
}
impl Default for Gate {
    fn default() -> Self {
        Self::new()
    }
}
impl Gate {
    pub fn new() -> Self {
        let mut key = [0_u8; 32];
        getrandom::fill(&mut key).expect("operating system entropy is required");
        Self {
            key,
            state: Arc::new(GateState {
                control: AtomicU64::new(0),
                pause_on_human_input: std::sync::atomic::AtomicBool::new(false),
                agent_session: std::sync::atomic::AtomicBool::new(false),
                stop_at_mono_ms: AtomicU64::new(u64::MAX),
                ..GateState::default()
            }),
        }
    }
    pub fn epoch(&self) -> u64 {
        self.state.epoch.load(Ordering::Acquire)
    }
    fn status_code(&self) -> u8 {
        (self.state.control.load(Ordering::Acquire) & 0xff) as u8
    }
    /// Open the drive capability for a session created by the agent.
    ///
    /// The product records conversation policy separately; no interface card, timer or
    /// physical approval is required before driving starts.
    pub fn enable_agent_drive(&self) {
        self.state.agent_session.store(true, Ordering::Release);
        loop {
            let current = self.state.control.load(Ordering::Acquire);
            if (current & 0xff) as u8 == 3 {
                return;
            }
            if self
                .state
                .control
                .compare_exchange(
                    current,
                    Self::control_value(1, 0),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                self.state.epoch.fetch_add(1, Ordering::AcqRel);
                self.state
                    .stop_at_mono_ms
                    .store(u64::MAX, Ordering::Release);
                return;
            }
        }
    }
    /// True when the session was opened by the agent and needs no interface confirmation.
    pub fn agent_session(&self) -> bool {
        self.state.agent_session.load(Ordering::Acquire)
    }
    pub fn set_pause_on_human_input(&self, enabled: bool) {
        self.state
            .pause_on_human_input
            .store(enabled, Ordering::Release);
    }
    pub fn taken_over(&self) -> bool {
        self.status_code() >= 2
    }
    pub fn drive_enabled(&self) -> bool {
        self.status_code() == 1
    }
    /// Read the safety state using atomic loads; safe on the low-level input path.
    pub fn status(&self) -> GateStatus {
        let control = self.state.control.load(Ordering::Acquire);
        let status = (control & 0xff) as u8;
        let reason = match ((control >> 8) & 0xff) as u8 {
            1 => Some("human_input".to_owned()),
            2 => Some("double_escape".to_owned()),
            3 => Some("tray_stop".to_owned()),
            4 => Some("session_close".to_owned()),
            5 => Some("physical_input".to_owned()),
            6 => Some("card_stop".to_owned()),
            7 => Some("agent_pause".to_owned()),
            8 => Some("agent_terminate".to_owned()),
            9 => Some("hud_pause".to_owned()),
            10 => Some("hud_terminate".to_owned()),
            _ => None,
        };
        let stopped_at = self.state.stop_at_mono_ms.load(Ordering::Acquire);
        GateStatus {
            state: match status {
                3 => "TERMINATED",
                2 => "PAUSED",
                1 => "ACTIVE",
                _ => "DRY_RUN",
            }
            .to_owned(),
            stop_reason: reason,
            stop_at_mono_ms: (stopped_at != u64::MAX).then_some(stopped_at),
            epoch: self.epoch(),
            drive_enabled: status == 1,
            resumable: status != 3,
        }
    }
    fn reason_id(reason: &str) -> u8 {
        match reason {
            "human_input" => 1,
            "double_escape" => 2,
            "tray_stop" => 3,
            "session_close" => 4,
            "physical_input" => 5,
            "card_stop" => 6,
            "agent_pause" => 7,
            "agent_terminate" => 8,
            "hud_pause" => 9,
            "hud_terminate" => 10,
            _ => 1,
        }
    }
    fn control_value(status: u8, reason: u8) -> u64 {
        u64::from(status) | (u64::from(reason) << 8)
    }
    /// Resume a paused session.
    ///
    /// Only PAUSED resumes: a terminated session can never be resumed, and an already
    /// active one is not a resume. The epoch advances, so every lease signed before the
    /// pause stays invalid and the next action must be signed afresh.
    pub fn resume(&self) -> Result<()> {
        loop {
            let current = self.state.control.load(Ordering::Acquire);
            match (current & 0xff) as u8 {
                2 => {}
                3 => {
                    return Err(SkydiveError::new(
                        ErrorCode::ConfirmDenied,
                        "a terminated session cannot be resumed; open a new session",
                    ));
                }
                _ => {
                    return Err(SkydiveError::new(
                        ErrorCode::InvalidRequest,
                        "only a paused session can be resumed",
                    ));
                }
            }
            if self
                .state
                .control
                .compare_exchange(
                    current,
                    Self::control_value(1, 0),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                self.state.epoch.fetch_add(1, Ordering::AcqRel);
                self.state
                    .stop_at_mono_ms
                    .store(u64::MAX, Ordering::Release);
                return Ok(());
            }
        }
    }
    /// Enter an explicit paused state, without waiting for a mutex.
    pub fn pause_at(&self, reason: &str, now_mono_ms: u64) {
        loop {
            let current = self.state.control.load(Ordering::Acquire);
            if (current & 0xff) as u8 == 3 {
                return;
            }
            let next = Self::control_value(2, Self::reason_id(reason));
            if self
                .state
                .control
                .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.state.epoch.fetch_add(1, Ordering::AcqRel);
                self.state
                    .stop_at_mono_ms
                    .store(now_mono_ms, Ordering::Release);
                return;
            }
        }
    }
    /// Enter an irreversible terminal state for this session.
    pub fn terminate_at(&self, reason: &str, now_mono_ms: u64) {
        loop {
            let current = self.state.control.load(Ordering::Acquire);
            if (current & 0xff) as u8 == 3 {
                return;
            }
            let next = Self::control_value(3, Self::reason_id(reason));
            if self
                .state
                .control
                .compare_exchange(current, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                self.state.epoch.fetch_add(1, Ordering::AcqRel);
                self.state
                    .stop_at_mono_ms
                    .store(now_mono_ms, Ordering::Release);
                return;
            }
        }
    }
    pub fn sign(&self, action: &[u8], expires_at_mono_ms: u64) -> SignedLease {
        let epoch = self.epoch();
        let hash = digest(action);
        let payload = payload(&hash, epoch, expires_at_mono_ms);
        let signature = self.mac(&payload);
        SignedLease {
            action_hash: hash,
            epoch,
            expires_at_mono_ms,
            signature: base64::engine::general_purpose::STANDARD.encode(signature),
        }
    }
    pub fn validate(&self, lease: &SignedLease, action: &[u8], now_mono_ms: u64) -> Result<()> {
        if self.taken_over() {
            return Err(SkydiveError::new(
                ErrorCode::TakenOver,
                "human input took control; automation is paused",
            ));
        }
        if lease.epoch != self.epoch() {
            return Err(SkydiveError::new(
                ErrorCode::Unauthorized,
                "lease epoch is stale",
            ));
        }
        if now_mono_ms > lease.expires_at_mono_ms {
            return Err(SkydiveError::new(ErrorCode::Unauthorized, "lease expired"));
        }
        let hash = digest(action);
        if hash != lease.action_hash {
            return Err(SkydiveError::new(
                ErrorCode::Unauthorized,
                "lease does not authorize this action",
            ));
        }
        let signature = base64::engine::general_purpose::STANDARD
            .decode(&lease.signature)
            .map_err(|_| SkydiveError::new(ErrorCode::Unauthorized, "malformed lease signature"))?;
        let mut mac = HmacSha256::new_from_slice(&self.key)
            .map_err(|_| SkydiveError::new(ErrorCode::Internal, "invalid signing key"))?;
        mac.update(&payload(
            &lease.action_hash,
            lease.epoch,
            lease.expires_at_mono_ms,
        ));
        mac.verify_slice(&signature)
            .map_err(|_| SkydiveError::new(ErrorCode::Unauthorized, "invalid lease signature"))?;
        if self.taken_over() || lease.epoch != self.epoch() {
            return Err(SkydiveError::new(
                ErrorCode::TakenOver,
                "human input took control while the lease was being checked",
            ));
        }
        Ok(())
    }
    pub fn on_input(&self, origin: InputOrigin) -> bool {
        self.on_input_at(origin, "human_input", 0)
    }
    /// Hook-thread variant which stamps the input's monotonic timestamp.
    pub fn on_input_at(&self, origin: InputOrigin, reason: &str, now_mono_ms: u64) -> bool {
        if origin == InputOrigin::Injected
            || !self.state.pause_on_human_input.load(Ordering::Acquire)
        {
            return false;
        }
        self.pause_at(reason, now_mono_ms);
        true
    }
    #[cfg(test)]
    pub(crate) fn approve_drive_from_overlay(
        &self,
        origin: InputOrigin,
        approved: bool,
    ) -> Result<()> {
        self.approve_drive_from_overlay_at(origin, approved, None)
    }

    /// Legacy overlay approval, reachable only from the deprecated consent-card path.
    ///
    /// An agent session never reaches this: it is drive-capable from `session_open`, and
    /// pause is resumed with `Gate::resume`.
    ///
    /// Apply a physical approval, optionally bound to the epoch the hook observed
    /// when the approval gesture landed.
    ///
    /// With `expected_epoch` set, any human input that arrived after the gesture
    /// moved the epoch and the approval is refused, so an approval can never
    /// overwrite a pause that happened in the meantime.
    #[allow(dead_code)]
    pub(crate) fn approve_drive_from_overlay_at(
        &self,
        origin: InputOrigin,
        approved: bool,
        expected_epoch: Option<u64>,
    ) -> Result<()> {
        if origin != InputOrigin::Human || !approved {
            return Err(SkydiveError::new(
                ErrorCode::ConfirmDenied,
                "legacy overlay path only: this approval is unreachable for an agent session, which is drive-capable as soon as it is opened",
            ));
        }
        loop {
            if let Some(expected) = expected_epoch
                && self.epoch() != expected
            {
                return Err(SkydiveError::new(
                    ErrorCode::ConfirmDenied,
                    "human input arrived after the approval gesture; automation stays paused",
                ));
            }
            let current = self.state.control.load(Ordering::Acquire);
            if (current & 0xff) as u8 == 3 {
                return Err(SkydiveError::new(
                    ErrorCode::ConfirmDenied,
                    "a terminated session cannot be resumed; open a new session",
                ));
            }
            if self
                .state
                .control
                .compare_exchange(
                    current,
                    Self::control_value(1, 0),
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok()
            {
                let resulting_epoch = self.state.epoch.fetch_add(1, Ordering::AcqRel) + 1;
                self.state
                    .stop_at_mono_ms
                    .store(u64::MAX, Ordering::Release);
                if expected_epoch
                    .is_some_and(|expected| resulting_epoch != expected.saturating_add(1))
                {
                    self.pause_at("human_input", 0);
                    return Err(SkydiveError::new(
                        ErrorCode::ConfirmDenied,
                        "human input raced with approval; automation stays paused",
                    ));
                }
                return Ok(());
            }
        }
    }
    pub fn revoke(&self) {
        self.terminate_at("session_close", 0);
    }
    fn mac(&self, data: &[u8]) -> Vec<u8> {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts any key size");
        mac.update(data);
        mac.finalize().into_bytes().to_vec()
    }
}
fn digest(bytes: &[u8]) -> String {
    let hash = Sha256::digest(bytes);
    hash.iter().map(|b| format!("{b:02x}")).collect()
}
fn payload(hash: &str, epoch: u64, expires: u64) -> Vec<u8> {
    format!("{hash}:{epoch}:{expires}").into_bytes()
}

pub fn action_fingerprint(bytes: &[u8]) -> String {
    digest(bytes).chars().take(12).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn approval_from_old_epoch_cannot_overwrite_a_new_human_pause() {
        let gate = Gate::new();
        gate.set_pause_on_human_input(true);
        let approval_epoch = gate.epoch();
        gate.on_input_at(InputOrigin::Human, "human_input", 10);
        let error = gate
            .approve_drive_from_overlay_at(InputOrigin::Human, true, Some(approval_epoch))
            .unwrap_err();
        assert_eq!(error.code, ErrorCode::ConfirmDenied);
        assert_eq!(gate.status().state, "PAUSED");
        assert!(!gate.drive_enabled());
    }

    #[test]
    fn terminal_state_cannot_be_resumed_by_any_approval_signal() {
        let gate = Gate::new();
        gate.terminate_at("double_escape", 10);
        for (origin, approved) in [
            (InputOrigin::Human, true),
            (InputOrigin::Injected, true),
            (InputOrigin::Human, false),
        ] {
            assert_eq!(
                gate.approve_drive_from_overlay(origin, approved)
                    .unwrap_err()
                    .code,
                ErrorCode::ConfirmDenied
            );
        }
        let status = gate.status();
        assert_eq!(status.state, "TERMINATED");
        assert!(!status.drive_enabled);
        assert!(!status.resumable);
    }
}
