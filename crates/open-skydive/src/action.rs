use crate::{
    frame::FrameService,
    platform::{ActionOperation, InputInjector, SignedAction},
    security::Gate,
    types::{Coord, ErrorCode, InputOrigin, Result, SkydiveError},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ActionState {
    Queued,
    Gated,
    Confirming,
    Confirmed,
    FreshnessCheck,
    Executing,
    Verifying,
    Done,
    Denied,
    StaleRefused,
    Failed,
    Uncertain,
    Aborted,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64,
    pub at_mono_ms: u64,
    pub action_id: String,
    pub state: ActionState,
    pub outcome: Option<String>,
    pub frame_seq: Option<u64>,
    pub epoch: u64,
}
#[derive(Default)]
pub struct AuditLog {
    entries: Vec<AuditEntry>,
}
impl AuditLog {
    pub fn append(
        &mut self,
        at: u64,
        id: &str,
        state: ActionState,
        outcome: Option<String>,
        frame: Option<u64>,
        epoch: u64,
    ) {
        let seq = self.entries.last().map_or(1, |e| e.seq + 1);
        if self.entries.len() >= 4096 {
            self.entries.remove(0);
        }
        self.entries.push(AuditEntry {
            seq,
            at_mono_ms: at,
            action_id: id.into(),
            state,
            outcome,
            frame_seq: frame,
            epoch,
        });
    }
    pub fn entries(&self) -> &[AuditEntry] {
        &self.entries
    }
}
#[derive(Clone, Serialize, Deserialize)]
pub struct ActionRequest {
    pub id: String,
    pub idempotency_key: String,
    pub operation: ActionOperation,
    pub base_seq: Option<u64>,
    pub snapshot_epoch: Option<u64>,
    pub semantic_role: Option<String>,
    pub semantic_name: Option<String>,
    pub requires_confirm: bool,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActionRecord {
    pub id: String,
    pub status: ActionState,
    pub error_code: Option<String>,
    pub resolved: Option<Coord>,
}
#[derive(Clone, Debug)]
pub struct ActionContext {
    pub current_seq: u64,
    pub current_snapshot_epoch: u64,
    pub screen_changed_ratio: f32,
    pub now_mono_ms: u64,
    pub human_confirmed: bool,
    pub input_origin: InputOrigin,
}
#[derive(Default)]
struct QueueState {
    by_id: HashMap<String, ActionRecord>,
    by_key: HashMap<String, (String, Vec<u8>)>,
    audit: AuditLog,
}
#[derive(Clone)]
pub struct ActionQueue {
    inner: Arc<Mutex<QueueState>>,
    gate: Gate,
}
impl ActionQueue {
    pub fn new(gate: Gate) -> Self {
        Self {
            inner: Arc::new(Mutex::new(QueueState::default())),
            gate,
        }
    }
    pub fn submit(
        &self,
        request: ActionRequest,
        frames: &FrameService,
        ctx: ActionContext,
    ) -> Result<ActionRecord> {
        self.execute(request, frames, ctx, None)
    }
    pub fn execute(
        &self,
        request: ActionRequest,
        frames: &FrameService,
        ctx: ActionContext,
        injector: Option<&dyn InputInjector>,
    ) -> Result<ActionRecord> {
        let mut s = self
            .inner
            .lock()
            .map_err(|_| SkydiveError::new(ErrorCode::Internal, "action executor unavailable"))?;
        if request.id.is_empty()
            || request.id.len() > 128
            || request.idempotency_key.is_empty()
            || request.idempotency_key.len() > 128
        {
            return Err(SkydiveError::new(
                ErrorCode::InvalidRequest,
                "action ids must be 1..128 characters",
            ));
        }
        let bytes = serde_json::to_vec(&request.operation)
            .map_err(|_| SkydiveError::new(ErrorCode::InvalidRequest, "invalid action"))?;
        if let Some((id, prior)) = s.by_key.get(&request.idempotency_key) {
            if prior != &bytes {
                return Err(SkydiveError::new(
                    ErrorCode::InvalidRequest,
                    "idempotency key is bound to a different action",
                ));
            }
            return s.by_id.get(id).cloned().ok_or_else(|| {
                SkydiveError::new(ErrorCode::Internal, "action ledger inconsistent")
            });
        }
        if s.by_id.len() >= 4096 {
            return Err(SkydiveError::new(
                ErrorCode::BudgetExceeded,
                "session action ledger full",
            ));
        }
        let mut record = ActionRecord {
            id: request.id.clone(),
            status: ActionState::Queued,
            error_code: None,
            resolved: None,
        };
        transition(
            &mut s,
            &mut record,
            ActionState::Queued,
            None,
            &ctx,
            &self.gate,
        );
        transition(
            &mut s,
            &mut record,
            ActionState::Gated,
            None,
            &ctx,
            &self.gate,
        );
        let failure = if self.gate.taken_over() {
            Some((ActionState::Aborted, ErrorCode::TakenOver))
        } else if !self.gate.drive_enabled() {
            Some((ActionState::Denied, ErrorCode::DryRun))
        } else if !ctx.human_confirmed {
            transition(
                &mut s,
                &mut record,
                ActionState::Confirming,
                None,
                &ctx,
                &self.gate,
            );
            Some((ActionState::Denied, ErrorCode::ConfirmRequired))
        } else {
            None
        };
        if let Some((state, code)) = failure {
            transition(&mut s, &mut record, state, Some(code), &ctx, &self.gate);
        } else {
            transition(
                &mut s,
                &mut record,
                ActionState::Confirmed,
                None,
                &ctx,
                &self.gate,
            );
            transition(
                &mut s,
                &mut record,
                ActionState::FreshnessCheck,
                None,
                &ctx,
                &self.gate,
            );
            let checked = (|| -> Result<Option<Coord>> {
                if let Some(epoch) = request.snapshot_epoch
                    && epoch != ctx.current_snapshot_epoch
                {
                    return Err(SkydiveError::new(
                        ErrorCode::ElementStale,
                        "snapshot changed before execution",
                    ));
                }
                if let Some(seq) = request.base_seq
                    && (seq > ctx.current_seq
                        || ctx.current_seq.saturating_sub(seq) > 3
                        || ctx.screen_changed_ratio > 0.05)
                {
                    return Err(SkydiveError::new(
                        ErrorCode::FrameExpired,
                        "screen changed before execution",
                    ));
                }
                match &request.operation {
                    ActionOperation::Click { target } => {
                        frames.resolve(target, ctx.now_mono_ms).map(Some)
                    }
                    _ => Ok(None),
                }
            })();
            match checked {
                Err(e) => transition(
                    &mut s,
                    &mut record,
                    ActionState::StaleRefused,
                    Some(e.code),
                    &ctx,
                    &self.gate,
                ),
                Ok(resolved) => {
                    record.resolved = resolved.clone();
                    if let Some(injector) = injector {
                        let signed_bytes =
                            crate::platform::signed_action_bytes(&request.operation, &resolved)?;
                        let lease = self
                            .gate
                            .sign(&signed_bytes, ctx.now_mono_ms.saturating_add(3000));
                        let signed = SignedAction {
                            token: serde_json::to_string(&lease).map_err(|_| {
                                SkydiveError::new(ErrorCode::Internal, "lease encoding failed")
                            })?,
                            action_hash: lease.action_hash,
                            epoch: lease.epoch,
                            expires_at_mono_ms: lease.expires_at_mono_ms,
                            operation: request.operation,
                            resolved,
                        };
                        transition(
                            &mut s,
                            &mut record,
                            ActionState::Executing,
                            None,
                            &ctx,
                            &self.gate,
                        );
                        match injector.inject(&signed, ctx.now_mono_ms) {
                            Ok(out) if out.delivered => {
                                transition(
                                    &mut s,
                                    &mut record,
                                    ActionState::Verifying,
                                    None,
                                    &ctx,
                                    &self.gate,
                                );
                                transition(
                                    &mut s,
                                    &mut record,
                                    ActionState::Done,
                                    None,
                                    &ctx,
                                    &self.gate,
                                );
                            }
                            Ok(out) => transition(
                                &mut s,
                                &mut record,
                                ActionState::Failed,
                                Some(out.error.map_or(ErrorCode::InjectFailed, |e| e.code)),
                                &ctx,
                                &self.gate,
                            ),
                            Err(e) => {
                                let state = if e.code == ErrorCode::Timeout
                                    || e.code == ErrorCode::Uncertain
                                {
                                    ActionState::Uncertain
                                } else if e.code == ErrorCode::TakenOver {
                                    ActionState::Aborted
                                } else {
                                    ActionState::Failed
                                };
                                transition(
                                    &mut s,
                                    &mut record,
                                    state,
                                    Some(e.code),
                                    &ctx,
                                    &self.gate,
                                );
                            }
                        }
                    } else {
                        transition(
                            &mut s,
                            &mut record,
                            ActionState::Failed,
                            Some(ErrorCode::NotImplemented),
                            &ctx,
                            &self.gate,
                        );
                    }
                }
            }
        }
        s.by_key
            .insert(request.idempotency_key, (request.id.clone(), bytes));
        s.by_id.insert(request.id, record.clone());
        Ok(record)
    }
    pub fn status(&self, id: &str) -> Option<ActionRecord> {
        self.inner.lock().ok()?.by_id.get(id).cloned()
    }
    pub fn audit(&self) -> Vec<AuditEntry> {
        self.inner
            .lock()
            .map(|s| s.audit.entries().to_vec())
            .unwrap_or_default()
    }
}
fn transition(
    s: &mut QueueState,
    r: &mut ActionRecord,
    state: ActionState,
    error: Option<ErrorCode>,
    ctx: &ActionContext,
    gate: &Gate,
) {
    r.status = state;
    r.error_code = error.map(|e| e.as_str().to_owned());
    s.audit.append(
        ctx.now_mono_ms,
        &r.id,
        state,
        r.error_code.clone(),
        Some(ctx.current_seq),
        gate.epoch(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::InjectResult;
    use std::sync::atomic::{AtomicUsize, Ordering};
    struct CountingInjector(AtomicUsize);
    impl InputInjector for CountingInjector {
        fn inject(&self, _: &SignedAction, _: u64) -> Result<InjectResult> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(InjectResult {
                delivered: true,
                resolved: None,
                error: None,
            })
        }
        fn release_all(&self) -> Result<()> {
            Ok(())
        }
        fn pointer_position(&self) -> Result<Coord> {
            Err(SkydiveError::new(
                ErrorCode::NotImplemented,
                "test does not need a pointer",
            ))
        }
    }
    fn setup() -> (Gate, ActionQueue, CountingInjector) {
        let gate = Gate::new();
        gate.approve_drive_from_overlay(InputOrigin::Human, true)
            .unwrap();
        let q = ActionQueue::new(gate.clone());
        (gate, q, CountingInjector(AtomicUsize::new(0)))
    }
    fn request() -> ActionRequest {
        ActionRequest {
            id: "action-1".into(),
            idempotency_key: "key-1".into(),
            operation: ActionOperation::Type {
                text: "sensitive test marker".into(),
            },
            base_seq: Some(1),
            snapshot_epoch: None,
            semantic_role: None,
            semantic_name: None,
            requires_confirm: true,
        }
    }
    fn context() -> ActionContext {
        ActionContext {
            current_seq: 1,
            current_snapshot_epoch: 1,
            screen_changed_ratio: 0.0,
            now_mono_ms: 100,
            human_confirmed: true,
            input_origin: InputOrigin::Injected,
        }
    }
    #[test]
    fn stale_action_never_reaches_injector() {
        let (_, q, i) = setup();
        let mut ctx = context();
        ctx.current_seq = 9;
        let result = q
            .execute(request(), &FrameService::default(), ctx, Some(&i))
            .unwrap();
        assert_eq!(result.status, ActionState::StaleRefused);
        assert_eq!(result.error_code.as_deref(), Some("E_FRAME_EXPIRED"));
        assert_eq!(i.0.load(Ordering::SeqCst), 0);
    }
    #[test]
    fn same_key_never_repeats_injection() {
        let (_, q, i) = setup();
        let result = q
            .execute(request(), &FrameService::default(), context(), Some(&i))
            .unwrap();
        assert_eq!(result.status, ActionState::Done);
        let same = q
            .execute(request(), &FrameService::default(), context(), Some(&i))
            .unwrap();
        assert_eq!(same.status, ActionState::Done);
        assert_eq!(i.0.load(Ordering::SeqCst), 1);
    }
    #[test]
    fn audit_from_real_action_omits_text() {
        let (_, q, i) = setup();
        q.execute(request(), &FrameService::default(), context(), Some(&i))
            .unwrap();
        let audit = serde_json::to_string(&q.audit()).unwrap();
        assert!(!audit.contains("sensitive test marker"));
        assert!(audit.contains("EXECUTING"));
        assert!(audit.contains("DONE"));
    }
    #[test]
    fn changed_action_cannot_reuse_key() {
        let (_, q, i) = setup();
        q.execute(request(), &FrameService::default(), context(), Some(&i))
            .unwrap();
        let mut second = request();
        second.operation = ActionOperation::Key {
            keys: vec!["Escape".into()],
        };
        assert_eq!(
            q.execute(second, &FrameService::default(), context(), Some(&i))
                .unwrap_err()
                .code,
            ErrorCode::InvalidRequest
        );
        assert_eq!(i.0.load(Ordering::SeqCst), 1);
    }
}
