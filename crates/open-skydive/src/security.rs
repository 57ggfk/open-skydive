use crate::types::{ErrorCode, InputOrigin, Result, SkydiveError};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::{Arc, Mutex};
type HmacSha256 = Hmac<Sha256>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SignedLease {
    pub action_hash: String,
    pub epoch: u64,
    pub expires_at_mono_ms: u64,
    pub signature: String,
}
#[derive(Default)]
struct GateState {
    epoch: u64,
    taken_over: bool,
    drive_enabled: bool,
}
#[derive(Clone)]
pub struct Gate {
    key: [u8; 32],
    state: Arc<Mutex<GateState>>,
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
            state: Arc::new(Mutex::new(GateState::default())),
        }
    }
    pub fn epoch(&self) -> u64 {
        self.state.lock().expect("gate mutex poisoned").epoch
    }
    pub fn taken_over(&self) -> bool {
        self.state.lock().expect("gate mutex poisoned").taken_over
    }
    pub fn drive_enabled(&self) -> bool {
        self.state
            .lock()
            .expect("gate mutex poisoned")
            .drive_enabled
    }
    pub fn sign(&self, action: &[u8], expires_at_mono_ms: u64) -> SignedLease {
        let state = self.state.lock().expect("gate mutex poisoned");
        let hash = digest(action);
        let payload = payload(&hash, state.epoch, expires_at_mono_ms);
        let signature = self.mac(&payload);
        SignedLease {
            action_hash: hash,
            epoch: state.epoch,
            expires_at_mono_ms,
            signature: base64::engine::general_purpose::STANDARD.encode(signature),
        }
    }
    pub fn validate(&self, lease: &SignedLease, action: &[u8], now_mono_ms: u64) -> Result<()> {
        let state = self.state.lock().expect("gate mutex poisoned");
        if state.taken_over {
            return Err(SkydiveError::new(
                ErrorCode::TakenOver,
                "human input took control; automation is paused",
            ));
        }
        if lease.epoch != state.epoch {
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
            .map_err(|_| SkydiveError::new(ErrorCode::Unauthorized, "invalid lease signature"))
    }
    pub fn on_input(&self, origin: InputOrigin) -> bool {
        if origin == InputOrigin::Injected {
            return false;
        }
        let mut state = self.state.lock().expect("gate mutex poisoned");
        state.epoch = state.epoch.saturating_add(1);
        state.taken_over = true;
        state.drive_enabled = false;
        true
    }
    pub(crate) fn approve_drive_from_overlay(
        &self,
        origin: InputOrigin,
        approved: bool,
    ) -> Result<()> {
        if origin != InputOrigin::Human || !approved {
            return Err(SkydiveError::new(
                ErrorCode::ConfirmDenied,
                "drive authorization requires a physical human approval on the local overlay",
            ));
        }
        let mut state = self.state.lock().expect("gate mutex poisoned");
        state.epoch = state.epoch.saturating_add(1);
        state.taken_over = false;
        state.drive_enabled = true;
        Ok(())
    }
    pub fn revoke(&self) {
        let mut s = self.state.lock().expect("gate mutex poisoned");
        s.epoch = s.epoch.saturating_add(1);
        s.drive_enabled = false;
        s.taken_over = true;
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
